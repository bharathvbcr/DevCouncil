//! Corpus policy status reporting: `ExcludedByPolicy { rule }` and
//! `generations.policy_rule_set`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_extract::{collect_sources_with_report, extract_file, PathPolicy};
use devmap_store::{
    excluded_by_policy_inventory, CoverageGapRow, GenerationWriteOpts, Store, UNAVAILABLE_HEAD,
};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-policy-status-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn excluded_by_policy_and_rule_set_stamp_persist_and_surface_in_status() {
    let dir = tmp_dir("surface");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("build")).unwrap();
    std::fs::write(repo.join("src/app.py"), "def main():\n    return 1\n").unwrap();
    std::fs::write(
        repo.join("build/gen.py"),
        "def generated():\n    return 2\n",
    )
    .unwrap();

    let (sources, report) = collect_sources_with_report(&repo).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].0, "src/app.py");

    let excluded = excluded_by_policy_inventory(&report);
    assert!(
        excluded
            .iter()
            .any(|row| row.path == "build" && row.reason.contains("build")),
        "excluded inventory must name build/ with its rule: {excluded:?}"
    );

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    let stamp = PathPolicy::from_env().rule_set_stamp();
    store
        .save_generation_timed_with_policy(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.to_string_lossy().into_owned()),
                ..Default::default()
            },
            UNAVAILABLE_HEAD,
            Some(&excluded),
            Some(&stamp),
        )
        .unwrap();

    let status = store.status(&db_path.to_string_lossy()).unwrap();
    assert_eq!(status.coverage_gaps.excluded_by_policy.total, 1);
    assert_eq!(
        status.coverage_gaps.excluded_by_policy.shown,
        vec![CoverageGapRow {
            path: "build".to_string(),
            reason: excluded[0].reason.clone(),
        }]
    );
    assert_eq!(status.policy_rule_set.as_deref(), Some(stamp.as_str()));
    assert_eq!(status.policy_stamp_current, Some(true));
    assert_eq!(store.latest_excluded_by_policy().unwrap(), excluded);

    // An incremental write that does not re-evaluate policy preserves the
    // existing policy stamp and excludes, while a build under a changed rule
    // set marks the stamp stale.
    let stale_stamp =
        PathPolicy::with_env_excludes(vec!["custom_out".to_string()]).rule_set_stamp();
    store
        .save_generation_timed_with_policy(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                affected_paths: vec!["src/app.py".to_string()],
                repo_root: Some(repo.to_string_lossy().into_owned()),
                architecture: Some(devmap_store::derive_generation_architecture(
                    0,
                    &extractions,
                    &resolution,
                    &analysis,
                )),
                ..Default::default()
            },
            UNAVAILABLE_HEAD,
            None,
            Some(&stale_stamp),
        )
        .unwrap();

    let stale_status = store.status(&db_path.to_string_lossy()).unwrap();
    assert_eq!(stale_status.coverage_gaps.excluded_by_policy.total, 1);
    assert_eq!(
        stale_status.policy_rule_set.as_deref(),
        Some(stale_stamp.as_str())
    );
    assert_eq!(stale_status.policy_stamp_current, Some(false));

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
