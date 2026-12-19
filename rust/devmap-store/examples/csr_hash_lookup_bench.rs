//! CSR hash lookup: the version 2 sorted hash tables against the lookups they
//! replace.
//!
//! ```text
//! csr_hash_lookup_bench [--sizes 1000,100000,1000000] [--reps 15] [--queries 256] [--out-dir DIR]
//! ```
//!
//! For each size it writes one synthetic graph with `CsrGraphWriter`, maps it
//! with `CsrGraphReader::open_mmap` (the production open, which validates the
//! tables), and answers the same `--queries` lookups (half by `name_hash`,
//! half by `file_path_hash`; three in four for a hash the graph has) four
//! ways:
//!
//! * `scan`: a linear scan of the node records in index order, which is all a
//!   version 1 file (records, no tables) allows. The records are the same
//!   32-byte layout in both versions, so the scan reads the mapped records of
//!   the version 2 file.
//! * `hashmap`: the lookup that shipped before the tables
//!   (`devmap_query::overlay::CsrDigestLookup::from_reader`, reproduced here
//!   inline as the reference): one pass hashing every node into
//!   `HashMap<u64, Vec<u32>>` maps, then a map probe per lookup. Timed as one
//!   request pays it: build plus lookups.
//! * `hashmap_probe`: the same maps, already built (the build excluded): the
//!   strongest baseline, the cost of the probes alone.
//! * `tables`: `nodes_by_name_hash` / `nodes_by_file_path_hash`, two binary
//!   searches each, nothing built.
//!
//! Before timing, every arm's answer to every query is compared with the
//! scan's (same nodes, same order once sorted), and the run stops if one
//! differs. Arms are interleaved: rep `r` runs them starting at arm `r mod 4`.
//! Each arm reports min, median and max wall time over the reps and the
//! spread `(max - min) / min`. It also reports the open (`open_mmap`, mmap
//! plus validation) and the file size, which the tables grow by 16 bytes per
//! node per non-zero hash. The load average is read from `/proc/loadavg` (when
//! there is one) before and after each size.
//!
//! The graph: `n` nodes over `n / 20` files and `n * 7 / 10` names
//! (symbols per file and names per symbol both skewed, so some runs are long),
//! one node in ten a leaf with no file, one in fifty with no name. Synthetic;
//! hashes are `IncrementalDigestEngine::hash_bytes` of generated strings.

use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use devmap_store::csr::{CsrGraphReader, CsrGraphWriter, CsrNodeRecord, IncrementalDigestEngine};

struct Args {
    sizes: Vec<usize>,
    reps: usize,
    queries: usize,
    out_dir: PathBuf,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        sizes: vec![1_000, 100_000, 1_000_000],
        reps: 15,
        queries: 256,
        out_dir: std::env::temp_dir(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--sizes" => {
                args.sizes = value
                    .split(',')
                    .map(|s| s.trim().parse::<usize>())
                    .collect::<std::result::Result<_, _>>()
                    .context("--sizes is a comma-separated list of node counts")?
            }
            "--reps" => args.reps = value.parse().context("--reps")?,
            "--queries" => args.queries = value.parse().context("--queries")?,
            "--out-dir" => args.out_dir = PathBuf::from(value),
            other => bail!("unknown flag {other}"),
        }
    }
    if args.reps < 10 {
        bail!("--reps must be at least 10 (min-of-N needs N >= 10)");
    }
    if args.queries == 0 || args.sizes.is_empty() || args.sizes.contains(&0) {
        bail!("--queries and every size must be non-zero");
    }
    Ok(args)
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Skewed draw in `0..n`: the minimum of two uniform draws, so low indices
    /// repeat (long runs) and the tail is long.
    fn skewed(&mut self, n: u64) -> u64 {
        (self.next() % n).min(self.next() % n)
    }
}

fn hash(s: &str) -> u64 {
    IncrementalDigestEngine::hash_bytes(s.as_bytes())
}

