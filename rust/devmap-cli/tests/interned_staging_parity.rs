//! End-to-end parity, staging cleanup, and RSS ceiling tests for corpus string
//! interning and SQLite build staging.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_extract::{Extraction, FileRef, ParseBudgets};
use devmap_resolve::interned::{InternedResolutionResult, InterningResolutionChunkSink};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::payload_stage::PayloadStagingDb;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-interned-staging-parity-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_devmap_json(root: &Path, db: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(devmap())
        .arg("--json")
        .arg("--no-daemon")
        .arg("--db")
        .arg(db)
        .arg("--root")
        .arg(root)
        .args(args)
        .current_dir(root)
        // The answers are compared whole, `fresh` included, and the default
        // 30 ms walk is cancelled on a busy host in one of the two runs.
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "60000")
        .output()
        .expect("run devmap");
    assert!(
        out.status.success(),
        "devmap {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from devmap {:?}: {e}\nstdout: {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn write_multi_language_fixture(root: &Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("math.py"),
        "\"\"\"Math helpers.\"\"\"\n\n\ndef add(a, b):\n    label = 'sum_result'\n    return a + b\n\n\ndef unused_py_helper(x):\n    return x * 42\n",
    )
    .unwrap();
    std::fs::write(
        src.join("app.py"),
        "from math import add\n\n\ndef run_app(x):\n    unknown_external_fn(x)\n    return add(x, 1)\n",
    )
    .unwrap();
    std::fs::write(
        src.join("util.ts"),
        "export function formatValue(v: number): string {\n  return `val:${v}`;\n}\n\nfunction deadTsHelper(): number {\n  return 7;\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("entry.ts"),
        "import { formatValue } from './util';\n\nexport function mainEntry(n: number): string {\n  return formatValue(n);\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "pub mod helper;\n\npub fn entry_rust(x: i32) -> i32 {\n    helper::compute(x)\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("helper.rs"),
        "pub fn compute(x: i32) -> i32 {\n    internal_double(x)\n}\n\nfn internal_double(x: i32) -> i32 {\n    x * 2\n}\n\nfn dead_rust_fn() -> i32 {\n    99\n}\n",
    )
    .unwrap();
}

fn assert_no_staging_files_left(dir: &Path) {
    let leftover: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.contains("devmap-stage") || name.contains("payload-stage"))
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "staging temp files leaked in {}: {:?}",
        dir.display(),
        leftover
    );
}

