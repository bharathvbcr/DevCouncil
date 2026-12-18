//! Skeleton query: empty vs not-in-index, missing signatures, truncation.

#![cfg(feature = "parse")]

use std::path::{Path, PathBuf};

use devmap_extract::extract_file;
use devmap_query::{SkeletonPresence, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-skel-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn store_of(root: &Path, files: &[(&str, &str)]) -> Store {
    let mut extractions = Vec::new();
    for (path, body) in files {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(root.join(parent)).unwrap();
            }
        }
        std::fs::write(root.join(path), body).unwrap();
        extractions.push(extract_file(path, body));
    }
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
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

#[test]
fn not_in_index_and_empty_are_different_envelopes() {
    let root = scratch("presence");
    let store = store_of(
        &root,
        &[
            ("has.py", "def a():\n    return 1\n"),
            ("empty.py", "# comment only\n"),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    let missing = engine.skeleton("nope.py", 2000).unwrap();
    assert_eq!(missing.presence, SkeletonPresence::NotInIndex);
    assert_eq!(missing.shown, 0);
    assert_eq!(missing.total, 0);
    assert!(!missing.truncated);

    let empty = engine.skeleton("empty.py", 2000).unwrap();
    assert_ne!(
        empty.presence,
        SkeletonPresence::NotInIndex,
        "an indexed comment-only file must not claim not_in_index: {empty:?}"
    );

    let has = engine.skeleton("has.py", 2000).unwrap();
    assert_eq!(has.presence, SkeletonPresence::Indexed);
    assert!(has.total >= 1);
    for item in &has.items {
        if item.signature.is_none() {
            assert_eq!(
                item.signature_note.as_deref(),
                Some("not extracted"),
                "missing signature must say so: {item:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tiny_budget_truncates_and_reports_shown_total() {
    let root = scratch("budget");
    let mut body = String::new();
    for i in 0..200 {
        body.push_str(&format!("def f{i}():\n    return {i}\n"));
    }
    let store = store_of(&root, &[("many.py", body.as_str())]);
    let report = StoreQueryEngine::new(&store)
        .skeleton("many.py", 80)
        .unwrap();
    assert_eq!(report.presence, SkeletonPresence::Indexed);
    assert!(report.truncated, "{report:?}");
    assert!(report.shown < report.total, "{report:?}");
    assert_eq!(report.items.len() as u32, report.shown);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn notebook_path_is_not_in_index_envelope() {
    let root = scratch("notebook");
    let store = store_of(&root, &[("a.py", "def a():\n    return 1\n")]);
    let report = StoreQueryEngine::new(&store)
        .skeleton("analysis.ipynb", 2000)
        .unwrap();
    assert_eq!(report.presence, SkeletonPresence::NotInIndex);
    assert_eq!(report.total, 0);
    assert!(!report.truncated);
    assert_eq!(report.walk_incomplete, None);
    let _ = std::fs::remove_dir_all(&root);
}

fn store_from_extractions(root: &Path, extractions: &[devmap_extract::model::Extraction]) -> Store {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = devmap_analyze::analyze(extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

#[test]
fn skeleton_walk_incomplete_reflects_parse_outcome_and_decl_gaps() {
    use devmap_extract::model::{ParseOutcome, TextRange};

    let root = scratch("walk-incomplete");

    // 1. Clean indexed file -> walk_incomplete is None (and omitted from JSON).
    let clean_indexed = extract_file("clean.rs", "pub fn ok() -> i32 { 1 }\n");
    assert_eq!(clean_indexed.parse_outcome, ParseOutcome::Clean);

    // 2. Clean empty file -> walk_incomplete is None.
    let mut clean_empty = extract_file("clean_empty.rs", "// just a comment\n");
    clean_empty.symbols.clear();
    assert_eq!(clean_empty.parse_outcome, ParseOutcome::Clean);

    // 3. Partial with named nonzero-width error region (Indexed).
    let mut partial_named_indexed = extract_file("partial_named.rs", "pub fn ok() {}\n");
    partial_named_indexed.parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![TextRange {
            start_byte: 15,
            end_byte: 30,
        }],
        nameless_ranges: Vec::new(),
    };

    // 4. Partial with named nonzero-width error region (Empty).
    let mut partial_named_empty = extract_file("partial_empty.rs", "// empty\n");
    partial_named_empty.symbols.clear();
    partial_named_empty.parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![TextRange {
            start_byte: 0,
            end_byte: 9,
        }],
        nameless_ranges: Vec::new(),
    };

    // 5. Partial with only nameless and zero-width error regions -> complete (None).
    let nameless_range = TextRange {
        start_byte: 10,
        end_byte: 12,
    };
    let zero_width_range = TextRange {
        start_byte: 14,
        end_byte: 14,
    };
    let mut partial_nameless_only = extract_file("partial_nameless.rs", "pub fn ok() {}\n");
    partial_nameless_only.parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![nameless_range.clone(), zero_width_range],
        nameless_ranges: vec![nameless_range],
    };

    // 6. Failed (Empty).
    let mut failed_empty = extract_file("failed.rs", "");
    failed_empty.symbols.clear();
    failed_empty.parse_outcome = ParseOutcome::Failed {
        reason: "syntax timeout".to_string(),
    };

    // 7. Fallback (Indexed).
    let mut fallback_indexed = extract_file("fallback.rs", "pub fn approx() {}\n");
    fallback_indexed.parse_outcome = ParseOutcome::Fallback {
        reason: "no grammar".to_string(),
    };

    // 8. Skipped (Empty).
    let mut skipped_empty = extract_file("skipped.rs", "");
    skipped_empty.symbols.clear();
    skipped_empty.parse_outcome = ParseOutcome::Skipped {
        reason: "minified bundle".to_string(),
    };

    // 9. Clean parse_outcome but non-empty decl_gaps (Indexed).
    let mut clean_with_gaps_indexed = extract_file("clean_gaps.rs", "pub fn ok() {}\n");
    clean_with_gaps_indexed.decl_gaps = vec![TextRange {
        start_byte: 0,
        end_byte: 10,
    }];

    // 10. Clean parse_outcome but non-empty decl_gaps (Empty).
    let mut clean_with_gaps_empty = extract_file("clean_gaps_empty.rs", "// empty\n");
    clean_with_gaps_empty.symbols.clear();
    clean_with_gaps_empty.decl_gaps = vec![
        TextRange {
            start_byte: 0,
            end_byte: 5,
        },
        TextRange {
            start_byte: 6,
            end_byte: 9,
        },
    ];

    // 11. Both Partial (named) and non-empty decl_gaps.
    let mut partial_and_gaps = extract_file("partial_and_gaps.rs", "pub fn ok() {}\n");
    partial_and_gaps.parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![TextRange {
            start_byte: 0,
            end_byte: 8,
        }],
        nameless_ranges: Vec::new(),
    };
    partial_and_gaps.decl_gaps = vec![TextRange {
        start_byte: 9,
        end_byte: 14,
    }];

    let store = store_from_extractions(
        &root,
        &[
            clean_indexed,
            clean_empty,
            partial_named_indexed,
            partial_named_empty,
            partial_nameless_only,
            failed_empty,
            fallback_indexed,
            skipped_empty,
            clean_with_gaps_indexed,
            clean_with_gaps_empty,
            partial_and_gaps,
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    // Clean indexed & clean empty omit walk_incomplete.
    let r_clean = engine.skeleton("clean.rs", 2000).unwrap();
    assert_eq!(r_clean.presence, SkeletonPresence::Indexed);
    assert_eq!(r_clean.walk_incomplete, None);
    let clean_json = serde_json::to_value(&r_clean).unwrap();
    assert!(
        clean_json.get("walk_incomplete").is_none(),
        "clean file must omit walk_incomplete from JSON: {clean_json}"
    );

    let r_clean_empty = engine.skeleton("clean_empty.rs", 2000).unwrap();
    assert_eq!(r_clean_empty.presence, SkeletonPresence::Empty);
    assert_eq!(r_clean_empty.walk_incomplete, None);

    // NotInIndex keeps walk_incomplete: None.
    let r_missing = engine.skeleton("absent.rs", 2000).unwrap();
    assert_eq!(r_missing.presence, SkeletonPresence::NotInIndex);
    assert_eq!(r_missing.walk_incomplete, None);

    // Unbuilt store keeps walk_incomplete: None.
    let empty_store = Store::open_in_memory().unwrap();
    let r_unbuilt = StoreQueryEngine::new(&empty_store)
        .skeleton("clean.rs", 2000)
        .unwrap();
    assert_eq!(r_unbuilt.presence, SkeletonPresence::NotInIndex);
    assert_eq!(r_unbuilt.walk_incomplete, None);

    // Partial with named error region sets walk_incomplete on both Indexed and Empty.
    let r_partial_idx = engine.skeleton("partial_named.rs", 2000).unwrap();
    assert_eq!(r_partial_idx.presence, SkeletonPresence::Indexed);
    let msg = r_partial_idx
        .walk_incomplete
        .as_deref()
        .expect("partial named indexed must set walk_incomplete");
    assert!(msg.contains("partial parse"), "got: {msg}");

    let r_partial_empty = engine.skeleton("partial_empty.rs", 2000).unwrap();
    assert_eq!(r_partial_empty.presence, SkeletonPresence::Empty);
    let msg = r_partial_empty
        .walk_incomplete
        .as_deref()
        .expect("partial named empty must set walk_incomplete");
    assert!(msg.contains("partial parse"), "got: {msg}");

    // Partial with only nameless/zero-width ranges stays complete.
    let r_nameless = engine.skeleton("partial_nameless.rs", 2000).unwrap();
    assert_eq!(r_nameless.presence, SkeletonPresence::Indexed);
    assert_eq!(
        r_nameless.walk_incomplete, None,
        "nameless/zero-width partial parse should not set walk_incomplete"
    );

    // Failed, Fallback, Skipped all set walk_incomplete.
    let r_failed = engine.skeleton("failed.rs", 2000).unwrap();
    assert_eq!(r_failed.presence, SkeletonPresence::Empty);
    let msg = r_failed
        .walk_incomplete
        .as_deref()
        .expect("failed must set walk_incomplete");
    assert!(
        msg.contains("parse failed") && msg.contains("syntax timeout"),
        "got: {msg}"
    );

    let r_fallback = engine.skeleton("fallback.rs", 2000).unwrap();
    assert_eq!(r_fallback.presence, SkeletonPresence::Indexed);
    let msg = r_fallback
        .walk_incomplete
        .as_deref()
        .expect("fallback must set walk_incomplete");
    assert!(
        msg.contains("fallback") && msg.contains("no grammar"),
        "got: {msg}"
    );

    let r_skipped = engine.skeleton("skipped.rs", 2000).unwrap();
    assert_eq!(r_skipped.presence, SkeletonPresence::Empty);
    let msg = r_skipped
        .walk_incomplete
        .as_deref()
        .expect("skipped must set walk_incomplete");
    assert!(
        msg.contains("skipped") && msg.contains("minified bundle"),
        "got: {msg}"
    );

    // Clean with decl_gaps sets walk_incomplete on both Indexed and Empty.
    let r_gaps_idx = engine.skeleton("clean_gaps.rs", 2000).unwrap();
    assert_eq!(r_gaps_idx.presence, SkeletonPresence::Indexed);
    let msg = r_gaps_idx
        .walk_incomplete
        .as_deref()
        .expect("clean indexed with decl_gaps must set walk_incomplete");
    assert!(msg.contains("declaration gap"), "got: {msg}");

    let r_gaps_empty = engine.skeleton("clean_gaps_empty.rs", 2000).unwrap();
    assert_eq!(r_gaps_empty.presence, SkeletonPresence::Empty);
    let msg = r_gaps_empty
        .walk_incomplete
        .as_deref()
        .expect("clean empty with decl_gaps must set walk_incomplete");
    assert!(msg.contains("2 declaration gap"), "got: {msg}");

    // Both Partial and decl_gaps combine both reasons.
    let r_both = engine.skeleton("partial_and_gaps.rs", 2000).unwrap();
    assert_eq!(r_both.presence, SkeletonPresence::Indexed);
    let msg = r_both
        .walk_incomplete
        .as_deref()
        .expect("partial + decl_gaps must set walk_incomplete");
    assert!(
        msg.contains("partial parse") && msg.contains("declaration gap"),
        "got: {msg}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
