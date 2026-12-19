//! Regression tests for scoping Go `*_test.go` interface implementers to the
//! caller's Go package directory while keeping all production implementers
//! eligible and preserving `DISPATCH_FANOUT_CAP` (16).

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolvedEdge, UnresolvedClass, UnresolvedReference};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

fn resolve(files: &[(&str, &str)]) -> (Vec<ResolvedEdge>, Vec<UnresolvedReference>) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    let module = devmap_extract::parse_go_mod("go.mod", GOMOD).expect("go.mod parses");
    resolver.index_go_modules(std::slice::from_ref(&module));
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    (result.edges, result.unresolved)
}

fn dispatch_targets(edges: &[ResolvedEdge], source_file: &str) -> Vec<String> {
    edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == source_file
                && matches!(e.resolution.as_deref(), Some(Resolution::Dispatch { .. }))
        })
        .map(|e| e.target_symbol.clone())
        .collect()
}

#[test]
fn cross_package_test_mocks_do_not_pollute_dispatch_or_trigger_fanout_cap() {
    let iface = r#"package llm

type Stream interface {
	Next() error
}
"#;
    let prod_a = r#"package anthropic

type AnthropicStream struct{}

func (s *AnthropicStream) Next() error { return nil }
"#;
    let prod_b = r#"package gemini

type GeminiStream struct{}

func (s *GeminiStream) Next() error { return nil }
"#;
    let same_pkg_mock = r#"package agent

type localMockStream struct{}

func (s *localMockStream) Next() error { return nil }
"#;
    let test_caller_a = r#"package agent

import "example.com/app/llm"

func TestAgent(s llm.Stream) {
	_ = s.Next()
}
"#;
    let prod_caller = r#"package runner

import "example.com/app/llm"

func Run(s llm.Stream) {
	_ = s.Next()
}
"#;
    let other_pkg_test_caller = r#"package other

import "example.com/app/llm"

type otherLocalMock struct{}

func (s *otherLocalMock) Next() error { return nil }

func TestOther(s llm.Stream) {
	_ = s.Next()
}
"#;

    let mut owned: Vec<(String, String)> = vec![
        ("llm/stream.go".to_string(), iface.to_string()),
        ("llm/anthropic/stream.go".to_string(), prod_a.to_string()),
        ("llm/gemini/stream.go".to_string(), prod_b.to_string()),
        ("agent/mock_test.go".to_string(), same_pkg_mock.to_string()),
        ("agent/agent_test.go".to_string(), test_caller_a.to_string()),
        ("runner/run.go".to_string(), prod_caller.to_string()),
        (
            "other/other_test.go".to_string(),
            other_pkg_test_caller.to_string(),
        ),
    ];

    // Add 18 cross-package *_test.go mocks (pushes total repo-wide candidates
    // over DISPATCH_FANOUT_CAP = 16 if not scoped to caller package).
    for i in 0..18 {
        owned.push((
            format!("pkg{i}/stub_test.go"),
            format!(
                "package pkg{i}\n\ntype stubStream{i} struct{{}}\n\nfunc (s *stubStream{i}) Next() error {{ return nil }}\n"
            ),
        ));
    }

    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let (edges, unresolved) = resolve(&refs);

    // Test caller in `agent/` must emit Dispatch edges to both production
    // implementers AND the same-package test mock, with zero cross-package mocks.
    let agent_targets = dispatch_targets(&edges, "agent/agent_test.go");
    assert!(
        agent_targets.contains(&"llm/anthropic/stream.go::AnthropicStream.Next".to_string()),
        "expected production implementer AnthropicStream.Next, got: {agent_targets:?}"
    );
    assert!(
        agent_targets.contains(&"llm/gemini/stream.go::GeminiStream.Next".to_string()),
        "expected production implementer GeminiStream.Next, got: {agent_targets:?}"
    );
    assert!(
        agent_targets.contains(&"agent/mock_test.go::localMockStream.Next".to_string()),
        "expected same-package test mock localMockStream.Next, got: {agent_targets:?}"
    );
    assert_eq!(
        agent_targets.len(),
        3,
        "cross-package *_test.go mocks must be excluded from agent/agent_test.go dispatch: {agent_targets:?}"
    );
    assert!(
        !unresolved.iter().any(|u| {
            u.source_file == "agent/agent_test.go"
                && u.callee_name == "Next"
                && u.class == UnresolvedClass::Unresolved
        }),
        "agent/agent_test.go must not hit DISPATCH_FANOUT_CAP"
    );

    // Production caller must see only the two production implementers.
    let prod_targets = dispatch_targets(&edges, "runner/run.go");
    assert_eq!(
        prod_targets.len(),
        2,
        "production caller must only dispatch to production implementers: {prod_targets:?}"
    );
    assert!(prod_targets.contains(&"llm/anthropic/stream.go::AnthropicStream.Next".to_string()));
    assert!(prod_targets.contains(&"llm/gemini/stream.go::GeminiStream.Next".to_string()));

    // Test caller in `other/` must see production implementers + `otherLocalMock`
    // (verifying implementer cache is scoped per caller test directory).
    let other_targets = dispatch_targets(&edges, "other/other_test.go");
    assert_eq!(
        other_targets.len(),
        3,
        "other/other_test.go must see only prod implementers + its own package mock: {other_targets:?}"
    );
    assert!(other_targets.contains(&"other/other_test.go::otherLocalMock.Next".to_string()));
    assert!(!other_targets.contains(&"agent/mock_test.go::localMockStream.Next".to_string()));
}

#[test]
fn production_implementers_above_fanout_cap_still_enforce_cap() {
    let iface = r#"package work

type Worker interface {
	Run()
}
"#;
    let caller = r#"package work

func Drive(w Worker) {
	w.Run()
}
"#;
    let mut owned: Vec<(String, String)> = vec![
        ("work/worker.go".to_string(), iface.to_string()),
        ("work/drive.go".to_string(), caller.to_string()),
    ];
    // 17 production implementers exceeds DISPATCH_FANOUT_CAP (16).
    for i in 0..17 {
        owned.push((
            format!("impl{i}/worker.go"),
            format!("package impl{i}\n\ntype Impl{i} struct{{}}\n\nfunc (w *Impl{i}) Run() {{}}\n"),
        ));
    }

    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let (edges, unresolved) = resolve(&refs);

    let targets = dispatch_targets(&edges, "work/drive.go");
    assert!(
        targets.is_empty(),
        "17 production implementers must still hit DISPATCH_FANOUT_CAP (16): {targets:?}"
    );
    assert!(
        unresolved.iter().any(|u| {
            u.source_file == "work/drive.go"
                && u.callee_name == "Run"
                && u.class == UnresolvedClass::Unresolved
                && matches!(*u.resolution, Resolution::Dispatch { ref candidates, .. } if candidates.len() == 17)
        }),
        "expected Unresolved Dispatch row recording all 17 production candidates"
    );
}