fn generate(n: usize, rng: &mut XorShift) -> Vec<CsrNodeRecord> {
    let files = (n / 20).max(1) as u64;
    let names = (n * 7 / 10).max(1) as u64;
    (0..n)
        .map(|_| {
            let file_path_hash = if rng.next().is_multiple_of(10) {
                0
            } else {
                hash(&format!(
                    "src/module_{}/file_{}.rs",
                    rng.skewed(files) % 97,
                    rng.skewed(files)
                ))
            };
            let name_hash = if rng.next().is_multiple_of(50) {
                0
            } else {
                hash(&format!("crate::item_{}", rng.skewed(names)))
            };
            CsrNodeRecord {
                name_hash,
                file_path_hash,
                ..CsrNodeRecord::default()
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Field {
    Name,
    File,
}

#[derive(Clone, Copy)]
struct Query {
    field: Field,
    hash: u64,
}

fn queries(nodes: &[CsrNodeRecord], count: usize, rng: &mut XorShift) -> Vec<Query> {
    (0..count)
        .map(|i| {
            let field = if i % 2 == 0 { Field::Name } else { Field::File };
            let hash = if rng.next().is_multiple_of(4) {
                // A hash the graph does not have (with overwhelming likelihood).
                hash(&format!("absent::{}", rng.next()))
            } else {
                let node = nodes[(rng.next() % nodes.len() as u64) as usize];
                match field {
                    Field::Name => node.name_hash,
                    Field::File => node.file_path_hash,
                }
            };
            Query { field, hash }
        })
        .collect()
}

fn key(record: &CsrNodeRecord, field: Field) -> u64 {
    match field {
        Field::Name => record.name_hash,
        Field::File => record.file_path_hash,
    }
}

/// The version 1 lookup: every record, in index order.
fn scan(reader: &CsrGraphReader, query: Query, out: &mut Vec<u32>) {
    if query.hash == 0 {
        return;
    }
    for node in 0..reader.node_count() as u32 {
        let record = reader.node(node).expect("in range");
        if key(record, query.field) == query.hash {
            out.push(node);
        }
    }
}

/// The maps `CsrDigestLookup::from_reader` built before the tables (by name
/// and by file; its third map, by `(file, name)`, is built the same way and
/// left out, which only flatters this arm).
struct Maps {
    by_name: HashMap<u64, Vec<u32>>,
    by_file: HashMap<u64, Vec<u32>>,
}

impl Maps {
    fn build(reader: &CsrGraphReader) -> Self {
        let mut by_name: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut by_file: HashMap<u64, Vec<u32>> = HashMap::new();
        for node in 0..reader.node_count() as u32 {
            let record = reader.node(node).expect("in range");
            if record.name_hash != 0 {
                by_name.entry(record.name_hash).or_default().push(node);
            }
            if record.file_path_hash != 0 {
                by_file.entry(record.file_path_hash).or_default().push(node);
            }
        }
        Self { by_name, by_file }
    }

    fn lookup(&self, query: Query, out: &mut Vec<u32>) {
        let map = match query.field {
            Field::Name => &self.by_name,
            Field::File => &self.by_file,
        };
        if let Some(nodes) = map.get(&query.hash) {
            out.extend_from_slice(nodes);
        }
    }
}

fn tables(reader: &CsrGraphReader, query: Query, out: &mut Vec<u32>) {
    match query.field {
        Field::Name => out.extend(reader.nodes_by_name_hash(query.hash)),
        Field::File => out.extend(reader.nodes_by_file_path_hash(query.hash)),
    }
}

const ARMS: [&str; 4] = ["scan", "hashmap", "hashmap_probe", "tables"];

fn run_arm(
    arm: usize,
    reader: &CsrGraphReader,
    maps: &Maps,
    qs: &[Query],
    out: &mut Vec<u32>,
) -> u64 {
    out.clear();
    let started = Instant::now();
    match arm {
        0 => {
            for &q in qs {
                scan(reader, q, out);
            }
        }
        1 => {
            let built = Maps::build(reader);
            for &q in qs {
                built.lookup(q, out);
            }
            black_box(&built);
        }
        2 => {
            for &q in qs {
                maps.lookup(q, out);
            }
        }
        _ => {
            for &q in qs {
                tables(reader, q, out);
            }
        }
    }
    black_box(&*out);
    started.elapsed().as_nanos() as u64
}

fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "unavailable".to_string())
}

struct Stats {
    min: u64,
    median: u64,
    max: u64,
}

fn stats(mut samples: Vec<u64>) -> Stats {
    samples.sort_unstable();
    Stats {
        min: samples[0],
        median: samples[samples.len() / 2],
        max: samples[samples.len() - 1],
    }
}

fn fmt_ns(ns: u64) -> String {
    if ns >= 10_000_000 {
        format!("{:.1} ms", ns as f64 / 1e6)
    } else if ns >= 10_000 {
        format!("{:.1} us", ns as f64 / 1e3)
    } else {
        format!("{ns} ns")
    }
}

fn main() -> Result<()> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.out_dir)?;
    println!(
        "| nodes | arm | min | median | max | spread (max-min)/min | per query (min) |\n| --- | --- | --- | --- | --- | --- | --- |"
    );
    let mut notes = Vec::new();
    for &n in &args.sizes {
        let load_before = load_average();
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15 ^ n as u64);
        let nodes = generate(n, &mut rng);
        let qs = queries(&nodes, args.queries, &mut rng);
        let path = args.out_dir.join(format!(
            "csr_hash_lookup_bench_{}_{n}.csr",
            std::process::id()
        ));
        let mut writer = CsrGraphWriter::new(1);
        for record in &nodes {
            writer.add_node(*record);
        }
        writer.write_to_file(&path)?;
        let file_bytes = std::fs::metadata(&path)?.len();

        let mut opens = Vec::with_capacity(args.reps);
        for _ in 0..args.reps {
            let started = Instant::now();
            let reader = CsrGraphReader::open_mmap(&path)?;
            opens.push(started.elapsed().as_nanos() as u64);
            black_box(&reader);
        }
        let reader = CsrGraphReader::open_mmap(&path)?;
        let maps = Maps::build(&reader);

        // Correctness before speed: every arm answers every query as the scan does.
        let (mut want, mut got) = (Vec::new(), Vec::new());
        let mut matched = 0usize;
        for &q in &qs {
            want.clear();
            scan(&reader, q, &mut want);
            matched += want.len();
            for (arm, name) in ARMS.iter().enumerate().skip(1) {
                got.clear();
                match arm {
                    1 | 2 => maps.lookup(q, &mut got),
                    _ => tables(&reader, q, &mut got),
                }
                if got != want {
                    bail!(
                        "{name} disagrees with the scan at n={n}, hash {:#x}",
                        q.hash
                    );
                }
            }
        }

        let mut samples = vec![Vec::with_capacity(args.reps); ARMS.len()];
        let mut out = Vec::new();
        for rep in 0..args.reps {
            for step in 0..ARMS.len() {
                let arm = (rep + step) % ARMS.len();
                samples[arm].push(run_arm(arm, &reader, &maps, &qs, &mut out));
            }
        }
        let load_after = load_average();

        for (arm, arm_samples) in samples.into_iter().enumerate() {
            let s = stats(arm_samples);
            println!(
                "| {n} | {} | {} | {} | {} | {:.1}% | {} |",
                ARMS[arm],
                fmt_ns(s.min),
                fmt_ns(s.median),
                fmt_ns(s.max),
                (s.max - s.min) as f64 / s.min.max(1) as f64 * 100.0,
                fmt_ns(s.min / args.queries as u64),
            );
        }
        let o = stats(opens);
        println!(
            "| {n} | open_mmap (v2, validates tables) | {} | {} | {} | {:.1}% | n/a |",
            fmt_ns(o.min),
            fmt_ns(o.median),
            fmt_ns(o.max),
            (o.max - o.min) as f64 / o.min.max(1) as f64 * 100.0,
        );
        notes.push(format!(
            "n={n}: file {file_bytes} bytes, name table {} entries, file table {} entries, {} queries matching {matched} nodes in total, load average before {load_before} / after {load_after}",
            reader.name_hash_table().len(),
            reader.file_path_hash_table().len(),
            qs.len(),
        ));
        drop(reader);
        std::fs::remove_file(&path)?;
    }
    println!();
    for note in notes {
        println!("- {note}");
    }
    println!(
        "- reps {} per arm, interleaved; queries {} per rep",
        args.reps, args.queries
    );
    Ok(())
}
