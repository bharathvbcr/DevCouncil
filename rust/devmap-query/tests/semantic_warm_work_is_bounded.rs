//! Deterministic regression test modeled on `query_work_is_bounded_by_the_answer.rs`:
//!
//! 1. Verifies that cold and warm `ask` and `ask_evidence` NEVER decode `extraction_json`
//!    (proven by overwriting `file_payloads.extraction_json` with invalid bytes before querying).
//! 2. Verifies that warm `search_semantic`, `ask`, and `ask_evidence` do NOT allocate
//!    proportional to full-corpus tokenization / symbol loading on cache hit.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use devmap_extract::model::ParseOutcome;
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_query::StoreQueryEngine;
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

const FIXTURE_PARSE_BUDGET: Duration = Duration::from_secs(600);
const NUM_FILES: usize = 200;
const SYMS_PER_FILE: usize = 15; // 3,000 symbols total

fn build_fixture(db_path: &std::path::Path) {
    let mut extractions = Vec::with_capacity(NUM_FILES);
    for f in 0..NUM_FILES {
        let file_path = format!("pkg/mod_{f:04}.py");
        let mut src = String::new();
        for s in 0..SYMS_PER_FILE {
            src.push_str(&format!("def worker_{f:04}_{s:02}(x):\n"));
            if f == 0 && s == 0 {
                src.push_str(
                    "    \"\"\"Performs hypervisor quorum reconciliation for unique target.\"\"\"\n",
                );
            } else {
                src.push_str(&format!(
                    "    \"\"\"Standard background routine number {f} stage {s}.\"\"\"\n"
                ));
            }
            src.push_str("    return x\n\n");
        }
        let mut ext =
            extract_treesitter_with_budget(&file_path, "python", &src, FIXTURE_PARSE_BUDGET);
        assert!(matches!(ext.parse_outcome, ParseOutcome::Clean));
        for (s, sym) in ext.symbols.iter_mut().enumerate() {
            if sym.name == "worker_0000_00" {
                sym.docstring =
                    Some("Performs hypervisor quorum reconciliation for unique target.".into());
            } else {
                sym.docstring = Some(format!("Standard background routine number {f} stage {s}."));
            }
        }
        extractions.push(ext);
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open(db_path).expect("open store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation");
}

#[test]
fn warm_semantic_and_ask_do_not_decode_extractions_or_rebuild_corpus() {
    let dir = std::env::temp_dir().join(format!("devmap_warm_bounded_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("fixture.sqlite");
    build_fixture(&db_path);

    // Overwrite every `extraction_json` blob with corrupt bytes.
    // Any query that attempts to decompress or JSON-parse `extraction_json`
    // will immediately fail with a refusal.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        conn.execute("UPDATE file_payloads SET extraction_json = X'deadbeef'", [])
            .expect("corrupt extraction_json");
    }

    let store = Store::open_read_only(&db_path).expect("open read-only store");
    let engine = StoreQueryEngine::new(&store);

    let query = "hypervisor quorum reconciliation";

    // Cold ask + cold search_semantic populate the two cache slots without touching extraction_json.
    let (cold_ask_allocs, cold_ask) =
        allocations_during(|| engine.ask(query, 2000, 1.0).expect("cold ask succeeds"));
    assert_eq!(cold_ask.items.len(), 1);
    assert_eq!(cold_ask.items[0].symbol_name, "worker_0000_00");

    let (cold_sem_allocs, cold_sem) = allocations_during(|| {
        engine
            .search_semantic("worker 0000", 2000)
            .expect("cold search_semantic succeeds")
    });
    assert!(!cold_sem.items.is_empty());

    // Warm calls hit the per-generation cache and must do orders of magnitude less allocation
    // than cold full-corpus tokenization (3,000 symbols).
    let (warm_ask_allocs, warm_ask) =
        allocations_during(|| engine.ask(query, 2000, 1.0).expect("warm ask succeeds"));
    assert_eq!(
        serde_json::to_value(&warm_ask.items).unwrap(),
        serde_json::to_value(&cold_ask.items).unwrap()
    );

    let (warm_ev_allocs, warm_ev) = allocations_during(|| {
        engine
            .ask_evidence(query, 2000, 1.0)
            .expect("warm ask_evidence succeeds")
    });
    assert!(!warm_ev.files.is_empty());

    let (warm_sem_allocs, warm_sem) = allocations_during(|| {
        engine
            .search_semantic("worker 0000", 2000)
            .expect("warm search_semantic succeeds")
    });
    assert_eq!(
        serde_json::to_value(&warm_sem.items).unwrap(),
        serde_json::to_value(&cold_sem.items).unwrap()
    );

    // Order-of-magnitude bounds: warm allocations must be far below cold full-corpus
    // index builds (at least 10x lower than cold).
    assert!(
        warm_ask_allocs * 10 < cold_ask_allocs,
        "warm ask allocated {warm_ask_allocs} vs cold {cold_ask_allocs} — expected cache hit to avoid full-corpus work"
    );
    assert!(
        warm_ev_allocs * 10 < cold_ask_allocs,
        "warm ask_evidence allocated {warm_ev_allocs} vs cold ask {cold_ask_allocs} — expected cache hit to avoid full-corpus work"
    );
    assert!(
        warm_sem_allocs * 10 < cold_sem_allocs,
        "warm search_semantic allocated {warm_sem_allocs} vs cold {cold_sem_allocs} — expected cache hit to avoid full-corpus work"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
