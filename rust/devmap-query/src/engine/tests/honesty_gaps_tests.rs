use super::*;
use crate::honesty::{HonestyCategory, HonestyCaveat};
use devmap_analyze::{AnalysisStatus, AnalysisSummary};
use devmap_extract::model::{
    BodySignature, Confidence, EdgeKind, ExtractedSymbol, Extraction, ParseOutcome, Span,
    SymbolKind, SHINGLE_SKETCH_LEN,
};
use devmap_resolve::model::ResolvedEdge;
use devmap_resolve::Resolver;
use devmap_store::Store;

fn make_symbol(file: &str, name: &str, body_signature: Option<BodySignature>) -> ExtractedSymbol {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "qualified_name": format!("{file}::{name}"),
        "kind": SymbolKind::Function,
        "span": Span {
            start_byte: 0,
            end_byte: 40,
        },
        "is_exported": true,
        "body_signature": body_signature,
    }))
    .expect("valid ExtractedSymbol")
}

fn make_extraction(file_path: &str, language: &str, symbols: Vec<ExtractedSymbol>) -> Extraction {
    serde_json::from_value(serde_json::json!({
        "file_path": file_path,
        "language": language,
        "content_hash": 1u64,
        "engine": devmap_extract::model::ExtractionEngine::TreeSitter {
            grammar: language.to_string(),
            grammar_version: 1,
        },
        "parse_outcome": ParseOutcome::Clean,
        "symbols": symbols,
        "imports": [],
        "calls": [],
    }))
    .expect("valid Extraction")
}

fn make_edge(
    src_file: &str,
    dst_file: &str,
    src_sym: &str,
    dst_sym: &str,
    kind: EdgeKind,
) -> ResolvedEdge {
    serde_json::from_value(serde_json::json!({
        "source_file": src_file,
        "target_file": dst_file,
        "source_symbol": src_sym,
        "target_symbol": dst_sym,
        "edge_kind": kind,
        "confidence": Confidence::DETERMINISTIC,
        "resolution": null,
    }))
    .expect("valid ResolvedEdge")
}

#[test]
fn affected_and_blast_disclose_call_blind_vb_target_instead_of_empty_available() {
    let store = Store::open_in_memory().unwrap();
    let vb_sym = make_symbol("billing.vb", "CalculateTotal", None);
    let vb_ext = make_extraction("billing.vb", "vb", vec![vb_sym]);
    let mut resolution = Resolver::new().resolve_all(&[]).unwrap();
    resolution.edges.push(make_edge(
        "billing.vb",
        "billing.vb",
        "billing.vb",
        "billing.vb::CalculateTotal",
        EdgeKind::Contains,
    ));
    let analysis = AnalysisSummary {
        total_files: 1,
        total_symbols: 1,
        total_edges: 1,
        status: AnalysisStatus::Ok,
        ..Default::default()
    };
    store
        .save_generation(&[vb_ext], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // 1. Matched symbol target in a call-blind language (has Contains edge, 0 callers).
    let affected = engine
        .affected_tests(&["billing.vb::CalculateTotal".to_string()], 2000, 0.0, 3)
        .unwrap();
    match &affected.tests.resolution {
        ResolutionAvailability::Unavailable { reason } => {
            assert!(
                reason.contains("no call extractor") && reason.contains("vb"),
                "expected call-blind disclosure in affected.tests.resolution, got: {reason}"
            );
        }
        other => panic!("expected Unavailable for call-blind affected target, got: {other:?}"),
    }
    assert!(
        affected
            .tests
            .honesty
            .caveats
            .iter()
            .any(|c| matches!(c, HonestyCaveat::CallBlind { .. })),
        "expected CallBlind caveat in affected.tests.honesty: {:?}",
        affected.tests.honesty
    );
    assert!(
        affected
            .tests
            .walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("no call extractor")),
        "expected call-blind walk_incomplete in affected.tests: {:?}",
        affected.tests.walk_incomplete
    );

    let blast = engine
        .impact_layered_many(&["billing.vb::CalculateTotal".to_string()], 2000, 0.0, 3)
        .unwrap();
    match &blast.blast_radius.layers.resolution {
        ResolutionAvailability::Unavailable { reason } => {
            assert!(
                reason.contains("no call extractor") && reason.contains("vb"),
                "expected call-blind disclosure in blast.layers.resolution, got: {reason}"
            );
        }
        other => panic!("expected Unavailable for call-blind blast target, got: {other:?}"),
    }
    assert!(
        blast
            .blast_radius
            .layers
            .honesty
            .caveats
            .iter()
            .any(|c| matches!(c, HonestyCaveat::CallBlind { .. })),
        "expected CallBlind caveat in blast.layers.honesty: {:?}",
        blast.blast_radius.layers.honesty
    );

    // 2. Unmatched file target in a call-blind language (no inbound edges at all).
    let file_blast = engine
        .impact_layered_many(&["billing.vb".to_string()], 2000, 0.0, 3)
        .unwrap();
    match &file_blast.blast_radius.layers.resolution {
        ResolutionAvailability::Unavailable { reason } => {
            assert!(
                reason.contains("no call extractor") && reason.contains("vb"),
                "expected call-blind disclosure instead of generic unmatched reason, got: {reason}"
            );
            assert_ne!(reason, NO_TARGET_MATCHED_REASON);
        }
        other => panic!("expected Unavailable for call-blind file target, got: {other:?}"),
    }
    assert!(
        file_blast
            .blast_radius
            .layers
            .honesty
            .caveats
            .iter()
            .any(|c| matches!(c, HonestyCaveat::CallBlind { .. })),
        "expected CallBlind caveat on file target: {:?}",
        file_blast.blast_radius.layers.honesty
    );
}

