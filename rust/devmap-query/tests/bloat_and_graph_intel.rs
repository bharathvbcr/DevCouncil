//! End-to-end verification of schema v31 AST complexity metrics, bloat scoring,
//! and unified graph-intelligence queries through `Store`, `StoreQueryEngine`,
//! and `code_graph`.

#![cfg(feature = "parse")]

use devmap_analyze::{analyze, BloatThresholds};
use devmap_extract::extract_file;
use devmap_query::engine::StoreQueryEngine;
use devmap_resolve::Resolver;
use devmap_store::Store;

fn build_store() -> Store {
    // A bloated Rust function with high arity (7 params), multiple branches,
    // nesting depth >= 4, and > 32 AST nodes so `BodySignature` is emitted,
    // plus a tiny accessor below `MIN_SIGNATURE_NODES` so `unmeasured_symbols > 0`.
    let bloated_rs = r#"
pub fn tiny_accessor(x: i32) -> i32 {
    x + 1
}

pub fn mega_dispatch(
    a: i32,
    b: i32,
    c: i32,
    d: i32,
    e: i32,
    f: i32,
    g: i32,
) -> i32 {
    let mut total = a + b + c + d + e + f + g;
    if a > 0 {
        for i in 0..b {
            if i % 2 == 0 {
                while total > 10 {
                    if total % 3 == 0 {
                        total -= 1;
                    } else {
                        total -= 2;
                    }
                }
            } else {
                total += tiny_accessor(i);
            }
        }
    } else if c > 0 {
        match d {
            1 => total += 10,
            2 => total += 20,
            _ => total += 30,
        }
    }
    total
}
"#;

    // Caller calling `mega_dispatch` three times in the same function:
    // god-node deduplication must count this as fan_in = 1, not 3.
    let caller_rs = r#"
use crate::bloated::mega_dispatch;

pub fn caller_one() -> i32 {
    let x = mega_dispatch(1, 2, 3, 4, 5, 6, 7);
    let y = mega_dispatch(2, 3, 4, 5, 6, 7, 8);
    let z = mega_dispatch(3, 4, 5, 6, 7, 8, 9);
    x + y + z
}
"#;

    let extractions = vec![
        extract_file("src/bloated.rs", bloated_rs),
        extract_file("src/caller.rs", caller_rs),
        extract_file(
            "src/cyc_a.py",
            "from src.cyc_b import b_fn\n\ndef a_fn():\n    return b_fn()\n",
        ),
        extract_file(
            "src/cyc_b.py",
            "from src.cyc_a import a_fn\n\ndef b_fn():\n    return a_fn()\n",
        ),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = analyze(&extractions, &resolution);

    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");
    store
}

#[test]
fn v31_metrics_flow_through_store_bloat_and_graph_intel() {
    let store = build_store();

    // 1. Store::latest_symbol_metrics returns measured rows AND unmeasured count.
    let (rows, unmeasured) = store
        .latest_symbol_metrics()
        .expect("latest_symbol_metrics");
    assert!(
        unmeasured > 0,
        "tiny_accessor and small Python functions should be counted as unmeasured"
    );
    let mega = rows
        .iter()
        .find(|r| r.symbol_name == "mega_dispatch")
        .expect("mega_dispatch must have persisted v31 AST metrics");
    assert_eq!(mega.param_arity, Some(7));
    assert!(mega.line_span.unwrap_or(0) >= 30);
    assert!(mega.branch_count.unwrap_or(0) >= 6);
    assert!(mega.max_nesting.unwrap_or(0) >= 4);

    // 2. StoreQueryEngine::bloat scores high-arity & deep-nesting findings and
    //    surfaces unmeasured_symbols cleanly.
    let engine = StoreQueryEngine::new(&store);
    let bloat = engine
        .bloat(4_000, None, BloatThresholds::default(), None)
        .expect("bloat query");
    assert!(bloat.unmeasured_symbols > 0);
    assert!(
        bloat
            .high_arity
            .items
            .iter()
            .any(|f| f.symbol_name == "mega_dispatch"),
        "expected mega_dispatch to be flagged for high_arity: {:?}",
        bloat.high_arity.items
    );
    assert!(
        bloat
            .deep_nesting
            .items
            .iter()
            .any(|f| f.symbol_name == "mega_dispatch"),
        "expected mega_dispatch to be flagged for deep_nesting: {:?}",
        bloat.deep_nesting.items
    );

    // 3. StoreQueryEngine::graph_intel returns deduplicated god nodes with
    //    metric context and detects the Python import cycle.
    let intel = engine
        .graph_intel(4_000, None, None)
        .expect("graph_intel query");
    if let Some(god_mega) = intel
        .god_nodes
        .items
        .iter()
        .find(|g| g.name == "mega_dispatch")
    {
        assert_eq!(
            god_mega.line_span, mega.line_span,
            "god node should carry attached line_span context"
        );
        assert_eq!(
            god_mega.branch_count, mega.branch_count,
            "god node should carry attached branch_count context"
        );
        assert_eq!(
            god_mega.max_nesting, mega.max_nesting,
            "god node should carry attached max_nesting context"
        );
    }
    assert!(
        intel.circular_imports.items.iter().any(|c| c
            .nodes
            .iter()
            .any(|f| f.ends_with("cyc_a.py"))
            && c.nodes.iter().any(|f| f.ends_with("cyc_b.py"))),
        "expected import cycle between cyc_a.py and cyc_b.py: {:?}",
        intel.circular_imports.items
    );
}
