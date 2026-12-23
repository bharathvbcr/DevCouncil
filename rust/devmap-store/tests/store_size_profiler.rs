//! Store-size profiler test on the `devcouncil_scripts` (`scripts/`) corpus.
//!
//! Measures per-table / per-index byte usage via SQLite `dbstat` and sums all
//! sidecar files beside `devmap.sqlite` on both a cold build and after a
//! one-file incremental edit, asserting that total store footprint stays well
//! below the 14.0 MiB competitive target (`codebase-memory-mcp` baseline).

use std::path::{Path, PathBuf};

use devmap_extract::extract_tree_with_report;
use devmap_resolve::Resolver;
use devmap_store::Store;

const STORE_SIZE_LIMIT_BYTES: u64 = 14 * 1024 * 1024;

fn repo_scripts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .canonicalize()
        .expect("scripts/ directory should exist in DevCouncil repo")
}

fn dir_size_breakdown(dir: &Path) -> (u64, Vec<(String, u64)>) {
    let mut entries: Vec<(String, u64)> = Vec::new();
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let size = if path.is_dir() {
                let (sub_total, _) = dir_size_breakdown(&path);
                sub_total
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            total = total.saturating_add(size);
            entries.push((name, size));
        }
    }
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    (total, entries)
}

fn copy_scripts_corpus(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("create temp corpus dir");
    for entry in std::fs::read_dir(src).expect("read scripts dir").flatten() {
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_file() {
            std::fs::copy(&path, &target).expect("copy script file");
        }
    }
}

#[test]
fn devcouncil_scripts_store_size_profiler_stays_below_14_mib() {
    let scripts_src = repo_scripts_dir();
    let work_dir = std::env::temp_dir().join(format!(
        "devmap-store-size-profiler-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let corpus_dir = work_dir.join("corpus");
    let state_dir = work_dir.join("state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    copy_scripts_corpus(&scripts_src, &corpus_dir);

    let db_path = state_dir.join("devmap.sqlite");
    let store = Store::open(&db_path).expect("open store");

    // Cold build of devcouncil_scripts.
    let (extractions, _discovery) =
        extract_tree_with_report(&corpus_dir).expect("extract scripts corpus");
    assert!(
        extractions.len() >= 50,
        "expected devcouncil_scripts to contain >= 50 files, got {}",
        extractions.len()
    );
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver
        .resolve_all(&extractions)
        .expect("resolve scripts corpus");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save cold generation");
    let _ = store.checkpoint_wal();

    let (cold_total_bytes, cold_files) = dir_size_breakdown(&state_dir);

    // Query SQLite dbstat for per-table / per-index byte usage.
    let (rows, unresolved_texts_count) = {
        let conn = rusqlite::Connection::open(&db_path).expect("open sqlite for dbstat");
        let mut stmt = conn
            .prepare(
                "SELECT name, SUM(pgsize) AS bytes, COUNT(*) AS pages \
                 FROM dbstat GROUP BY name ORDER BY bytes DESC LIMIT 20",
            )
            .expect("prepare dbstat query");
        let rows: Vec<(String, i64, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query dbstat")
            .collect::<Result<_, _>>()
            .expect("collect dbstat rows");
        let unresolved_texts_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM unresolved_texts", [], |r| r.get(0))
            .expect("count unresolved_texts");
        (rows, unresolved_texts_count)
    };

    eprintln!(
        "\n=== devcouncil_scripts store-size profile ({} files) ===",
        extractions.len()
    );
    eprintln!(
        "Cold total (DB + sidecars): {} bytes ({:.2} MiB)",
        cold_total_bytes,
        cold_total_bytes as f64 / (1024.0 * 1024.0)
    );
    for (name, bytes) in &cold_files {
        eprintln!("  file  {:<36} {:>10} bytes", name, bytes);
    }
    eprintln!("Top SQLite dbstat relations (unresolved_texts={unresolved_texts_count}):");
    for (name, bytes, pages) in &rows {
        eprintln!(
            "  table {:<36} {:>10} bytes ({:>4} pages)",
            name, bytes, pages
        );
    }

    assert!(
        !rows.is_empty(),
        "dbstat should report non-empty table usage"
    );
    assert!(
        cold_total_bytes < STORE_SIZE_LIMIT_BYTES,
        "cold store size {} bytes ({:.2} MiB) exceeded 14.0 MiB limit",
        cold_total_bytes,
        cold_total_bytes as f64 / (1024.0 * 1024.0)
    );
    // Explained unresolved classes should share canonical reason strings instead
    // of creating thousands of per-file/per-callee entries in unresolved_texts.
    assert!(
        unresolved_texts_count < 1000,
        "expected unresolved_texts to stay compact (< 1000), got {unresolved_texts_count}"
    );

    // One-file incremental edit + prune + vacuum_if_needed.
    let edit_target = corpus_dir.join("check-workflows.mjs");
    if edit_target.is_file() {
        let mut content = std::fs::read_to_string(&edit_target).expect("read edit target");
        content.push_str("\n// store-size-profiler-touch\n");
        std::fs::write(&edit_target, content).expect("write edit target");
        let (extractions2, _discovery2) =
            extract_tree_with_report(&corpus_dir).expect("re-extract corpus");
        let mut resolver2 = Resolver::new();
        resolver2.index_extractions(&extractions2);
        let resolution2 = resolver2
            .resolve_all(&extractions2)
            .expect("re-resolve scripts corpus");
        let analysis2 = devmap_analyze::analyze(&extractions2, &resolution2);
        store
            .save_generation(&extractions2, &resolution2, &analysis2)
            .expect("save edited generation");
        let _ = store.prune_generations_except_latest(1);
        let _ = store.vacuum_if_needed();
        let _ = store.checkpoint_wal();

        let (post_edit_bytes, _) = dir_size_breakdown(&state_dir);
        eprintln!(
            "Post-edit total (DB + sidecars): {} bytes ({:.2} MiB)",
            post_edit_bytes,
            post_edit_bytes as f64 / (1024.0 * 1024.0)
        );
        assert!(
            post_edit_bytes < STORE_SIZE_LIMIT_BYTES,
            "post-edit store size {} bytes ({:.2} MiB) exceeded 14.0 MiB limit",
            post_edit_bytes,
            post_edit_bytes as f64 / (1024.0 * 1024.0)
        );
    }

    drop(store);
    let _ = std::fs::remove_dir_all(&work_dir);
}