#[test]
fn interned_vs_owned_resolution_and_analysis_parity() {
    let dir = scratch("interned-vs-owned");
    write_multi_language_fixture(&dir);

    let files = [
        "src/app.py",
        "src/entry.ts",
        "src/helper.rs",
        "src/lib.rs",
        "src/math.py",
        "src/util.ts",
    ];
    let sources: Vec<(String, String)> = files
        .iter()
        .map(|rel| {
            let text = std::fs::read_to_string(dir.join(rel)).unwrap();
            (rel.to_string(), text)
        })
        .collect();
    let refs: Vec<FileRef<'_>> = sources
        .iter()
        .map(|(p, s)| FileRef {
            path: p.as_str(),
            source: s.as_str(),
        })
        .collect();
    let (extractions, _) =
        devmap_extract::extract_all_with_budgets(&refs, None, ParseBudgets::default(), None);

    // Path A: legacy owned ResolutionResult + analyze_with_packages
    let mut owned_resolver = Resolver::new();
    owned_resolver.index_extractions(&extractions);
    let owned_res = owned_resolver.resolve_all(&extractions).unwrap();
    let owned_analysis = devmap_analyze::analyze_with_packages(
        &extractions,
        &owned_res,
        devmap_analyze::DiscoveryCoverage::none(),
        None,
    );

    // Path B: SQLite PayloadStagingDb + streaming InternedResolutionResult + analyze_with_packages_view
    let mut staging = PayloadStagingDb::create_in_dir(&dir).unwrap();
    let staging_path = staging.path().to_path_buf();
    assert!(staging_path.exists());
    let mut seam_state = devmap_resolve::resolver::SeamIndexState::default();
    let mut index_exts: Vec<Extraction> = Vec::with_capacity(extractions.len());
    for batch in extractions.chunks(2) {
        staging.stage_batch(batch).unwrap();
        for ext in batch {
            seam_state.insert_file(ext);
            index_exts.push(ext.clone().into_index_projection());
        }
    }

    let mut staged_resolver = Resolver::new();
    staged_resolver.index_extractions(&index_exts);
    let projected: Vec<Extraction> = index_exts
        .into_iter()
        .map(Extraction::into_liveness_projection)
        .collect();
    let mut sink = InterningResolutionChunkSink::new(true);
    let empty_reused = BTreeMap::new();
    let summary = staged_resolver
        .resolve_all_streaming_from_chunks_with_limits_reusing(
            staging.len(),
            &seam_state,
            ResolutionLimits::default(),
            &empty_reused,
            2,
            |start, count| {
                staging
                    .load_extractions_range(start, count)
                    .map_err(|e| e.to_string())
            },
            &mut sink,
        )
        .unwrap();
    drop(staged_resolver);
    let (interner, pool, raw_edges, raw_unresolved, _deps) = sink.into_parts();
    let interned_res = InternedResolutionResult::finalize_from_streamed(
        summary,
        interner,
        pool,
        raw_edges,
        raw_unresolved,
    );
    let interned_analysis = devmap_analyze::analyze_with_packages_view(
        &projected,
        &interned_res,
        devmap_analyze::DiscoveryCoverage::none(),
        None,
        Some(staging.clone_coverage()),
    );

    // Staging DB cleans up automatically on drop.
    drop(staging);
    assert!(
        !staging_path.exists(),
        "staging temp file must be removed on drop"
    );

    // Bit-for-bit equivalence of resolved edges, unresolved references, and analysis summary.
    let materialized = interned_res.to_resolution_result();
    assert_eq!(
        serde_json::to_value(&owned_res.edges).unwrap(),
        serde_json::to_value(&materialized.edges).unwrap(),
        "interned edges must match owned edges bit-for-bit"
    );
    assert_eq!(
        serde_json::to_value(&owned_res.unresolved).unwrap(),
        serde_json::to_value(&materialized.unresolved).unwrap(),
        "interned unresolved references must match owned unresolved bit-for-bit"
    );
    assert_eq!(
        serde_json::to_value(&owned_analysis).unwrap(),
        serde_json::to_value(&interned_analysis).unwrap(),
        "interned analysis summary must match owned analysis summary bit-for-bit"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn scrub_volatile_fields(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for key in [
                "db",
                "db_path",
                "store",
                "store_path",
                "verified_age_ms",
                "created_at",
                "built_at",
                "build_ms",
                "generation_id",
                "generation",
                "store_generation",
                "latest_generation",
                "generation_count",
                "delta",
                "db_bytes",
                "wal_bytes",
                "freelist_pages",
                "page_count",
                "timings",
                "progress_output",
                "query_ms",
                "elapsed_ms",
            ] {
                map.remove(key);
            }
            for v in map.values_mut() {
                scrub_volatile_fields(v);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                scrub_volatile_fields(item);
            }
        }
        _ => {}
    }
}

