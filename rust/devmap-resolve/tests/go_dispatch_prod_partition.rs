//! Production-first Go interface dispatch partitioning under `DISPATCH_FANOUT_CAP`.
//!
//! When a Go test calls an interface method whose total implementers (production
//! structs plus `*_test.go` mock stubs) exceed `DISPATCH_FANOUT_CAP` (16), the
//! resolver must still emit all production implementer dispatch edges (up to the
//! cap), fill remaining budget with test stubs, and record an explicit
//! unresolved ledger row for the omitted test-stub candidates. When production
//! implementers alone exceed the cap, zero dispatch edges are emitted.

use std::collections::HashSet;

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass, UnresolvedKind};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";
const CAP: usize = 16;

fn resolve(files: &[(String, String)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    let module = devmap_extract::parse_go_mod("go.mod", GOMOD).expect("go.mod parses");
    resolver.index_go_modules(std::slice::from_ref(&module));
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

#[test]
fn go_dispatch_emits_all_prod_edges_under_cap_when_test_stubs_overflow() {
    let mut files: Vec<(String, String)> = vec![
        (
            "llm/stream.go".to_string(),
            "package llm\n\ntype Stream interface {\n\tNext() error\n}\n".to_string(),
        ),
        (
            "llm/stream_test.go".to_string(),
            "package llm\n\nimport \"testing\"\n\nfunc TestStream(t *testing.T, s Stream) {\n\t_ = s.Next()\n}\n".to_string(),
        ),
    ];

    for i in 0..3 {
        files.push((
            format!("llm/prod{i}.go"),
            format!("package llm\n\ntype Prod{i} struct{{}}\n\nfunc (p *Prod{i}) Next() error {{ return nil }}\n"),
        ));
    }

    for i in 0..20 {
        files.push((
            format!("llm/mock{i:02}_test.go"),
            format!("package llm\n\ntype Mock{i:02} struct{{}}\n\nfunc (m *Mock{i:02}) Next() error {{ return nil }}\n"),
        ));
    }

    let result = resolve(&files);

    let call_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.source_file == "llm/stream_test.go" && e.edge_kind == EdgeKind::Calls)
        .collect();

    assert!(
        call_edges.iter().any(|e| {
            e.target_symbol == "llm/stream.go::Stream.Next"
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::ReceiverType { .. })
                )
        }),
        "direct interface ReceiverType edge must remain: {call_edges:?}"
    );

    let dispatch_edges: Vec<_> = call_edges
        .iter()
        .filter(|e| matches!(e.resolution.as_deref(), Some(Resolution::Dispatch { .. })))
        .collect();

    assert_eq!(
        dispatch_edges.len(),
        CAP,
        "must emit at most DISPATCH_FANOUT_CAP ({CAP}) dispatch edges (3 prod + 13 test stubs), got {}",
        dispatch_edges.len()
    );

    for i in 0..3 {
        let expected = format!("llm/prod{i}.go::Prod{i}.Next");
        assert!(
            dispatch_edges.iter().any(|e| e.target_symbol == expected),
            "production implementer `{expected}` must be emitted as a Dispatch edge: {dispatch_edges:?}"
        );
    }

    let emitted_test_targets: HashSet<(String, String)> = dispatch_edges
        .iter()
        .filter(|e| e.target_file.ends_with("_test.go"))
        .map(|e| (e.target_file.clone(), e.target_symbol.clone()))
        .collect();
    assert_eq!(
        emitted_test_targets.len(),
        CAP - 3,
        "remaining budget ({}) must be filled with test-stub dispatch edges",
        CAP - 3
    );

    let overflow_rows: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "llm/stream_test.go"
                && u.kind == UnresolvedKind::Call
                && u.callee_name == "Next"
        })
        .collect();
    assert_eq!(
        overflow_rows.len(),
        1,
        "overflowed test-stub candidates must record exactly one explicit ledger row: {overflow_rows:?}"
    );
    assert_eq!(overflow_rows[0].class, UnresolvedClass::Unresolved);

    match overflow_rows[0].resolution.as_ref() {
        Resolution::Dispatch {
            candidates,
            via_symbol,
            ..
        } => {
            assert_eq!(via_symbol, "llm/stream.go::Stream.Next");
            assert_eq!(
                candidates.len(),
                20 - (CAP - 3),
                "overflow ledger row must document the 7 omitted test-stub candidates, got: {candidates:?}"
            );
            assert!(
                candidates.iter().all(|(f, _)| f.ends_with("_test.go")),
                "overflow ledger row must only list omitted *_test.go candidates: {candidates:?}"
            );
            for (f, sym) in candidates.iter() {
                let qualified = format!("{f}::{sym}");
                assert!(
                    !emitted_test_targets.contains(&(f.clone(), qualified)),
                    "omitted candidate ({f}, {sym}) must not duplicate an emitted edge"
                );
            }
        }
        other => panic!("expected Resolution::Dispatch on overflow ledger row, got: {other:?}"),
    }
}

#[test]
fn go_dispatch_keeps_zero_edge_behavior_when_prod_alone_exceeds_cap() {
    let mut files: Vec<(String, String)> = vec![
        (
            "work/runner.go".to_string(),
            "package work\n\ntype Runner interface {\n\tRun()\n}\n".to_string(),
        ),
        (
            "work/runner_test.go".to_string(),
            "package work\n\nimport \"testing\"\n\nfunc TestRunner(t *testing.T, r Runner) {\n\tr.Run()\n}\n".to_string(),
        ),
    ];

    for i in 0..17 {
        files.push((
            format!("work/prod{i:02}.go"),
            format!(
                "package work\n\ntype Prod{i:02} struct{{}}\n\nfunc (p *Prod{i:02}) Run() {{}}\n"
            ),
        ));
    }
    for i in 0..2 {
        files.push((
            format!("work/mock{i}_test.go"),
            format!("package work\n\ntype Mock{i} struct{{}}\n\nfunc (m *Mock{i}) Run() {{}}\n"),
        ));
    }

    let result = resolve(&files);

    let dispatch_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == "work/runner_test.go"
                && e.edge_kind == EdgeKind::Calls
                && matches!(e.resolution.as_deref(), Some(Resolution::Dispatch { .. }))
        })
        .collect();
    assert!(
        dispatch_edges.is_empty(),
        "when production candidates alone exceed DISPATCH_FANOUT_CAP, zero Dispatch edges must be emitted: {dispatch_edges:?}"
    );

    let overflow_rows: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "work/runner_test.go"
                && u.kind == UnresolvedKind::Call
                && u.callee_name == "Run"
        })
        .collect();
    assert_eq!(overflow_rows.len(), 1);
    assert_eq!(overflow_rows[0].class, UnresolvedClass::Unresolved);
    assert!(
        matches!(
            overflow_rows[0].resolution.as_ref(),
            Resolution::Dispatch { candidates, .. } if candidates.len() == 19
        ),
        "expected full 19-candidate Dispatch ledger row, got: {:?}",
        overflow_rows[0].resolution
    );
}
