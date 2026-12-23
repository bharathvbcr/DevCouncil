//! Interleaved A/B benchmark, min-of-N with spread and noise floor:
//! compares baseline vs. chunked-streaming Stage 2 resolution on a target
//! repository (e.g. `GitPulse@fbfaa116e`).
//!
//! For each round, alternates baseline (`A`) and candidate (`B`) arms so host
//! load drift lands symmetrically on both. Each arm runs:
//! 1. Cold `devmap build --full .` against a freshly cleaned state directory,
//!    recording peak RSS (MiB via `wait4` `ru_maxrss`), wall time (s), file
//!    count, edge count, unresolved count, and SQLite store size (MiB).
//! 2. Incremental `inc2` `devmap build .` after a deterministic one-line
//!    comment edit to `<edit-file-relative>`, recording `inc2` wall time (ms),
//!    `inc2` peak RSS (MiB), and verifying `delta_index_used == true`.
//! 3. Representative query (`devmap overview --json`), recording query latency
//!    (ms).
//!
//! Usage:
//! ```text
//! cargo run --release -p devmap-cli --example stage2_streaming_bench -- \
//!     <baseline-devmap-bin> <candidate-devmap-bin> <scratch-repo> \
//!     <edit-file-relative> [rounds=3]
//! ```

#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::time::Instant;

struct RunOutput {
    wall_s: f64,
    peak_rss_mib: f64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[cfg(unix)]
fn run_measured(cmd: &mut Command) -> RunOutput {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().expect("spawn devmap command");
    let pid = child.id() as libc::pid_t;
    let mut stdout_pipe = child.stdout.take().expect("stdout pipe");
    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let mut status: libc::c_int = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let waited = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    let wall_s = started.elapsed().as_secs_f64();
    // Already reaped by `wait4` above; calling `wait()` satisfies clippy::zombie_processes
    // (returns ECHILD harmlessly).
    let _ = child.wait();
    let stdout = out_handle.join().expect("stdout thread");
    let stderr = err_handle.join().expect("stderr thread");

    assert!(
        waited == pid,
        "wait4 failed for pid {pid}: {}",
        std::io::Error::last_os_error()
    );
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "devmap exited non-zero (status={status}):\n{}",
        String::from_utf8_lossy(&stderr)
    );

    // On Linux ru_maxrss is in KiB; on macOS it is in bytes.
    #[cfg(target_os = "macos")]
    let peak_rss_mib = (usage.ru_maxrss as f64) / (1024.0 * 1024.0);
    #[cfg(not(target_os = "macos"))]
    let peak_rss_mib = (usage.ru_maxrss as f64) / 1024.0;

    RunOutput {
        wall_s,
        peak_rss_mib,
        stdout,
        stderr,
    }
}

#[cfg(not(unix))]
fn run_measured(cmd: &mut Command) -> RunOutput {
    let started = Instant::now();
    let out = cmd.output().expect("run devmap command");
    let wall_s = started.elapsed().as_secs_f64();
    assert!(
        out.status.success(),
        "devmap failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    RunOutput {
        wall_s,
        peak_rss_mib: 0.0,
        stdout: out.stdout,
        stderr: out.stderr,
    }
}

fn parse_last_json(stdout: &[u8], stderr: &[u8]) -> serde_json::Value {
    let text = String::from_utf8_lossy(stdout);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "no JSON line in stdout; stderr:\n{}",
                String::from_utf8_lossy(stderr)
            )
        });
    serde_json::from_str(line).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}): {line}\nstderr:\n{}",
            String::from_utf8_lossy(stderr)
        )
    })
}

fn comment_line(edit: &Path, text: &str) -> String {
    match edit.extension().and_then(|e| e.to_str()) {
        Some("rs" | "ts" | "tsx" | "js" | "go" | "java" | "swift" | "kt" | "c" | "cpp") => {
            format!("\n// {text}\n")
        }
        _ => format!("\n# {text}\n"),
    }
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            total = total.saturating_add(dir_bytes(&p));
        }
    }
    total
}

