//! Benchmark for `devmap workspace sync` and synced vs unsynced `devmap federate impact`.
//!
//! Measurement only, dependency-free (uses `std::time::Instant` and Unix `getrusage`).
//!
//! ```sh
//! # Benchmark a real multi-repo workspace (e.g. GitPulse + DevCouncil):
//! cargo run --release --locked -p devmap-query --example workspace_sync_bench -- \
//!     --workspace /path/to/workspace.json --symbol Store --rounds 3
//!
//! # Or run against a built-in synthetic 2-repo workspace (requires `parse` feature):
//! cargo run --release --locked -p devmap-query --example workspace_sync_bench
//! ```
//!
//! In default `--mode all`, the harness re-executes itself in isolated child
//! processes for `sync`, `impact-synced`, and `impact-unsynced` so each phase
//! reports its own true OS Peak RSS (`ru_maxrss`) rather than sharing a single
//! process high-water mark.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use devmap_query::{
    federate_impact_in, sync_workspace_index, workspace_index_path, FederateOptions, Freshness,
    OpenedWorkspace,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    All,
    Sync,
    ImpactSynced,
    ImpactUnsynced,
}

struct Args {
    workspace: Option<PathBuf>,
    symbol: Option<String>,
    rounds: usize,
    mode: Mode,
    dump_json: Option<PathBuf>,
    skip_unsynced: bool,
}

fn parse_args() -> Args {
    let mut workspace = None;
    let mut symbol = None;
    let mut rounds = 3usize;
    let mut mode = Mode::All;
    let mut dump_json = None;
    let mut skip_unsynced = false;

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--workspace" => {
                workspace = Some(PathBuf::from(
                    it.next().expect("--workspace requires a path"),
                ));
            }
            "--symbol" => {
                symbol = Some(it.next().expect("--symbol requires a symbol name"));
            }
            "--rounds" => {
                rounds = it
                    .next()
                    .expect("--rounds requires a number")
                    .parse()
                    .expect("--rounds must be a positive integer");
            }
            "--mode" => {
                mode = match it.next().expect("--mode requires a value").as_str() {
                    "all" => Mode::All,
                    "sync" => Mode::Sync,
                    "impact-synced" => Mode::ImpactSynced,
                    "impact-unsynced" => Mode::ImpactUnsynced,
                    other => panic!("unknown --mode `{other}`"),
                };
            }
            "--dump-json" => {
                dump_json = Some(PathBuf::from(
                    it.next().expect("--dump-json requires a path"),
                ));
            }
            "--skip-unsynced" => {
                skip_unsynced = true;
            }
            other => panic!("unknown argument `{other}`"),
        }
    }

    Args {
        workspace,
        symbol,
        rounds: rounds.max(1),
        mode,
        dump_json,
        skip_unsynced,
    }
}

