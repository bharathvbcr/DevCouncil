//! What extracting a real tree costs, and whether it still says the same thing.
//!
//! Runs [`devmap_extract::extract_file_with_budget`], the entry point the build
//! uses, over every file discovery admits, and prints the file count, the wall
//! time, the instructions retired inside extraction (macOS), and one stable
//! hash over every `Extraction`.
//!
//! ```sh
//! cargo run --release -p devmap-extract --example extract_bench -- <root> \
//!     [--rayon] [--rounds N] [--lang L] [--by-language] [--dump hashes.txt]
//! cargo run --release -p devmap-extract --example extract_bench -- <root> --show <path>
//! ```
//!
//! The hash reads the `Debug` form as well as the JSON, because some fields are
//! not serialized. The budget is far above any real file, so host load cannot
//! refuse one: a hash that moved is a changed answer. `--dump` writes one
//! `hash path` line per file, which is what to diff to find the file; `--show`
//! prints that file's extraction, which is what to diff next.
//!
//! Judge by instructions, not wall time. Reading files and hashing are outside
//! the counted region.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use devmap_extract::model::Extraction;
use rayon::prelude::*;

const BUDGET: Duration = Duration::from_secs(1_200);

/// FNV-1a 64 fed by a formatter or a serializer, so nothing is materialized.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

impl std::fmt::Write for Fnv {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.feed(text.as_bytes());
        Ok(())
    }
}

impl std::io::Write for Fnv {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.feed(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_of(extraction: &Extraction) -> u64 {
    let mut fnv = Fnv::new();
    write!(fnv, "{extraction:?}").expect("hashing cannot fail");
    serde_json::to_writer(&mut fnv, extraction).expect("an extraction serializes");
    fnv.0
}

/// Instructions this process has retired, or 0 where the host does not say.
#[cfg(target_os = "macos")]
fn instructions() -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    // SAFETY: `info` is a zeroed `rusage_info_v4`, the struct this flavor
    // fills, and all-zero is a valid value of it whether or not the call works.
    unsafe {
        let status = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            info.as_mut_ptr().cast(),
        );
        assert_eq!(status, 0, "proc_pid_rusage refused this process");
        info.assume_init().ri_instructions
    }
}

#[cfg(not(target_os = "macos"))]
fn instructions() -> u64 {
    0
}

struct Args {
    root: PathBuf,
    rayon: bool,
    by_language: bool,
    rounds: usize,
    language: Option<String>,
    dump: Option<PathBuf>,
    show: Option<String>,
}

fn args() -> Args {
    let mut parsed = Args {
        root: PathBuf::new(),
        rayon: false,
        by_language: false,
        rounds: 1,
        language: None,
        dump: None,
        show: None,
    };
    let mut given = std::env::args().skip(1);
    while let Some(arg) = given.next() {
        let mut value = || {
            given
                .next()
                .unwrap_or_else(|| panic!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--rayon" => parsed.rayon = true,
            "--by-language" => parsed.by_language = true,
            "--rounds" => parsed.rounds = value().parse().expect("--rounds takes a number"),
            "--lang" => parsed.language = Some(value()),
            "--show" => parsed.show = Some(value()),
            "--dump" => parsed.dump = Some(value().into()),
            flag if flag.starts_with("--") => panic!("unknown option {flag}"),
            root => parsed.root = root.into(),
        }
    }
    assert!(
        parsed.root.is_dir(),
        "usage: extract_bench <root> [--rayon] [--rounds N] [--lang L] [--by-language] [--dump F]"
    );
    parsed
}

fn main() {
    let args = args();
    let (mut sources, report) =
        devmap_extract::collect_sources_with_report(&args.root).expect("the root can be walked");
    if let Some(language) = &args.language {
        sources.retain(|(path, _)| devmap_extract::detect_language(Path::new(path)) == language);
    }
    if let Some(wanted) = &args.show {
        let shown = sources.iter().find(|(path, _)| path == wanted);
        let (path, source) = shown.expect("--show names a file discovery admits");
        let extraction = devmap_extract::extract_file_with_budget(path, source, BUDGET);
        println!("{extraction:#?}");
        return;
    }
    let bytes: usize = sources.iter().map(|(_, source)| source.len()).sum();
    println!(
        "files {}  bytes {bytes}  refused-by-discovery {}",
        sources.len(),
        report.refusals().count()
    );

    let extract = |(path, source): &(String, String)| {
        devmap_extract::extract_file_with_budget(path, source, BUDGET)
    };
    let mut corpus_hash = None;
    for round in 0..args.rounds {
        let (started, before) = (Instant::now(), instructions());
        let extractions: Vec<Extraction> = if args.rayon {
            sources.par_iter().map(extract).collect()
        } else {
            sources.iter().map(extract).collect()
        };
        let (spent, elapsed) = (instructions() - before, started.elapsed());

        let hashes: Vec<u64> = extractions.iter().map(hash_of).collect();
        let mut all = Fnv::new();
        let mut lines = String::new();
        for ((path, _), hash) in sources.iter().zip(&hashes) {
            writeln!(lines, "{hash:016x} {path}").expect("a String accepts writes");
        }
        all.feed(lines.as_bytes());
        println!(
            "round {round}: {:.3} s  {:.3} Ginstr  hash {:016x}",
            elapsed.as_secs_f64(),
            spent as f64 / 1e9,
            all.0
        );
        assert_eq!(
            *corpus_hash.get_or_insert(all.0),
            all.0,
            "two rounds over the same sources disagreed"
        );
        if let (0, Some(dump)) = (round, &args.dump) {
            std::fs::write(dump, &lines).expect("the dump path is writable");
        }
    }

    if args.by_language {
        let mut rows: BTreeMap<&str, (usize, usize, u64)> = BTreeMap::new();
        for file in &sources {
            let before = instructions();
            std::hint::black_box(extract(file));
            let row = rows
                .entry(devmap_extract::detect_language(Path::new(&file.0)))
                .or_default();
            row.0 += 1;
            row.1 += file.1.len();
            row.2 += instructions() - before;
        }
        let mut rows: Vec<_> = rows.into_iter().collect();
        rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.2));
        for (language, (files, bytes, spent)) in rows {
            println!(
                "{language:<14} {files:>6} files {bytes:>11} bytes {:>9.3} Ginstr {:>8.0} instr/byte",
                spent as f64 / 1e9,
                spent as f64 / bytes.max(1) as f64
            );
        }
    }
}
