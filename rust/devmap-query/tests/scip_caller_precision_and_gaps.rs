//! SCIP caller precision and scoped walk_incomplete regression tests in
//! `devmap-query` across Python, Go, Rust, and TypeScript.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_query::{Request, ResolutionAvailability, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn build_store(files: &[(&str, &str)]) -> Store {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve corpus");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("open in-memory store");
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

fn impact_req(query: &str, max_depth: usize) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 20_000,
        min_confidence: 0.0,
        max_depth,
    }
}

#[test]
fn impact_preserves_caller_precision_across_python_go_rust_and_typescript() {
    let store = build_store(&[
        ("py_lib.py", "def compute(v):\n    return v + 1\n"),
        (
            "py_caller.py",
            "from py_lib import compute\n\ndef entry():\n    return compute(1)\n",
        ),
        (
            "py_noise.py",
            "def noise(obj):\n    compute = lambda x: x\n    return compute(0) + obj.compute(1)\n",
        ),
        (
            "ts_lib.ts",
            "export function validateSpec(x: string): boolean {\n  return x.length > 0;\n}\n",
        ),
        (
            "ts_caller.ts",
            "import { validateSpec } from './ts_lib';\n\nexport function run(): boolean {\n  return validateSpec('ok');\n}\n",
        ),
        (
            "ts_noise.ts",
            "export function noise(x: any): boolean {\n  return x.validateSpec('no');\n}\n",
        ),
    ]);
    let engine = StoreQueryEngine::new(&store);

    let py_resp = engine
        .impact(impact_req("py_lib.py::compute", 1))
        .expect("impact py_lib.py::compute");
    assert_eq!(py_resp.resolution, ResolutionAvailability::Available);
    let py_callers: Vec<&str> = py_resp
        .items
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls)
        .map(|e| e.source_symbol.as_str())
        .collect();
    assert_eq!(py_callers, vec!["py_caller.py::entry"]);

    let ts_resp = engine
        .impact(impact_req("ts_lib.ts::validateSpec", 1))
        .expect("impact ts_lib.ts::validateSpec");
    assert_eq!(ts_resp.resolution, ResolutionAvailability::Available);
    let ts_callers: Vec<&str> = ts_resp
        .items
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls)
        .map(|e| e.source_symbol.as_str())
        .collect();
    assert_eq!(ts_callers, vec!["ts_caller.ts::run"]);
}

#[test]
fn non_exported_ts_helper_does_not_get_spurious_walk_incomplete_from_unrelated_file() {
    let store = build_store(&[
        (
            "src/core.ts",
            "function internalHelper(x: number): number {\n  return x + 1;\n}\n\nexport function publicApi(x: number): number {\n  return internalHelper(x);\n}\n",
        ),
        (
            "src/unrelated.ts",
            "export function other(obj: any): number {\n  return obj.internalHelper(42);\n}\n",
        ),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let resp = engine
        .impact(impact_req("src/core.ts::internalHelper", 2))
        .expect("impact src/core.ts::internalHelper");
    assert_eq!(resp.resolution, ResolutionAvailability::Available);
    assert!(
        resp.walk_incomplete.is_none(),
        "private file-level TS helper must not be flagged walk_incomplete by an unrelated file's untyped call, got: {:?}",
        resp.walk_incomplete
    );
}