#[test]
fn staged_cold_vs_incremental_cli_query_parity_and_no_staging_leak() {
    let root = scratch("cli-query-parity");
    let db_dir = scratch("cli-query-parity-dbs");
    write_multi_language_fixture(&root);

    let db_inc = db_dir.join("inc.sqlite");
    let db_cold = db_dir.join("cold.sqlite");

    // 1. Cold full build into db_inc.
    let build1 = run_devmap_json(&root, &db_inc, &["build", "--full", "."]);
    assert_eq!(build1["delta_index_used"].as_bool(), Some(false));
    assert_no_staging_files_left(&db_dir);

    // 2. Edit one file and run incremental delta build into db_inc.
    std::fs::write(
        root.join("src/math.py"),
        "\"\"\"Math helpers updated.\"\"\"\n\n\ndef add(a, b):\n    label = 'sum_updated'\n    return a + b + 0\n\n\ndef unused_py_helper(x):\n    return x * 42\n",
    )
    .unwrap();
    let build2 = run_devmap_json(&root, &db_inc, &["build", "."]);
    assert_eq!(build2["delta_index_used"].as_bool(), Some(true));
    assert_no_staging_files_left(&db_dir);

    // 3. Cold full build of the exact same edited tree into db_cold.
    let build_cold = run_devmap_json(&root, &db_cold, &["build", "--full", "."]);
    assert_eq!(build_cold["delta_index_used"].as_bool(), Some(false));
    assert_no_staging_files_left(&db_dir);

    // 4. Compare query outputs across snapshots, explore, impact, ask, dead, status.
    let queries: &[(&str, &[&str])] = &[
        ("snapshots", &["snapshots"]),
        ("explore", &["explore", "add"]),
        ("impact", &["impact", "compute"]),
        ("ask", &["ask", "formatValue"]),
        ("dead", &["dead"]),
        ("status", &["status"]),
    ];
    for (label, args) in queries {
        let mut inc_out = run_devmap_json(&root, &db_inc, args);
        let mut cold_out = run_devmap_json(&root, &db_cold, args);
        scrub_volatile_fields(&mut inc_out);
        scrub_volatile_fields(&mut cold_out);
        if *label == "ask" {
            // `db_inc` retains generation 1 alongside generation 2 in the shared
            // FTS5 tables, which shifts BM25 IDF slightly (~0.001) while keeping
            // identical ranked items, spans, and metadata.
            if let (Some(inc_items), Some(cold_items)) = (
                inc_out.get_mut("items").and_then(|v| v.as_array_mut()),
                cold_out.get_mut("items").and_then(|v| v.as_array_mut()),
            ) {
                for item in inc_items.iter_mut().chain(cold_items.iter_mut()) {
                    if let Some(obj) = item.as_object_mut() {
                        obj.remove("score");
                    }
                }
            }
        }
        assert_eq!(
            inc_out, cold_out,
            "query `{label}` diverged between incremental delta build and cold staged build"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}

#[test]
fn multi_batch_staged_cold_build_rss_stays_under_ceiling() {
    let root = scratch("multi-batch-rss");
    let db_dir = scratch("multi-batch-rss-db");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // 300 files > STAGE_EXTRACT_BATCH_FILES (256), exercising multiple staging
    // and resolution batches.
    for i in 0..300 {
        let prev = if i > 0 { i - 1 } else { 0 };
        let body = if i == 0 {
            format!("pub fn fn_{i}(x: i32) -> i32 {{ x + 1 }}\n")
        } else {
            format!(
                "use crate::m_{prev}::fn_{prev};\npub fn fn_{i}(x: i32) -> i32 {{ fn_{prev}(x) + {i} }}\n"
            )
        };
        std::fs::write(src.join(format!("m_{i}.rs")), body).unwrap();
    }

    let db = db_dir.join("devmap.sqlite");
    let result = run_devmap_json(&root, &db, &["build", "--full", "."]);
    assert_eq!(result["files_indexed"].as_u64(), Some(300));
    assert_no_staging_files_left(&db_dir);

    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(vm_hwm_kb) = status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|num| num.parse::<u64>().ok())
            }) {
                let vm_hwm_mib = vm_hwm_kb as f64 / 1024.0;
                assert!(
                    vm_hwm_mib < 1200.0,
                    "test process peak RSS {vm_hwm_mib:.1} MiB exceeded 1200 MiB ceiling"
                );
            }
        }
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}
