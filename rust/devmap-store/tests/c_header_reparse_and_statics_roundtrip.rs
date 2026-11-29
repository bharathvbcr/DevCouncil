#![cfg(feature = "parse")]
//! Store -> lookup round-trip tests for v103 C/C++ extraction features:
//! - `.h` headers conditionally re-parsed as `cpp` stamp and look up under one
//!   language key (`"c"`) so incremental builds get a real cache hit with zero
//!   re-parses and `latest_generation_extraction_is_current()` stays `true`.
//! - `Extraction::tu_private_statics` survives `for_durable_store()`, zstd
//!   persistence in `file_payloads`, and cache lookup intact.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::cache::{grammar_version_for, CacheKey};
use devmap_extract::model::{Extraction, ExtractionEngine, ParseOutcome};
use devmap_extract::treesitter::{reset_file_parse_count, take_file_parse_count};
use devmap_extract::{detect_language, extract_file};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v103-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn persist_generation(store: &Store, extractions: &[Extraction]) {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation_with_opts(
            extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
}

#[test]
fn reparsed_cpp_header_round_trips_through_store_as_a_cache_hit() {
    let dir = tmp_dir("cpp-header-cache");
    let store = Store::open(&dir.join("devmap.sqlite")).unwrap();

    let path = "include/event.h";
    let src = r#"
#pragma once
namespace mlx::core {
using EventId = unsigned long long;
class Event {
 public:
  void wait();
  bool valid() const { return event_ != nullptr; }
 private:
  void* event_ = nullptr;
};
}
"#;

    let ext = extract_file(path, src);
    assert_eq!(ext.language, "c", "container/cache language stays `c`");
    assert_eq!(
        ext.code_language(),
        "cpp",
        "effective code language is `cpp`"
    );
    assert!(
        matches!(ext.engine, ExtractionEngine::TreeSitter { ref grammar, .. } if grammar == "cpp"),
        "engine records `cpp` grammar: {:?}",
        ext.engine
    );
    assert!(
        matches!(ext.parse_outcome, ParseOutcome::Clean),
        "re-parsed C++ header should be Clean: {:?}",
        ext.parse_outcome
    );
    assert!(
        grammar_version_for("c").contains("tree-sitter-cpp"),
        "grammar_version_for(\"c\") must include tree-sitter-cpp: {}",
        grammar_version_for("c")
    );

    persist_generation(&store, std::slice::from_ref(&ext));
    let _ = store.prune_extraction_cache().unwrap();
    assert!(
        store.latest_generation_extraction_is_current().unwrap(),
        "stored .h payload must be recognised as current by generation freshness"
    );

    // Direct CacheKey lookup using detect_language(path) must hit `file_payloads`.
    let detected = detect_language(Path::new(path));
    assert_eq!(detected, "c");
    let key = CacheKey::for_source(detected, src);
    let cached = store
        .try_get_cached_extraction(&key)
        .unwrap()
        .expect("re-parsed .h header must hit the store cache under detect_language(path)");
    assert_eq!(cached.file_path, path);
    assert_eq!(cached.language, "c");
    assert_eq!(cached.code_language(), "cpp");
    assert!(
        cached
            .symbols
            .iter()
            .any(|s| s.qualified_name == "include/event.h::mlx.core.Event"),
        "cached symbols must retain re-parsed C++ class: {:?}",
        cached
            .symbols
            .iter()
            .map(|s| &s.qualified_name)
            .collect::<Vec<_>>()
    );
    assert!(
        cached
            .symbols
            .iter()
            .any(|s| s.qualified_name == "include/event.h::mlx.core.EventId"),
        "cached symbols must retain C++ using alias"
    );

    // Cached tree extraction pass must perform 0 tree-sitter parses for the
    // unchanged .h file written on disk.
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("include")).unwrap();
    fs::write(repo.join(path), src).unwrap();
    reset_file_parse_count();
    let reloaded = devmap_store::extract_tree_cached(&store, &repo).unwrap();
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].code_language(), "cpp");
    assert_eq!(
        take_file_parse_count(),
        0,
        "unchanged re-parsed .h header must not re-parse on cache hit"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tu_private_statics_survive_store_and_cache_round_trip() {
    let dir = tmp_dir("tu-private-statics");
    let store = Store::open(&dir.join("devmap.sqlite")).unwrap();

    let hdr_path = "include/hdr.h";
    let hdr_src = "static inline int hdr_helper(void) { return 2; }\n";
    let c_path = "src/lib.c";
    let c_src = "\
static int file_private(void) { return 1; }\n\
int public_api(void) { return file_private() + hdr_helper(); }\n";
    let cpp_path = "src/widget.cpp";
    let cpp_src = "\
struct Widget { static int class_static() { return 3; } };\n\
static int cpp_tu_private() { return 4; }\n";

    let extractions = vec![
        extract_file(hdr_path, hdr_src),
        extract_file(c_path, c_src),
        extract_file(cpp_path, cpp_src),
    ];
    persist_generation(&store, &extractions);
    let _ = store.prune_extraction_cache().unwrap();

    let reloaded = store.latest_extractions().unwrap();
    let by_path = |p: &str| {
        reloaded
            .iter()
            .find(|e| e.file_path == p)
            .expect("persisted extraction")
    };
    assert!(
        by_path(hdr_path).tu_private_statics.is_empty(),
        "header static inline must NOT be marked TU-private: {:?}",
        by_path(hdr_path).tu_private_statics
    );
    assert_eq!(
        by_path(c_path).tu_private_statics,
        vec!["src/lib.c::file_private".to_string()],
    );
    assert_eq!(
        by_path(cpp_path).tu_private_statics,
        vec!["src/widget.cpp::cpp_tu_private".to_string()],
    );

    // Also verify cache fallback preserves `tu_private_statics`.
    let key = CacheKey::for_source(detect_language(Path::new(c_path)), c_src);
    let cached = store.try_get_cached_extraction(&key).unwrap().unwrap();
    assert_eq!(
        cached.tu_private_statics,
        vec!["src/lib.c::file_private".to_string()]
    );

    let _ = fs::remove_dir_all(&dir);
}
