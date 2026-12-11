//! Deterministic regression test verifying that warm `ask`, `ask_evidence`,
//! and `search_semantic` queries on an unchanged generation execute zero
//! `extraction_json` docstring decodes and zero `SemanticIndex::build` calls,
//! and allocate dramatically less than cold queries.
//!
//! Modeled on `tests/query_work_is_bounded_by_the_answer.rs`: uses a
//! process-wide counting allocator, so this file owns its own test binary and
//! contains a single `#[test]`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use devmap_extract::model::{ParseOutcome, SymbolKind};
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_query::semantic::SemanticIndex;
use devmap_query::{StoreQueryEngine, SymbolScope, ASK_DEFAULT_MIN_CONFIDENCE};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations_during<T>(call: impl FnOnce() -> T) -> (usize, T) {
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    let answer = call();
    let after = ALLOCATIONS.load(Ordering::Relaxed);
    (after - before, answer)
}

fn build_corpus_store(files: usize, syms_per_file: usize) -> Store {
    let budget = Duration::from_secs(60);
    let mut extractions = Vec::with_capacity(files);
    for f in 0..files {
        let mut src = String::with_capacity(1024);
        src.push_str("import os\n\n");
        for s in 0..syms_per_file {
            let next_s = (s + 1) % syms_per_file;
            src.push_str(&format!(
                "def worker_{f:03}_{s:02}(req):\n    return worker_{f:03}_{next_s:02}(req)\n\n"
            ));
        }
        let path = format!("pkg_{:02}/mod_{:03}.py", f % 10, f);
        let mut ext = extract_treesitter_with_budget(&path, "python", &src, budget);
        assert!(matches!(ext.parse_outcome, ParseOutcome::Clean));
        for (i, sym) in ext.symbols.iter_mut().enumerate() {
            if sym.kind == SymbolKind::Function {
                sym.docstring = Some(format!(
                    "Dispatch pipeline task {f} step {i} with retry backoff and telemetry"
                ));
            }
        }
        extractions.push(ext);
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation");
    store
}

#[test]
fn warm_ask_ask_evidence_and_search_semantic_do_not_decode_or_rebuild_index() {
    let store = build_corpus_store(150, 10);
    let engine = StoreQueryEngine::new(&store);

    // 1. Cold `ask`: populates docstring cache + NameAndDocstring SemanticIndex.
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let (cold_ask_allocs, cold_ask) = allocations_during(|| {
        engine
            .ask(
                "dispatch pipeline retry backoff",
                2000,
                ASK_DEFAULT_MIN_CONFIDENCE,
            )
            .expect("cold ask")
    });
    assert!(!cold_ask.items.is_empty());
    assert_eq!(
        store.docstring_cache_loads() - loads_before,
        1,
        "cold ask should perform exactly 1 docstring load"
    );
    assert_eq!(
        SemanticIndex::build_count() - builds_before,
        1,
        "cold ask should perform exactly 1 SemanticIndex::build"
    );

    // 2. Warm `ask`: 0 docstring loads, 0 SemanticIndex::build calls, far fewer allocations.
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let (warm_ask_allocs, warm_ask) = allocations_during(|| {
        engine
            .ask(
                "dispatch pipeline telemetry",
                2000,
                ASK_DEFAULT_MIN_CONFIDENCE,
            )
            .expect("warm ask")
    });
    assert!(!warm_ask.items.is_empty());
    assert_eq!(
        store.docstring_cache_loads() - loads_before,
        0,
        "warm ask must not re-decode extraction_json"
    );
    assert_eq!(
        SemanticIndex::build_count() - builds_before,
        0,
        "warm ask must not rebuild SemanticIndex"
    );
    assert!(
        warm_ask_allocs * 4 < cold_ask_allocs,
        "warm ask allocated {warm_ask_allocs} vs cold {cold_ask_allocs} (expected >4x reduction)"
    );

    // 3. Warm `ask_evidence`: reuses the same cached NameAndDocstring index (0 loads, 0 builds).
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let pack = engine
        .ask_evidence("dispatch pipeline retry", 2000, ASK_DEFAULT_MIN_CONFIDENCE)
        .expect("warm ask_evidence");
    assert!(!pack.files.is_empty());
    assert_eq!(
        store.docstring_cache_loads() - loads_before,
        0,
        "warm ask_evidence must not re-decode extraction_json"
    );
    assert_eq!(
        SemanticIndex::build_count() - builds_before,
        0,
        "warm ask_evidence must reuse the cached NameAndDocstring SemanticIndex"
    );

    // 4. Cold `search_semantic`: builds NameOnly SemanticIndex once (0 docstring loads).
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let (cold_sem_allocs, cold_sem) = allocations_during(|| {
        engine
            .search_semantic("worker mod", 2000)
            .expect("cold search_semantic")
    });
    assert!(!cold_sem.items.is_empty());
    assert_eq!(store.docstring_cache_loads() - loads_before, 0);
    assert_eq!(SemanticIndex::build_count() - builds_before, 1);

    // 5. Warm `search_semantic`: 0 docstring loads, 0 SemanticIndex::build calls, far fewer allocs.
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let (warm_sem_allocs, warm_sem) = allocations_during(|| {
        engine
            .search_semantic("worker pkg", 2000)
            .expect("warm search_semantic")
    });
    assert!(!warm_sem.items.is_empty());
    assert_eq!(store.docstring_cache_loads() - loads_before, 0);
    assert_eq!(
        SemanticIndex::build_count() - builds_before,
        0,
        "warm search_semantic must not rebuild SemanticIndex"
    );
    assert!(
        warm_sem_allocs * 3 < cold_sem_allocs,
        "warm search_semantic allocated {warm_sem_allocs} vs cold {cold_sem_allocs} (expected >3x reduction)"
    );

    // 6. Scoped `ask_scoped` on warm store: reuses cached docstrings (0 loads),
    //    bypasses unscoped TF-IDF index cache (1 build over scoped subset).
    let scope = SymbolScope::new(&["pkg_00".to_string()], &[])
        .expect("scope")
        .expect("non-empty scope");
    let loads_before = store.docstring_cache_loads();
    let builds_before = SemanticIndex::build_count();
    let scoped_ask = engine
        .ask_scoped(
            "dispatch pipeline retry",
            2000,
            ASK_DEFAULT_MIN_CONFIDENCE,
            Some(&scope),
        )
        .expect("scoped ask");
    assert!(!scoped_ask.items.is_empty());
    assert_eq!(
        store.docstring_cache_loads() - loads_before,
        0,
        "scoped ask must reuse the cached generation docstring map"
    );
    assert_eq!(
        SemanticIndex::build_count() - builds_before,
        1,
        "scoped ask must bypass the unscoped SemanticIndex cache for exact scoped IDF"
    );
}
