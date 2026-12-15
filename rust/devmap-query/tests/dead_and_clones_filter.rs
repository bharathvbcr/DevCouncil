//! Unified filter and diff-delta contract tests for `StoreQueryEngine::dead_symbols_filtered`
//! and `StoreQueryEngine::clones_filtered`.

use std::collections::HashSet;

use devmap_analyze::{candidates_from_extractions, CloneDeltaStatus};
use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_query::{
    CloneBaseline, ClonesQueryFilter, DeadQueryFilter, DiffScope, StoreQueryEngine,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

const CLONE_BODY_A: &str = "\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        else:\n            total -= row.penalty\n    return total\n";
const CLONE_BODY_B: &str = "\n    acc = 1\n    for item in items:\n        if item.enabled:\n            acc = acc * item.factor + offset\n        else:\n            acc = acc - item.drain\n    return acc\n";

fn store_of(files: &[(&str, &str)]) -> Store {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
    store
}

#[test]
fn dead_symbols_filtered_scopes_rows_clusters_and_echoes_scope() {
    let store = store_of(&[
        (
            "backend/old.go",
            "package old\n\nfunc legacyDeadA() int { return 1 }\n\nfunc legacyDeadB() int { return legacyDeadA() }\n",
        ),
        (
            "frontend/new.rs",
            "fn unused_rs() -> i32 {\n    42\n}\n",
        ),
        (
            "frontend/other.ts",
            "function unusedTs(): number {\n  return 7;\n}\n",
        ),
    ]);

    let engine = StoreQueryEngine::new(&store);

    // Unfiltered baseline has scope == None.
    let baseline = engine.dead_symbols(10_000).unwrap();
    assert!(baseline.scope.is_none());
    assert!(baseline.total >= 2);

    // Filter by path + language.
    let filter = DeadQueryFilter {
        paths: vec!["frontend".to_string()],
        languages: vec!["rust".to_string()],
        kinds: Vec::new(),
        min_confidence: 0.5,
        diff: None,
    };
    let filtered = engine
        .dead_symbols_with_filter(10_000, Some(&filter))
        .unwrap();
    assert!(
        filtered
            .items
            .iter()
            .all(|hit| hit.file_path == "frontend/new.rs"),
        "unexpected hits: {:?}",
        filtered.items
    );
    assert!(
        !filtered.items.is_empty(),
        "expected unused_rs to be reported; baseline={:?}, filtered={:?}",
        baseline.items,
        filtered.items
    );
    let scope = filtered.scope.expect("filtered dead must echo scope");
    assert_eq!(scope.paths, vec!["frontend".to_string()]);
    assert_eq!(scope.languages, vec!["rust".to_string()]);
    assert_eq!(scope.min_confidence, Some(0.5));
    assert_eq!(scope.files, 1);
    assert_eq!(scope.corpus_files, 3);
    assert!(scope.since.is_none());

    // Diff scope echoes since/until/changed_files and narrows results.
    let diff_filter = DeadQueryFilter {
        paths: Vec::new(),
        languages: Vec::new(),
        kinds: Vec::new(),
        min_confidence: 0.0,
        diff: Some(DiffScope {
            since: "HEAD~1".to_string(),
            until: "abc123".to_string(),
            changed_files: vec!["frontend/other.ts".to_string()],
        }),
    };
    let diff_res = engine
        .dead_symbols_with_filter(10_000, Some(&diff_filter))
        .unwrap();
    assert!(
        diff_res
            .items
            .iter()
            .all(|hit| hit.file_path == "frontend/other.ts"),
        "unexpected diff hits: {:?}",
        diff_res.items
    );
    let diff_scope = diff_res.scope.expect("diff dead must echo scope");
    assert_eq!(diff_scope.since.as_deref(), Some("HEAD~1"));
    assert_eq!(diff_scope.until.as_deref(), Some("abc123"));
    assert_eq!(diff_scope.changed_files, Some(1));
}

#[test]
fn dead_symbols_filtered_refuses_invalid_min_confidence() {
    let store = store_of(&[("a.py", "def f():\n    return 1\n")]);
    let engine = StoreQueryEngine::new(&store);
    for bad in [f32::NAN, -0.1, 1.1] {
        let filter = DeadQueryFilter {
            min_confidence: bad,
            ..Default::default()
        };
        assert!(
            engine
                .dead_symbols_with_filter(10_000, Some(&filter))
                .is_err(),
            "expected min_confidence={bad} to be refused"
        );
    }
}

#[test]
fn clones_filtered_classifies_new_expanded_unchanged_and_preserves_full_corpus_members() {
    let shared_fn = format!("def compute(rows, rate):{CLONE_BODY_A}");
    let new_fn = format!("def fold(items, offset):{CLONE_BODY_B}");
    let unchanged_fn = "\
def stable(pairs):
    result = {}
    idx = 0
    while idx < len(pairs):
        k, v = pairs[idx]
        if k not in result:
            result[k] = [v]
        else:
            result[k].append(v)
        idx += 1
    return result
"
    .to_string();

    // Baseline corpus:
    // - shared/a.py + shared/b.py (2 members) -> will expand to 3 when feat/c.py is added
    // - existing/x.py + existing/y.py (2 members) -> will remain unchanged
    let base_exts = vec![
        extract_file("shared/a.py", &shared_fn),
        extract_file("shared/b.py", &shared_fn),
        extract_file("existing/x.py", &unchanged_fn),
        extract_file("existing/y.py", &unchanged_fn),
    ];
    let base_candidates = candidates_from_extractions(&base_exts);

    // Head corpus adds feat/c.py (expanding shared) and feat/d1.py + feat/d2.py (brand new pair).
    let store = store_of(&[
        ("shared/a.py", &shared_fn),
        ("shared/b.py", &shared_fn),
        ("feat/c.py", &shared_fn),
        ("feat/d1.py", &new_fn),
        ("feat/d2.py", &new_fn),
        ("existing/x.py", &unchanged_fn),
        ("existing/y.py", &unchanged_fn),
    ]);
    let engine = StoreQueryEngine::new(&store);

    // 1) Full baseline, delta_only = false -> classifies new, expanded, unchanged.
    let diff = DiffScope {
        since: "base".to_string(),
        until: "head".to_string(),
        changed_files: vec![
            "feat/c.py".to_string(),
            "feat/d1.py".to_string(),
            "feat/d2.py".to_string(),
        ],
    };
    let report = engine
        .clones_filtered(
            10_000,
            None,
            0,
            Some(&ClonesQueryFilter {
                paths: Vec::new(),
                languages: Vec::new(),
                diff: Some(diff.clone()),
                delta_only: false,
                baseline: Some(CloneBaseline::Full(base_candidates.clone())),
            }),
        )
        .unwrap();
    // Since diff changed_files is active, only groups touching feat/c.py, feat/d1.py, feat/d2.py are returned.
    assert_eq!(report.groups.items.len(), 2, "groups: {:?}", report.groups);

    let expanded = report
        .groups
        .items
        .iter()
        .find(|g| g.members.iter().any(|m| m.file_path == "feat/c.py"))
        .expect("expanded group present");
    assert_eq!(expanded.delta, Some(CloneDeltaStatus::Expanded));
    // Full-corpus members must include untouched shared/a.py and shared/b.py!
    let exp_paths: HashSet<&str> = expanded
        .members
        .iter()
        .map(|m| m.file_path.as_str())
        .collect();
    assert_eq!(
        exp_paths,
        HashSet::from(["shared/a.py", "shared/b.py", "feat/c.py"])
    );

    let new_group = report
        .groups
        .items
        .iter()
        .find(|g| g.members.iter().any(|m| m.file_path == "feat/d1.py"))
        .expect("new group present");
    assert_eq!(new_group.delta, Some(CloneDeltaStatus::New));

    // 2) PreImageDelta baseline agrees with Full baseline.
    let pre_delta = CloneBaseline::PreImageDelta {
        replaced_post_paths: HashSet::from([
            "feat/c.py".to_string(),
            "feat/d1.py".to_string(),
            "feat/d2.py".to_string(),
        ]),
        pre_candidates: Vec::new(),
    };
    let report_delta = engine
        .clones_filtered(
            10_000,
            None,
            0,
            Some(&ClonesQueryFilter {
                paths: Vec::new(),
                languages: Vec::new(),
                diff: Some(diff.clone()),
                delta_only: true,
                baseline: Some(pre_delta),
            }),
        )
        .unwrap();
    assert_eq!(report_delta.groups.items.len(), 2);
    assert!(report_delta.groups.items.iter().all(|g| matches!(
        g.delta,
        Some(CloneDeltaStatus::New | CloneDeltaStatus::Expanded)
    )));
    let scope = report_delta.scope.expect("scope echoed");
    assert_eq!(scope.delta_only, Some(true));
    assert_eq!(scope.since.as_deref(), Some("base"));
    assert_eq!(scope.until.as_deref(), Some("head"));

    // 3) delta_only without diff is refused.
    let bad = engine.clones_filtered(
        10_000,
        None,
        0,
        Some(&ClonesQueryFilter {
            paths: Vec::new(),
            languages: Vec::new(),
            diff: None,
            delta_only: true,
            baseline: None,
        }),
    );
    assert!(bad.is_err());

    // 4) Unchanged group touched by a cosmetic edit is classified Unchanged and excluded by delta_only.
    let cosmetic_diff = DiffScope {
        since: "base".to_string(),
        until: "head".to_string(),
        changed_files: vec!["existing/x.py".to_string()],
    };
    let with_unchanged = engine
        .clones_filtered(
            10_000,
            None,
            0,
            Some(&ClonesQueryFilter {
                paths: Vec::new(),
                languages: Vec::new(),
                diff: Some(cosmetic_diff.clone()),
                delta_only: false,
                baseline: Some(CloneBaseline::Full(base_candidates.clone())),
            }),
        )
        .unwrap();
    assert_eq!(with_unchanged.groups.items.len(), 1);
    assert_eq!(
        with_unchanged.groups.items[0].delta,
        Some(CloneDeltaStatus::Unchanged)
    );

    let only_delta = engine
        .clones_filtered(
            10_000,
            None,
            0,
            Some(&ClonesQueryFilter {
                paths: Vec::new(),
                languages: Vec::new(),
                diff: Some(cosmetic_diff),
                delta_only: true,
                baseline: Some(CloneBaseline::Full(base_candidates)),
            }),
        )
        .unwrap();
    assert!(only_delta.groups.items.is_empty());
    assert_eq!(only_delta.groups.total, 0);
}