fn devmap_paths(bin: &Path, repo: &Path) -> (PathBuf, PathBuf) {
    let out = Command::new(bin)
        .args(["paths", "--json"])
        .current_dir(repo)
        .output()
        .expect("devmap paths runs");
    assert!(
        out.status.success(),
        "devmap paths failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("devmap paths prints JSON");
    let state_dir = PathBuf::from(
        json["state_dir"]
            .as_str()
            .or_else(|| {
                json["db_path"]
                    .as_str()
                    .and_then(|p| Path::new(p).parent()?.to_str())
            })
            .expect("paths JSON has state_dir or db_path"),
    );
    let db_path = json["db_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("codeintel").join("devmap.sqlite"));
    (state_dir, db_path)
}

#[derive(Debug, Clone)]
struct ArmSample {
    cold_peak_rss_mib: f64,
    cold_wall_s: f64,
    inc2_wall_ms: f64,
    inc2_peak_rss_mib: f64,
    inc2_delta_used: bool,
    query_wall_ms: f64,
    store_size_mib: f64,
    files_indexed: u64,
    edges: u64,
    unresolved: u64,
}

fn run_arm(bin: &Path, repo: &Path, edit_rel: &Path, tag: &str) -> ArmSample {
    let (state_dir, db_path) = devmap_paths(bin, repo);
    if state_dir.exists() {
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    // 1. Cold `--full` build.
    let mut cold_cmd = Command::new(bin);
    cold_cmd
        .args(["--json", "build", "--full", "."])
        .current_dir(repo);
    let cold = run_measured(&mut cold_cmd);
    let cold_json = parse_last_json(&cold.stdout, &cold.stderr);
    let files_indexed = cold_json["files_indexed"].as_u64().unwrap_or(0);
    let edges = cold_json["edges"].as_u64().unwrap_or(0);
    let unresolved = cold_json["unresolved_calls"].as_u64().unwrap_or(0);

    let store_size_mib = std::fs::metadata(&db_path)
        .map(|m| (m.len() as f64) / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    // 2. One-line edit -> `inc2` incremental build.
    let edit_abs = repo.join(edit_rel);
    let orig = std::fs::read(&edit_abs).expect("read edit target");
    let mut mutated = orig.clone();
    mutated.extend_from_slice(comment_line(edit_rel, tag).as_bytes());
    std::fs::write(&edit_abs, &mutated).expect("write mutated edit target");

    let mut inc_cmd = Command::new(bin);
    inc_cmd.args(["--json", "build", "."]).current_dir(repo);
    let inc = run_measured(&mut inc_cmd);
    std::fs::write(&edit_abs, &orig).expect("restore edit target");

    let inc_json = parse_last_json(&inc.stdout, &inc.stderr);
    let inc2_delta_used = inc_json["delta_index_used"].as_bool().unwrap_or(false);

    // 3. Representative query latency (`status --json --no-daemon --no-freshness-walk`).
    let mut query_cmd = Command::new(bin);
    query_cmd
        .args(["--json", "--no-daemon", "--no-freshness-walk", "status"])
        .current_dir(repo);
    let query = run_measured(&mut query_cmd);
    let _ = parse_last_json(&query.stdout, &query.stderr);

    ArmSample {
        cold_peak_rss_mib: cold.peak_rss_mib,
        cold_wall_s: cold.wall_s,
        inc2_wall_ms: inc.wall_s * 1e3,
        inc2_peak_rss_mib: inc.peak_rss_mib,
        inc2_delta_used,
        query_wall_ms: query.wall_s * 1e3,
        store_size_mib,
        files_indexed,
        edges,
        unresolved,
    }
}

struct Stats {
    min: f64,
    median: f64,
    spread: f64,
    noise_pct: f64,
}

fn summarize(mut vals: Vec<f64>) -> Stats {
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let max = *vals.last().unwrap();
    let median = vals[vals.len() / 2];
    let spread = max - min;
    let noise_pct = if min.abs() > 1e-9 {
        (spread / min) * 100.0
    } else {
        0.0
    };
    Stats {
        min,
        median,
        spread,
        noise_pct,
    }
}

fn print_metric(name: &str, unit: &str, base: &[f64], cand: &[f64]) {
    let b = summarize(base.to_vec());
    let c = summarize(cand.to_vec());
    let delta = c.min - b.min;
    let pct = if b.min.abs() > 1e-9 {
        (delta / b.min) * 100.0
    } else {
        0.0
    };
    let noise = b.noise_pct.max(c.noise_pct);
    println!(
        "| {name:<22} | {bmin:>8.2} {unit} (spread {bspr:.2}, med {bmed:.2}) | {cmin:>8.2} {unit} (spread {cspr:.2}, med {cmed:.2}) | {delta:>+8.2} {unit} ({pct:>+6.1}%) | {noise:>5.1}% |",
        bmin = b.min,
        bspr = b.spread,
        bmed = b.median,
        cmin = c.min,
        cspr = c.spread,
        cmed = c.median,
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!(
            "usage: {} <baseline-devmap-bin> <candidate-devmap-bin> <scratch-repo> <edit-file-relative> [rounds=3]",
            args[0]
        );
        std::process::exit(2);
    }
    let baseline_bin = PathBuf::from(&args[1]);
    let candidate_bin = PathBuf::from(&args[2]);
    let repo = PathBuf::from(&args[3]);
    let edit_rel = PathBuf::from(&args[4]);
    let rounds: usize = args
        .get(5)
        .map(|s| s.parse().expect("rounds is a positive integer"))
        .unwrap_or(3);

    let corpus_bytes = dir_bytes(&repo);
    let head = Command::new("git")
        .args(["rev-parse", "--short=9", "HEAD"])
        .current_dir(&repo)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());

    let mut base_samples = Vec::with_capacity(rounds);
    let mut cand_samples = Vec::with_capacity(rounds);

    for r in 0..rounds {
        eprintln!("=== round {}/{} ===", r + 1, rounds);
        if r % 2 == 0 {
            let b = run_arm(&baseline_bin, &repo, &edit_rel, &format!("bench-base-{r}"));
            eprintln!("  baseline:  cold_rss={:.1} MiB  cold_wall={:.2}s  inc2={:.0}ms (rss={:.1} MiB, delta={})  query={:.1}ms  store={:.1} MiB",
                b.cold_peak_rss_mib, b.cold_wall_s, b.inc2_wall_ms, b.inc2_peak_rss_mib, b.inc2_delta_used, b.query_wall_ms, b.store_size_mib);
            base_samples.push(b);

            let c = run_arm(&candidate_bin, &repo, &edit_rel, &format!("bench-cand-{r}"));
            eprintln!("  candidate: cold_rss={:.1} MiB  cold_wall={:.2}s  inc2={:.0}ms (rss={:.1} MiB, delta={})  query={:.1}ms  store={:.1} MiB",
                c.cold_peak_rss_mib, c.cold_wall_s, c.inc2_wall_ms, c.inc2_peak_rss_mib, c.inc2_delta_used, c.query_wall_ms, c.store_size_mib);
            cand_samples.push(c);
        } else {
            let c = run_arm(&candidate_bin, &repo, &edit_rel, &format!("bench-cand-{r}"));
            eprintln!("  candidate: cold_rss={:.1} MiB  cold_wall={:.2}s  inc2={:.0}ms (rss={:.1} MiB, delta={})  query={:.1}ms  store={:.1} MiB",
                c.cold_peak_rss_mib, c.cold_wall_s, c.inc2_wall_ms, c.inc2_peak_rss_mib, c.inc2_delta_used, c.query_wall_ms, c.store_size_mib);
            cand_samples.push(c);

            let b = run_arm(&baseline_bin, &repo, &edit_rel, &format!("bench-base-{r}"));
            eprintln!("  baseline:  cold_rss={:.1} MiB  cold_wall={:.2}s  inc2={:.0}ms (rss={:.1} MiB, delta={})  query={:.1}ms  store={:.1} MiB",
                b.cold_peak_rss_mib, b.cold_wall_s, b.inc2_wall_ms, b.inc2_peak_rss_mib, b.inc2_delta_used, b.query_wall_ms, b.store_size_mib);
            base_samples.push(b);
        }
    }

    let ref_b = &base_samples[0];
    let ref_c = &cand_samples[0];
    assert_eq!(
        ref_b.files_indexed, ref_c.files_indexed,
        "file count parity"
    );
    assert_eq!(ref_b.edges, ref_c.edges, "edge count parity");
    assert_eq!(
        ref_b.unresolved, ref_c.unresolved,
        "unresolved count parity"
    );
    assert!(
        cand_samples.iter().all(|s| s.inc2_delta_used),
        "candidate must preserve inc2 delta fast path"
    );

    println!(
        "Corpus: {} @ {} ({:.2} MiB, {} indexed files, {} edges, {} unresolved, N={} interleaved rounds)",
        repo.display(),
        head,
        (corpus_bytes as f64) / (1024.0 * 1024.0),
        ref_c.files_indexed,
        ref_c.edges,
        ref_c.unresolved,
        rounds
    );
    println!("| Metric                 | Baseline min-of-N (spread, median)         | Candidate min-of-N (spread, median)        | Delta (min)            | Noise |");
    println!("|------------------------|--------------------------------------------|--------------------------------------------|------------------------|-------|");
    print_metric(
        "cold_peak_rss",
        "MiB",
        &base_samples
            .iter()
            .map(|s| s.cold_peak_rss_mib)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.cold_peak_rss_mib)
            .collect::<Vec<_>>(),
    );
    print_metric(
        "cold_wall_time",
        "s  ",
        &base_samples
            .iter()
            .map(|s| s.cold_wall_s)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.cold_wall_s)
            .collect::<Vec<_>>(),
    );
    print_metric(
        "inc2_wall_time",
        "ms ",
        &base_samples
            .iter()
            .map(|s| s.inc2_wall_ms)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.inc2_wall_ms)
            .collect::<Vec<_>>(),
    );
    print_metric(
        "inc2_peak_rss",
        "MiB",
        &base_samples
            .iter()
            .map(|s| s.inc2_peak_rss_mib)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.inc2_peak_rss_mib)
            .collect::<Vec<_>>(),
    );
    print_metric(
        "query_status_wall",
        "ms ",
        &base_samples
            .iter()
            .map(|s| s.query_wall_ms)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.query_wall_ms)
            .collect::<Vec<_>>(),
    );
    print_metric(
        "store_size",
        "MiB",
        &base_samples
            .iter()
            .map(|s| s.store_size_mib)
            .collect::<Vec<_>>(),
        &cand_samples
            .iter()
            .map(|s| s.store_size_mib)
            .collect::<Vec<_>>(),
    );
}