/// Process Peak RSS in MiB via `getrusage(RUSAGE_SELF)` on Unix.
fn peak_rss_mib() -> f64 {
    #[cfg(unix)]
    {
        // SAFETY: `rusage` is a plain C struct zero-initialized before passing to `getrusage`.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `RUSAGE_SELF` with a valid mutable pointer is always safe.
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
    {
        0.0
    }
}

fn open_workspace(manifest: &Path) -> OpenedWorkspace {
    OpenedWorkspace::from_manifest(
        manifest,
        &FederateOptions {
            allow_external_roots: true,
            registry_owner: None,
        },
        Freshness::GenerationOnly,
    )
    .expect("open workspace manifest")
}

fn remove_cache_files(cache_path: &Path) {
    let _ = std::fs::remove_file(cache_path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", cache_path.display()));
        let _ = std::fs::remove_file(sidecar);
    }
}

fn file_size_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn run_sync(manifest: &Path) {
    let cache_path = workspace_index_path(manifest);
    remove_cache_files(&cache_path);

    let ws = open_workspace(manifest);
    let started = Instant::now();
    let report = sync_workspace_index(&ws).expect("sync_workspace_index");
    let elapsed = started.elapsed();

    // Checkpoint WAL so the main SQLite file size reflects the full persisted DB.
    {
        let conn = rusqlite::Connection::open(&cache_path).expect("open synced cache");
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    let db_bytes = file_size_bytes(&cache_path);
    let wal_bytes = file_size_bytes(&PathBuf::from(format!("{}-wal", cache_path.display())));
    let total_bytes = db_bytes + wal_bytes;

    let conn = rusqlite::Connection::open(&cache_path).expect("inspect synced cache");
    let schema_version: i32 = conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap_or(0);
    let symbol_refs_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbol_refs", [], |r| r.get(0))
        .unwrap_or(0);
    let exported_defs_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM exported_definitions", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    let imports_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM repo_imports", [], |r| r.get(0))
        .unwrap_or(0);

    println!(
        "sync: wall={:.3}s peak_rss={:.2}MiB db={:.2}MiB ({total_bytes}B) schema=v{schema_version} repos_synced={} degraded={} symbol_refs={symbol_refs_rows} exported_defs={exported_defs_rows} repo_imports={imports_rows}",
        elapsed.as_secs_f64(),
        peak_rss_mib(),
        total_bytes as f64 / (1024.0 * 1024.0),
        report.repos_synced,
        report.repos_degraded.len(),
    );
}

fn pick_default_symbol(manifest: &Path) -> String {
    let cache_path = workspace_index_path(manifest);
    if let Ok(conn) = rusqlite::Connection::open(&cache_path) {
        if let Ok(sym) = conn.query_row(
            "SELECT bare_name FROM exported_definitions
             WHERE bare_name != '' AND length(bare_name) >= 5
             GROUP BY bare_name
             ORDER BY COUNT(*) DESC, bare_name ASC
             LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            return sym;
        }
    }
    "Store".to_string()
}

fn run_impact(manifest: &Path, symbol: &str, rounds: usize, label: &str, dump_json: Option<&Path>) {
    let ws = open_workspace(manifest);
    let mut times: Vec<Duration> = Vec::with_capacity(rounds);
    let mut last_report = None;
    for _ in 0..rounds {
        let started = Instant::now();
        let report = federate_impact_in(&ws, symbol, None, 200).expect("federate_impact_in");
        times.push(started.elapsed());
        last_report = Some(report);
    }
    times.sort();
    let min_t = times[0];
    let med_t = times[times.len() / 2];
    let report = last_report.expect("at least one round");
    if let Some(out) = dump_json {
        let json = serde_json::to_string(&report).expect("serialize report");
        std::fs::write(out, json).expect("write report json");
    }
    println!(
        "{label}: symbol={symbol} rounds={rounds} min={:.3}s median={:.3}s peak_rss={:.2}MiB defining={} hits={} complete={}",
        min_t.as_secs_f64(),
        med_t.as_secs_f64(),
        peak_rss_mib(),
        report.defining_repos.len(),
        report.hits.len(),
        report.complete,
    );
}

fn run_child(exe: &Path, args: &[String]) {
    let status = Command::new(exe)
        .args(args)
        .status()
        .expect("spawn child benchmark phase");
    assert!(status.success(), "child phase failed: {args:?}");
}

#[cfg(feature = "parse")]
fn build_synthetic_workspace() -> (PathBuf, PathBuf, String) {
    let base = std::env::temp_dir().join(format!("devmap-ws-sync-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let lib = base.join("core-lib");
    let app = base.join("app-svc");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&app).unwrap();

    let mut lib_files: Vec<(String, String)> =
        vec![("package.json".into(), r#"{"name": "@bench/core"}"#.into())];
    for f in 0..20 {
        let mut src = format!("export function coreExport_{f}(x: number): number {{\n");
        for i in 0..40 {
            src.push_str(&format!("  x += localLibHelper_{f}_{i}(x);\n"));
        }
        src.push_str("  return x;\n}\n");
        for i in 0..40 {
            src.push_str(&format!(
                "function localLibHelper_{f}_{i}(v: number): number {{ return v + {i}; }}\n"
            ));
        }
        lib_files.push((format!("src/mod_{f}.ts"), src));
    }

    let mut app_files: Vec<(String, String)> =
        vec![("package.json".into(), r#"{"name": "@bench/app"}"#.into())];
    for f in 0..30 {
        let target_idx = f % 20;
        let mut src = format!(
            "import {{ coreExport_{target_idx} }} from '@bench/core';\n\
             export function appEntry_{f}(x: number): number {{\n\
               let acc = coreExport_{target_idx}(x);\n"
        );
        for i in 0..60 {
            src.push_str(&format!("  acc += localAppHelper_{f}_{i}(acc);\n"));
        }
        src.push_str("  return acc;\n}\n");
        for i in 0..60 {
            src.push_str(&format!(
                "function localAppHelper_{f}_{i}(v: number): number {{ return v + {i}; }}\n"
            ));
        }
        app_files.push((format!("src/svc_{f}.ts"), src));
    }

    for (root, files) in [(&lib, &lib_files), (&app, &app_files)] {
        for (rel, body) in files {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        let db = devmap_extract::paths::store_path(root);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = devmap_store::Store::open(&db).unwrap();
        let exts = devmap_extract::extract_tree(root).unwrap();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(root.display().to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    let manifest = base.join("workspace.json");
    let body = serde_json::json!({
        "version": 1,
        "repos": [
            { "name": "core-lib", "root": lib.display().to_string() },
            { "name": "app-svc", "root": app.display().to_string() },
        ]
    });
    std::fs::write(&manifest, serde_json::to_string_pretty(&body).unwrap()).unwrap();
    (base, manifest, "coreExport_0".to_string())
}

fn main() {
    let args = parse_args();
    let (manifest, default_sym, temp_cleanup): (PathBuf, Option<String>, Option<PathBuf>) =
        match args.workspace {
            Some(path) => (path, None, None),
            None => {
                #[cfg(feature = "parse")]
                {
                    let (dir, manifest, sym) = build_synthetic_workspace();
                    (manifest, Some(sym), Some(dir))
                }
                #[cfg(not(feature = "parse"))]
                {
                    panic!("--workspace <path> is required when built without the `parse` feature");
                }
            }
        };

    match args.mode {
        Mode::Sync => {
            run_sync(&manifest);
        }
        Mode::ImpactSynced => {
            let sym = args
                .symbol
                .or(default_sym)
                .unwrap_or_else(|| pick_default_symbol(&manifest));
            run_impact(
                &manifest,
                &sym,
                args.rounds,
                "impact-synced",
                args.dump_json.as_deref(),
            );
        }
        Mode::ImpactUnsynced => {
            let sym = args
                .symbol
                .or(default_sym)
                .unwrap_or_else(|| pick_default_symbol(&manifest));
            run_impact(
                &manifest,
                &sym,
                args.rounds,
                "impact-unsynced",
                args.dump_json.as_deref(),
            );
        }
        Mode::All => {
            let exe = std::env::current_exe().expect("current_exe");
            let ws_str = manifest.display().to_string();

            // 1. Isolated sync phase
            run_child(
                &exe,
                &[
                    "--workspace".into(),
                    ws_str.clone(),
                    "--mode".into(),
                    "sync".into(),
                ],
            );

            let sym = args
                .symbol
                .or(default_sym)
                .unwrap_or_else(|| pick_default_symbol(&manifest));
            let rounds_str = args.rounds.to_string();
            let synced_json = std::env::temp_dir().join(format!(
                "devmap-ws-bench-synced-{}.json",
                std::process::id()
            ));
            let unsynced_json = std::env::temp_dir().join(format!(
                "devmap-ws-bench-unsynced-{}.json",
                std::process::id()
            ));

            // 2. Isolated synced impact phase
            run_child(
                &exe,
                &[
                    "--workspace".into(),
                    ws_str.clone(),
                    "--symbol".into(),
                    sym.clone(),
                    "--rounds".into(),
                    rounds_str.clone(),
                    "--mode".into(),
                    "impact-synced".into(),
                    "--dump-json".into(),
                    synced_json.display().to_string(),
                ],
            );

            // 3. Isolated unsynced impact phase + strict JSON parity check
            if !args.skip_unsynced {
                let cache_path = workspace_index_path(&manifest);
                let backup_path = PathBuf::from(format!("{}.bench-bak", cache_path.display()));
                std::fs::rename(&cache_path, &backup_path).expect("temporarily move cache aside");
                for suffix in ["-wal", "-shm"] {
                    let sidecar = PathBuf::from(format!("{}{suffix}", cache_path.display()));
                    let _ = std::fs::remove_file(sidecar);
                }

                run_child(
                    &exe,
                    &[
                        "--workspace".into(),
                        ws_str,
                        "--symbol".into(),
                        sym.clone(),
                        "--rounds".into(),
                        rounds_str,
                        "--mode".into(),
                        "impact-unsynced".into(),
                        "--dump-json".into(),
                        unsynced_json.display().to_string(),
                    ],
                );

                std::fs::rename(&backup_path, &cache_path).expect("restore workspace cache");

                let synced_bytes = std::fs::read(&synced_json).expect("read synced json");
                let unsynced_bytes = std::fs::read(&unsynced_json).expect("read unsynced json");
                let synced_val: serde_json::Value =
                    serde_json::from_slice(&synced_bytes).expect("parse synced json");
                let unsynced_val: serde_json::Value =
                    serde_json::from_slice(&unsynced_bytes).expect("parse unsynced json");
                assert_eq!(
                    synced_val, unsynced_val,
                    "parity mismatch between synced and unsynced federate_impact_in for `{sym}`"
                );
                println!("parity: EXACT MATCH (synced == unsynced for `{sym}`)");
            }

            let _ = std::fs::remove_file(&synced_json);
            let _ = std::fs::remove_file(&unsynced_json);
        }
    }

    if let Some(dir) = temp_cleanup {
        let _ = std::fs::remove_dir_all(dir);
    }
}
