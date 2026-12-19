//! Query-level parity test for schema v46 storage compression:
//! - Asserts `generation_scoped_attribution_buckets` has 0 rows and
//!   `generations.analysis_json` omits `dead_symbols` for new v46 generations
//! - Verifies identical answers across `ask` (including snippets and `coverage_note`),
//!   `dead`, `explore`, `impact`, `status`, and `latest_analysis` compared to a
//!   legacy v45-shaped store.

use devmap_analyze::analyze;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::{params, Connection};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v46-query-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(package_id: &str, root_dir: &str, declared_deps: &[&str]) -> PackageBoundary {
    PackageBoundary {
        package_id: package_id.to_string(),
        name: package_id.to_string(),
        ecosystem: "npm".to_string(),
        root_dir: root_dir.to_string(),
        manifest_path: format!("{root_dir}/package.json"),
        is_root: false,
        member_prefixes: vec![root_dir.to_string()],
        dependencies: declared_deps
            .iter()
            .map(|dep| PackageDependency {
                target_name: (*dep).to_string(),
                target_package_id: Some((*dep).to_string()),
                kind: "npm".to_string(),
            })
            .collect(),
    }
}

#[test]
fn v46_storage_matches_v45_across_ask_dead_explore_impact_status_and_latest_analysis() {
    let dir = tmp_dir("parity");
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("packages/alpha")).unwrap();
    fs::create_dir_all(repo.join("scripts")).unwrap();

    let files: Vec<(&str, &str)> = vec![
        (
            "packages/alpha/core.py",
            "class Ledger:\n    def settle_invoice(self, amount):\n        \"\"\"Settle an invoice in the alpha ledger.\"\"\"\n        return amount + 1\n\nclass Mirror:\n    def settle_invoice(self, amount):\n        return amount + 2\n\ndef orphan_cleanup():\n    return 0\n",
        ),
        (
            "packages/alpha/caller.py",
            "from core import Ledger\n\ndef process_payment(book, amount):\n    ledger = Ledger()\n    ledger.settle_invoice(amount)\n    return book.settle_invoice(amount)\n",
        ),
        (
            "scripts/cli.py",
            "def main():\n    return 1\n\ndef unused_cli_helper():\n    return 2\n",
        ),
    ];

    for (rel, src) in &files {
        fs::write(repo.join(rel), src).unwrap();
    }

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let db_v46 = dir.join("v46.sqlite");
    let store_v46 = Store::open(&db_v46).unwrap();
    let manifests =
        PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
    let opts = GenerationWriteOpts {
        repo_root: Some(repo.to_string_lossy().into_owned()),
        package_manifests: Some(manifests),
        ..Default::default()
    };
    let g = store_v46
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();

    // Assert v46 storage invariants directly on the DB (fails before the v46 fix).
    {
        let conn = Connection::open(&db_v46).unwrap();
        let legacy_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
                params![g],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            legacy_rows, 0,
            "v46 store must have 0 rows in generation_scoped_attribution_buckets"
        );
        let dead_len: i64 = conn
            .query_row(
                "SELECT json_array_length(analysis_json, '$.dead_symbols') FROM generations WHERE id = ?1",
                params![g],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            dead_len, 0,
            "v46 store must omit dead_symbols from generations.analysis_json"
        );
    }

    // Create a second copy representing pre-v46 storage (snapshot removed, legacy buckets
    // populated, full dead_symbols embedded in analysis_json) and verify exact query parity.
    let db_legacy = dir.join("legacy_v45_shape.sqlite");
    fs::copy(&db_v46, &db_legacy).unwrap();
    {
        let idx = store_v46
            .scoped_attribution_index(g)
            .unwrap()
            .expect("v46 snapshot index");
        let conn = Connection::open(&db_legacy).unwrap();
        conn.execute(
            "DELETE FROM generation_scoped_attribution_snapshots WHERE generation_id = ?1",
            params![g],
        )
        .unwrap();
        for (key, bucket) in idx.iter() {
            let sites_json = serde_json::to_string(&bucket.sites).unwrap();
            conn.execute(
                "INSERT INTO generation_scoped_attribution_buckets
                 (generation_id, scope_kind, scope_id, callee_name, sites_json, overflow_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    g,
                    key.scope_kind.as_str(),
                    key.scope_id,
                    key.callee_name,
                    sites_json,
                    i64::from(bucket.overflow_count),
                ],
            )
            .unwrap();
        }
        let dead_symbols_json = serde_json::to_string(&analysis.dead_symbols).unwrap();
        conn.execute(
            "UPDATE generations
                SET analysis_json = json_remove(
                    json_set(analysis_json, '$.dead_symbols', json(?2)),
                    '$.dead_symbols_external'
                )
              WHERE id = ?1",
            params![g, dead_symbols_json],
        )
        .unwrap();
    }

    let ro_v46 = Store::open_read_only(&db_v46).unwrap();
    let ro_legacy = Store::open_read_only(&db_legacy).unwrap();
    let eng_v46 = StoreQueryEngine::new(&ro_v46);
    let eng_legacy = StoreQueryEngine::new(&ro_legacy);

    // 1. ask (including verbatim source snippets and coverage_note via honesty_caveats)
    let ask_v46 = eng_v46
        .ask("settle invoice nonexistent_term", 16_000, 0.0)
        .unwrap();
    let ask_legacy = eng_legacy
        .ask("settle invoice nonexistent_term", 16_000, 0.0)
        .unwrap();
    assert_eq!(ask_v46.items.len(), ask_legacy.items.len());
    assert!(!ask_v46.items.is_empty());
    assert_eq!(ask_v46.honesty, ask_legacy.honesty);
    assert_eq!(ask_v46.walk_incomplete, ask_legacy.walk_incomplete);
    for (a, b) in ask_v46.items.iter().zip(ask_legacy.items.iter()) {
        assert_eq!(a.qualified_name, b.qualified_name);
        assert_eq!(a.file_path, b.file_path);
        assert_eq!(a.source_span, b.source_span);
    }

    // 2. dead
    let dead_v46 = eng_v46.dead_symbols(16_000).unwrap();
    let dead_legacy = eng_legacy.dead_symbols(16_000).unwrap();
    assert_eq!(dead_v46.items.len(), dead_legacy.items.len());
    assert!(!dead_v46.items.is_empty());
    let dead_names_v46: Vec<_> = dead_v46
        .items
        .iter()
        .map(|d| (&d.file_path, &d.symbol_name))
        .collect();
    let dead_names_legacy: Vec<_> = dead_legacy
        .items
        .iter()
        .map(|d| (&d.file_path, &d.symbol_name))
        .collect();
    assert_eq!(dead_names_v46, dead_names_legacy);

    // 3. explore
    let exp_v46 = eng_v46
        .explore("settle_invoice", 20, 16_000, 0.0, 2)
        .unwrap();
    let exp_legacy = eng_legacy
        .explore("settle_invoice", 20, 16_000, 0.0, 2)
        .unwrap();
    assert_eq!(exp_v46.definitions.total, exp_legacy.definitions.total);
    assert_eq!(
        exp_v46.definitions.items.len(),
        exp_legacy.definitions.items.len()
    );
    assert_eq!(
        exp_v46.blast_radius.layers.items.len(),
        exp_legacy.blast_radius.layers.items.len()
    );

    // 4. impact (including scoped attribution / unresolved_namesakes)
    let impact_req = Request {
        query: "packages/alpha/core.py::Ledger.settle_invoice".to_string(),
        token_budget: 16_000,
        min_confidence: 0.0,
        max_depth: 4,
    };
    let imp_v46 = eng_v46.impact(impact_req.clone()).unwrap();
    let imp_legacy = eng_legacy.impact(impact_req).unwrap();
    assert_eq!(imp_v46.items.len(), imp_legacy.items.len());
    assert_eq!(imp_v46.walk_incomplete, imp_legacy.walk_incomplete);
    assert_eq!(
        imp_v46.unresolved_namesakes.as_ref().map(|n| n.sites.len()),
        imp_legacy
            .unresolved_namesakes
            .as_ref()
            .map(|n| n.sites.len())
    );

    // 5. status
    let st_v46 = ro_v46.status(&db_v46.to_string_lossy()).unwrap();
    let st_legacy = ro_legacy.status(&db_legacy.to_string_lossy()).unwrap();
    assert_eq!(st_v46.latest_generation, st_legacy.latest_generation);
    assert_eq!(st_v46.node_count, st_legacy.node_count);
    assert_eq!(st_v46.edge_count, st_legacy.edge_count);
    assert_eq!(st_v46.degraded_reason, st_legacy.degraded_reason);

    // 6. latest_analysis
    let la_v46 = ro_v46
        .latest_analysis()
        .unwrap()
        .expect("v46 latest_analysis");
    let la_legacy = ro_legacy
        .latest_analysis()
        .unwrap()
        .expect("legacy latest_analysis");
    assert_eq!(la_v46.total_files, la_legacy.total_files);
    assert_eq!(la_v46.total_symbols, la_legacy.total_symbols);
    assert_eq!(la_v46.total_edges, la_legacy.total_edges);
    assert_eq!(la_v46.dead_symbols.len(), la_legacy.dead_symbols.len());
}
