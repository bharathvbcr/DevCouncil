//! Benchmark for `sync_workspace_index` (wall time, Peak RSS, `workspace_index.sqlite` size)
//! and synced vs unsynced `federate_impact_in` (3-round min latency + exact JSON parity).
//!
//! Run in release mode on a workspace manifest (e.g. GitPulse + DevCouncil):
//!
//! ```sh
//! cargo run --release --locked -p devmap-query --example workspace_sync_bench -- \
//!     <workspace.json> <symbol> [symbol ...]
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use devmap_query::{
    federate_impact_in, sync_workspace_index, workspace_index_path, FederateOptions, Freshness,
    OpenedWorkspace,
};
use rusqlite::{Connection, OpenFlags};

const IMPACT_ROUNDS: usize = 3;

#[cfg(unix)]
fn peak_rss_mib() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    if rc != 0 {
        return 0.0;
    }
    #[cfg(target_os = "macos")]
    {
        usage.ru_maxrss as f64 / (1024.0 * 1024.0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        usage.ru_maxrss as f64 / 1024.0
    }
}

#[cfg(not(unix))]
fn peak_rss_mib() -> f64 {
    0.0
}

fn remove_cache(cache_path: &Path) {
    let _ = std::fs::remove_file(cache_path);
    let _ = std::fs::remove_file(format!("{}-wal", cache_path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", cache_path.display()));
}

fn main() -> Result<()> {
    const USAGE: &str =
        "usage: workspace_sync_bench [--sync-only | --synced-impact-only] <workspace.json> <symbol> [symbol ...]";
    let mut args = std::env::args().skip(1).peekable();
    let mut mode = "all";
    if let Some(first) = args.peek().map(String::as_str) {
        if first == "--sync-only" || first == "--synced-impact-only" {
            mode = if first == "--sync-only" {
                "sync-only"
            } else {
                "synced-impact-only"
            };
            args.next();
        }
    }
    let manifest = PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!(USAGE))?);
    let symbols: Vec<String> = args.collect();
    ensure!(
        mode == "sync-only" || !symbols.is_empty(),
        "at least one symbol is required unless --sync-only is set\n{USAGE}"
    );

    let ws = OpenedWorkspace::from_manifest(
        &manifest,
        &FederateOptions {
            allow_external_roots: true,
            registry_owner: None,
        },
        Freshness::GenerationOnly,
    )?;
    let cache_path = workspace_index_path(&manifest);

    if mode == "synced-impact-only" {
        ensure!(
            cache_path.is_file(),
            "workspace_index.sqlite not found at {}",
            cache_path.display()
        );
        for sym in &symbols {
            let mut times = Vec::with_capacity(IMPACT_ROUNDS);
            let mut hits_count = 0usize;
            for _ in 0..IMPACT_ROUNDS {
                let start = Instant::now();
                let rep = federate_impact_in(&ws, sym, None, 200)?;
                times.push(start.elapsed());
                hits_count = rep.hits.len();
            }
            let min_s = times
                .iter()
                .min()
                .copied()
                .unwrap_or_default()
                .as_secs_f64();
            println!(
                "synced_impact symbol={sym} min_s={min_s:.4} hits={hits_count} peak_rss_mib={:.2}",
                peak_rss_mib()
            );
        }
        return Ok(());
    }

    // 1. If running full mode, collect unsynced baselines first (before creating cache).
    let mut unsynced_baselines: Vec<(String, serde_json::Value, Duration)> = Vec::new();
    if mode == "all" {
        remove_cache(&cache_path);
        for sym in &symbols {
            let start = Instant::now();
            let rep = federate_impact_in(&ws, sym, None, 200)?;
            let elapsed = start.elapsed();
            unsynced_baselines.push((sym.clone(), serde_json::to_value(&rep)?, elapsed));
        }
    }

    // 2. Clean cold sync benchmark.
    remove_cache(&cache_path);
    let sync_start = Instant::now();
    let report = sync_workspace_index(&ws)?;
    let sync_elapsed = sync_start.elapsed();
    let sync_peak_rss = peak_rss_mib();

    // Checkpoint WAL so the main SQLite file reflects exact on-disk size.
    {
        let conn = Connection::open(&cache_path)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    let db_bytes = std::fs::metadata(&cache_path)?.len();
    let db_mib = db_bytes as f64 / (1024.0 * 1024.0);

    let conn = Connection::open_with_flags(&cache_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let schema_version: i32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    let symbol_refs_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM symbol_refs", [], |r| r.get(0))?;
    let bare_names_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM ws_bare_names", [], |r| r.get(0))?;
    let symbols_rows: i64 = conn.query_row("SELECT COUNT(*) FROM ws_symbols", [], |r| r.get(0))?;
    let files_rows: i64 = conn.query_row("SELECT COUNT(*) FROM ws_files", [], |r| r.get(0))?;
    drop(conn);

    println!(
        "workspace_sync schema_v={schema_version} repos_synced={} wall_s={:.3} peak_rss_mib={:.2} db_mib={:.2} symbol_refs_rows={symbol_refs_rows} bytes_per_ref={:.1} ws_bare_names={bare_names_rows} ws_symbols={symbols_rows} ws_files={files_rows}",
        report.repos_synced,
        sync_elapsed.as_secs_f64(),
        sync_peak_rss,
        db_mib,
        if symbol_refs_rows > 0 {
            db_bytes as f64 / symbol_refs_rows as f64
        } else {
            0.0
        },
    );

    if mode == "sync-only" {
        return Ok(());
    }

    // 3. Synced impact timing (3 rounds) + strict JSON parity against unsynced baseline.
    for (sym, unsynced_json, unsynced_dur) in &unsynced_baselines {
        let mut synced_times = Vec::with_capacity(IMPACT_ROUNDS);
        for round in 0..IMPACT_ROUNDS {
            let start = Instant::now();
            let rep = federate_impact_in(&ws, sym, None, 200)?;
            synced_times.push(start.elapsed());
            if round == 0 {
                let synced_json = serde_json::to_value(&rep)?;
                ensure!(
                    *unsynced_json == synced_json,
                    "parity mismatch for symbol `{sym}` between unsynced and synced federate_impact_in"
                );
            }
        }
        let min_synced = synced_times
            .iter()
            .min()
            .copied()
            .unwrap_or_default()
            .as_secs_f64();
        println!(
            "parity_ok symbol={sym} unsynced_s={:.3} synced_min_s={min_synced:.4}",
            unsynced_dur.as_secs_f64(),
        );
    }

    Ok(())
}