#[test]
fn clones_populates_walk_incomplete_and_honesty_when_corpus_is_partial() {
    let store = Store::open_in_memory().unwrap();
    let ext = make_extraction(
        "src/lib.rs",
        "rust",
        vec![make_symbol(
            "src/lib.rs",
            "alpha",
            Some(BodySignature {
                exact: 0x1111,
                structural: 0x1111,
                nodes: 20,
                sketch: None,
            }),
        )],
    );
    let resolution = Resolver::new().resolve_all(&[]).unwrap();
    let analysis = AnalysisSummary {
        total_files: 1,
        total_symbols: 1,
        total_edges: 0,
        status: AnalysisStatus::Partial {
            reason: "2 file(s) recovered by pattern".to_string(),
        },
        ..Default::default()
    };
    store
        .save_generation(&[ext], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let report = engine.clones(2000, None, 0, None).unwrap();
    assert!(
        report
            .groups
            .walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("recovered by pattern")),
        "expected partial corpus walk_incomplete on clones: {:?}",
        report.groups.walk_incomplete
    );
    assert!(
        !report.groups.honesty.is_empty(),
        "expected structured honesty caveats on clones for partial corpus"
    );
}

#[test]
fn clones_populates_walk_incomplete_and_honesty_when_lsh_buckets_skipped() {
    let store = Store::open_in_memory().unwrap();
    // 260 distinct functions sharing an identical MinHash shingle sketch
    // exceed `MAX_LSH_BUCKET` (256), triggering `lsh_incomplete = true`.
    let shared_sketch = [42u32; SHINGLE_SKETCH_LEN];
    let symbols: Vec<ExtractedSymbol> = (0..260)
        .map(|i| {
            make_symbol(
                "src/many.rs",
                &format!("fn_{i}"),
                Some(BodySignature {
                    exact: 1000 + i as u64,
                    structural: 2000 + i as u64,
                    nodes: 25,
                    sketch: Some(shared_sketch),
                }),
            )
        })
        .collect();
    let ext = make_extraction("src/many.rs", "rust", symbols);
    let resolution = Resolver::new().resolve_all(&[]).unwrap();
    let analysis = AnalysisSummary {
        total_files: 1,
        total_symbols: 260,
        total_edges: 0,
        status: AnalysisStatus::Ok,
        ..Default::default()
    };
    store
        .save_generation(&[ext], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let report = engine.clones(2000, None, 0, None).unwrap();
    assert!(report.lsh_incomplete, "expected lsh_incomplete=true");
    assert!(report.lsh_buckets_skipped > 0);
    assert!(
        report
            .groups
            .walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("LSH near-clone scan skipped")),
        "expected LSH skip notice in groups.walk_incomplete: {:?}",
        report.groups.walk_incomplete
    );
    assert!(
        report.groups.honesty.caveats.iter().any(|c| matches!(
            c,
            HonestyCaveat::CoverageGap {
                category: HonestyCategory::CoverageGap,
                count: Some(n),
                ..
            } if *n == report.lsh_buckets_skipped
        )),
        "expected CoverageGap caveat with lsh_buckets_skipped count: {:?}",
        report.groups.honesty
    );
}

#[test]
fn trace_between_populates_structured_honesty_on_exhausted_search() {
    let store = Store::open_in_memory().unwrap();
    let syms = vec![
        make_symbol("src/chain.rs", "a", None),
        make_symbol("src/chain.rs", "b", None),
        make_symbol("src/chain.rs", "c", None),
        make_symbol("src/chain.rs", "d", None),
    ];
    let ext = make_extraction("src/chain.rs", "rust", syms);
    let mut resolution = Resolver::new().resolve_all(&[]).unwrap();
    resolution.edges.push(make_edge(
        "src/chain.rs",
        "src/chain.rs",
        "src/chain.rs::a",
        "src/chain.rs::b",
        EdgeKind::Calls,
    ));
    resolution.edges.push(make_edge(
        "src/chain.rs",
        "src/chain.rs",
        "src/chain.rs::b",
        "src/chain.rs::c",
        EdgeKind::Calls,
    ));
    resolution.edges.push(make_edge(
        "src/chain.rs",
        "src/chain.rs",
        "src/chain.rs::c",
        "src/chain.rs::d",
        EdgeKind::Calls,
    ));
    let analysis = AnalysisSummary {
        total_files: 1,
        total_symbols: 4,
        total_edges: 3,
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        ..Default::default()
    };
    store
        .save_generation(&[ext], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let resp = engine
        .trace_between(Request {
            query: ("src/chain.rs::a".to_string(), "src/chain.rs::d".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .unwrap();
    assert!(
        matches!(resp.resolution, ResolutionAvailability::Unavailable { .. }),
        "expected Unavailable when depth limit exhausts trace_between: {:?}",
        resp.resolution
    );
    assert!(
        resp.honesty
            .caveats
            .iter()
            .any(|c| matches!(c, HonestyCaveat::DepthStop { depth: 1, .. })),
        "expected structured DepthStop caveat on exhausted trace_between: {:?}",
        resp.honesty
    );
    assert!(
        resp.walk_incomplete.is_some(),
        "expected walk_incomplete populated on exhausted trace_between"
    );
}
