//! Regression tests for Python `Extraction::dynamic_dispatch` resolution
//! (`getattr(self, "_op_" + method)(p)` as in `Manvi/bench/mh/rpc.py:L1246`).

use devmap_extract::extract_file;
use devmap_extract::model::{Confidence, EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult, UnresolvedKind};
use devmap_resolve::Resolver;

fn resolve_files(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

#[test]
fn getattr_self_prefix_resolves_enclosing_class_methods_below_confident_tier() {
    let src = r#"
class RpcServer:
    def _op_ping(self, p):
        return "pong"

    def _op_status(self, p):
        return "ok"

    def helper(self):
        return None

    def dispatch(self, method, p):
        return getattr(self, "_op_" + method)(p)

class OtherServer:
    def _op_unrelated(self, p):
        return "nope"
"#;
    let result = resolve_files(&[("bench/mh/rpc.py", src)]);

    let dispatch_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "bench/mh/rpc.py"
                && edge.source_symbol.ends_with("RpcServer.dispatch")
                && edge.edge_kind == EdgeKind::Calls
                && edge
                    .resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::Dispatch)
        })
        .collect();

    let mut targets: Vec<&str> = dispatch_edges
        .iter()
        .map(|e| e.target_symbol.as_str())
        .collect();
    targets.sort();

    assert_eq!(
        targets,
        vec![
            "bench/mh/rpc.py::RpcServer._op_ping",
            "bench/mh/rpc.py::RpcServer._op_status",
        ],
        "expected getattr(self, \"_op_\" + method)(p) to resolve to RpcServer._op_* methods, got {dispatch_edges:?}"
    );
    for edge in &dispatch_edges {
        assert!(
            edge.confidence.to_millis() < Confidence::HIGH.to_millis(),
            "dynamic_dispatch edge confidence must stay below 0.90 (Confidence::HIGH), got {:?}",
            edge.confidence
        );
    }
}

#[test]
fn unbounded_getattr_abstains_with_explicit_unresolved_reason() {
    let src = r#"
def invoke(obj, name, arg):
    return getattr(obj, name)(arg)
"#;
    let result = resolve_files(&[("pkg/dyn.py", src)]);

    let dispatch_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "pkg/dyn.py"
                && edge
                    .resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::Dispatch)
        })
        .collect();
    assert!(
        dispatch_edges.is_empty(),
        "unbounded getattr(obj, name) must not emit dispatch edges, got {dispatch_edges:?}"
    );

    assert!(
        result.unresolved.iter().any(|u| {
            u.source_file == "pkg/dyn.py"
                && u.kind == UnresolvedKind::Call
                && matches!(
                    &*u.resolution,
                    Resolution::Unresolved { reason } if reason.contains("dynamic_dispatch")
                )
        }),
        "unbounded getattr(obj, name) must record an explicit dynamic_dispatch unresolved reason, got {:?}",
        result.unresolved
    );
}

#[test]
fn getattr_self_prefix_exceeding_fanout_cap_abstains() {
    let mut src = String::from("class BigRpc:\n");
    for i in 0..17 {
        src.push_str(&format!("    def _op_m{i}(self, p):\n        return {i}\n"));
    }
    src.push_str(
        "    def dispatch(self, method, p):\n        return getattr(self, \"_op_\" + method)(p)\n",
    );

    let result = resolve_files(&[("pkg/big_rpc.py", &src)]);

    let dispatch_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "pkg/big_rpc.py"
                && edge
                    .resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::Dispatch)
        })
        .collect();
    assert!(
        dispatch_edges.is_empty(),
        "fan-out exceeding cap must emit 0 dispatch edges, got {}",
        dispatch_edges.len()
    );

    assert!(
        result.unresolved.iter().any(|u| {
            u.source_file == "pkg/big_rpc.py"
                && u.kind == UnresolvedKind::Call
                && matches!(
                    &*u.resolution,
                    Resolution::Unresolved { reason } if reason.contains("dynamic_dispatch")
                )
        }),
        "capped dynamic_dispatch site must record an explicit unresolved reason, got {:?}",
        result.unresolved
    );
}
