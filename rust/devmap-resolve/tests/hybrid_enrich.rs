use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use devmap_extract::extract_file;
use devmap_resolve::lsp::{
    enrich_with_language_servers_configured, fallback_servers_for, LspDidNotRun,
    LspEnrichmentConfig, HYBRID_LSP_SERVERS,
};
use devmap_resolve::model::{Resolution, ResolutionKind, UnresolvedClass};
use devmap_resolve::scip::{
    decode_scip_bytes, enrich_with_scip_indexes, parse_env_flag, scip_edge_details,
    site_is_scip_eligible, ScipDidNotRun, ScipEnrichmentConfig,
};
use devmap_resolve::Resolver;

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn encode_len_field(field_num: u32, payload: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field_num as u64) << 3) | 2, out);
    encode_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

fn encode_varint_field(field_num: u32, value: u64, out: &mut Vec<u8>) {
    encode_varint((field_num as u64) << 3, out);
    encode_varint(value, out);
}

fn encode_occurrence(range: &[i32], symbol: &str, roles: u64) -> Vec<u8> {
    let mut packed = Vec::new();
    for &r in range {
        encode_varint(r as u32 as u64, &mut packed);
    }
    let mut buf = Vec::new();
    encode_len_field(1, &packed, &mut buf);
    encode_len_field(2, symbol.as_bytes(), &mut buf);
    if roles != 0 {
        encode_varint_field(3, roles, &mut buf);
    }
    buf
}

fn encode_scip_index(
    tool_name: &str,
    tool_version: &str,
    docs: &[(&str, &str, Vec<Vec<u8>>)],
) -> Vec<u8> {
    let mut tool_info = Vec::new();
    encode_len_field(1, tool_name.as_bytes(), &mut tool_info);
    encode_len_field(2, tool_version.as_bytes(), &mut tool_info);

    let mut metadata = Vec::new();
    encode_len_field(2, &tool_info, &mut metadata);

    let mut index = Vec::new();
    encode_len_field(1, &metadata, &mut index);
    for (rel_path, lang, occs) in docs {
        let mut doc = Vec::new();
        encode_len_field(1, rel_path.as_bytes(), &mut doc);
        for occ in occs {
            encode_len_field(2, occ, &mut doc);
        }
        encode_len_field(4, lang.as_bytes(), &mut doc);
        encode_len_field(2, &doc, &mut index);
    }
    index
}

#[test]
fn env_flag_is_strictly_default_off() {
    assert!(!parse_env_flag(None));
    assert!(!parse_env_flag(Some("")));
    assert!(!parse_env_flag(Some("0")));
    assert!(!parse_env_flag(Some("false")));
    assert!(!parse_env_flag(Some("off")));
    assert!(parse_env_flag(Some("1")));
    assert!(parse_env_flag(Some("true")));
    assert!(parse_env_flag(Some("YES")));
    assert!(parse_env_flag(Some("on")));
}

#[test]
fn scip_enrichment_resolves_uninferred_receiver_and_preserves_syntax_edges() {
    let defs_src = "export class Greeter {\n  greet(): string {\n    return 'hi';\n  }\n}\n\nexport function helper(): string {\n  return 'ok';\n}\n";
    let caller_src = "import { helper } from './defs';\n\nexport function run(obj: any): string {\n  helper();\n  return obj.greet();\n}\n";

    let extractions = vec![
        extract_file("defs.ts", defs_src),
        extract_file("caller.ts", caller_src),
    ];
    let mut sources = BTreeMap::new();
    sources.insert("defs.ts".to_string(), defs_src.to_string());
    sources.insert("caller.ts".to_string(), caller_src.to_string());

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).expect("resolve");

    let syntax_edges_before = resolution.edges.clone();
    assert!(
        syntax_edges_before
            .iter()
            .any(|e| e.target_symbol.ends_with("helper")),
        "deterministic syntax edge for helper() must exist before SCIP enrichment"
    );
    assert!(
        resolution.unresolved.iter().any(|u| {
            u.callee_name == "greet" && matches!(u.class, UnresolvedClass::UninferredReceiver)
        }),
        "obj.greet() must be recorded as uninferred_receiver before SCIP enrichment"
    );

    // Build a real binary SCIP protobuf index for defs.ts + caller.ts:
    // defs.ts line 1 col 2: `greet` (Definition = 0x1)
    // caller.ts line 4 col 13: `greet` (Reference = 0x0)
    let sym = "scip-typescript npm demo 0.1 `defs.ts`/Greeter#greet().";
    let scip_bytes = encode_scip_index(
        "scip-typescript",
        "0.3.20",
        &[
            (
                "defs.ts",
                "typescript",
                vec![encode_occurrence(&[1, 2, 7], sym, 0x1)],
            ),
            (
                "caller.ts",
                "typescript",
                vec![encode_occurrence(&[4, 13, 18], sym, 0x0)],
            ),
        ],
    );
    let decoded = decode_scip_bytes(&scip_bytes).expect("binary SCIP protobuf decodes");
    assert_eq!(decoded.metadata.tool_info.name, "scip-typescript");
    assert_eq!(decoded.documents.len(), 2);

    let temp_dir = std::env::temp_dir().join(format!("devmap-scip-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&temp_dir);
    let scip_path = temp_dir.join("index.scip");
    std::fs::write(&scip_path, &scip_bytes).expect("write scip index");

    let report = enrich_with_scip_indexes(
        &extractions,
        &sources,
        &mut resolution,
        &ScipEnrichmentConfig {
            index_paths: vec![scip_path.clone()],
            ..ScipEnrichmentConfig::default()
        },
    );
    let _ = std::fs::remove_dir_all(&temp_dir);

    assert_eq!(report.sites_resolved, 1);
    assert_eq!(report.edges_added, 1);
    assert_eq!(report.indexes.len(), 1);
    assert!(report.indexes[0].ran);

    // Every original syntax edge is preserved identically.
    let edge_tuples = |edges: &[devmap_resolve::ResolvedEdge]| {
        edges
            .iter()
            .map(|e| {
                (
                    e.source_file.clone(),
                    e.target_file.clone(),
                    e.source_symbol.clone(),
                    e.target_symbol.clone(),
                    e.resolution.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        edge_tuples(&resolution.edges[..syntax_edges_before.len()]),
        edge_tuples(&syntax_edges_before),
        "SCIP enrichment must never modify deterministic syntax edges"
    );

    // The newly added edge carries explicit Resolution::Scip provenance and details.
    let scip_edge = resolution
        .edges
        .iter()
        .find(|e| {
            e.edge_kind == devmap_extract::model::EdgeKind::Calls
                && e.target_symbol.contains("greet")
        })
        .expect("SCIP edge for greet must be added");
    assert_eq!(scip_edge.source_file, "caller.ts");
    assert_eq!(scip_edge.target_file, "defs.ts");
    assert_eq!(
        scip_edge.details.as_deref(),
        Some(scip_edge_details("scip-typescript", "0.3.20").as_str())
    );
    assert!(matches!(
        scip_edge.resolution.as_deref(),
        Some(Resolution::Scip {
            ref indexer,
            ref indexer_version,
            ..
        }) if indexer == "scip-typescript" && indexer_version == "0.3.20"
    ));
    assert_eq!(
        scip_edge.evidence.expect("scip edge evidence").kind,
        ResolutionKind::LanguageServer
    );
    assert!(
        !resolution
            .unresolved
            .iter()
            .any(|u| u.callee_name == "greet"),
        "resolved site must be removed from unresolved ledger"
    );
}

#[test]
fn scip_enrichment_handles_missing_and_corrupt_indexes_without_fallback() {
    let defs_src = "export class Service {\n  mystery(): number { return 1; }\n}\n";
    let caller_src = "export function run(obj: any) { return obj.mystery(); }\n";
    let extractions = vec![
        extract_file("defs.ts", defs_src),
        extract_file("caller.ts", caller_src),
    ];
    let mut sources = BTreeMap::new();
    sources.insert("defs.ts".to_string(), defs_src.to_string());
    sources.insert("caller.ts".to_string(), caller_src.to_string());

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).expect("resolve");
    let unresolved_before = resolution.unresolved.len();
    let edges_before = resolution.edges.len();

    let temp_dir = std::env::temp_dir().join(format!("devmap-scip-err-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&temp_dir);
    let corrupt_path = temp_dir.join("corrupt.scip");
    std::fs::write(&corrupt_path, b"{not valid json").expect("write corrupt scip");
    let missing_path = temp_dir.join("does-not-exist.scip");

    let report = enrich_with_scip_indexes(
        &extractions,
        &sources,
        &mut resolution,
        &ScipEnrichmentConfig {
            index_paths: vec![missing_path, corrupt_path],
            ..ScipEnrichmentConfig::default()
        },
    );
    let _ = std::fs::remove_dir_all(&temp_dir);

    assert_eq!(report.edges_added, 0);
    assert_eq!(report.sites_resolved, 0);
    assert_eq!(resolution.edges.len(), edges_before);
    assert_eq!(resolution.unresolved.len(), unresolved_before);
    assert_eq!(report.indexes.len(), 2);
    assert_eq!(
        report.indexes[0].did_not_run,
        Some(ScipDidNotRun::MissingIndex)
    );
    assert!(matches!(
        report.indexes[1].did_not_run,
        Some(ScipDidNotRun::DecodeFailed(_))
    ));
}

#[test]
fn a_length_beyond_the_index_is_an_error_not_a_panic() {
    for len in [3, u64::from(u32::MAX), u64::MAX] {
        let mut raw = Vec::new();
        encode_varint((2 << 3) | 2, &mut raw);
        encode_varint(len, &mut raw);
        raw.extend_from_slice(b"ab");
        let err = decode_scip_bytes(&raw).expect_err("a corrupt length");
        assert!(err.contains("truncated"), "{len}: {err}");
    }
}

#[test]
fn sites_a_spent_budget_left_unread_are_reported() {
    let source = "export function run(obj: any) { return obj.mystery(); }\n";
    // A declaration of the name elsewhere makes the site one an index could answer.
    let defs = "export class Service {\n  mystery(): number { return 1; }\n}\n";
    let extractions = vec![
        extract_file("defs.ts", defs),
        extract_file("caller.ts", source),
    ];
    let sources = BTreeMap::from([
        ("defs.ts".to_string(), defs.to_string()),
        ("caller.ts".to_string(), source.to_string()),
    ]);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).expect("resolve");

    let report = enrich_with_scip_indexes(
        &extractions,
        &sources,
        &mut resolution,
        &ScipEnrichmentConfig {
            index_paths: vec![std::path::PathBuf::from("index.scip")],
            pass_budget: Duration::ZERO,
            ..ScipEnrichmentConfig::default()
        },
    );
    assert!(report.eligible_sites > 0, "{report:?}");
    assert_eq!(report.sites_not_examined, report.eligible_sites);
    assert_eq!(report.indexes[0].did_not_run, Some(ScipDidNotRun::TimedOut));
}

#[test]
fn scip_eligibility_restricts_to_uninferred_receiver_and_unresolved_member() {
    let defs_src = "export class Target {\n  dynCall(): void {}\n}\n";
    let src = "export function run(obj: any) {\n  obj.dynCall();\n  unknownBareCall();\n}\n";
    let extractions = vec![extract_file("defs.ts", defs_src), extract_file("a.ts", src)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");

    let dyn_site = resolution
        .unresolved
        .iter()
        .find(|u| u.callee_name == "dynCall")
        .expect("dynCall unresolved");
    assert!(site_is_scip_eligible(dyn_site));

    let bare_site = resolution
        .unresolved
        .iter()
        .find(|u| u.callee_name == "unknownBareCall")
        .expect("unknownBareCall unresolved");
    assert!(!site_is_scip_eligible(bare_site));
}

#[test]
fn hybrid_lsp_servers_and_pyright_fallback_report_missing_binaries_honestly() {
    assert!(HYBRID_LSP_SERVERS
        .iter()
        .any(|s| s.binary == "typescript-language-server"));
    assert!(HYBRID_LSP_SERVERS
        .iter()
        .any(|s| s.binary == "pyright-langserver"));
    assert!(HYBRID_LSP_SERVERS
        .iter()
        .any(|s| s.binary == "sourcekit-lsp"));
    assert!(HYBRID_LSP_SERVERS
        .iter()
        .any(|s| s.binary == "rust-analyzer"));
    assert!(fallback_servers_for("pyright")
        .iter()
        .any(|(bin, _)| *bin == "pyright-langserver"));

    let defs_py = "class Worker:\n    def compute(self):\n        return 1\n";
    let py_src = "def run(obj):\n    return obj.compute()\n";
    let extractions = vec![
        extract_file("worker.py", defs_py),
        extract_file("app.py", py_src),
    ];
    let mut sources = BTreeMap::new();
    sources.insert("worker.py".to_string(), defs_py.to_string());
    sources.insert("app.py".to_string(), py_src.to_string());

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).expect("resolve");

    let temp_root = std::env::temp_dir().join(format!("devmap-hybrid-lsp-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&temp_root);
    let cancel = AtomicBool::new(false);
    let config = LspEnrichmentConfig {
        pass_budget: Duration::from_secs(5),
        path_override: Some(std::ffi::OsString::new()),
        selective_hybrid: true,
        ..LspEnrichmentConfig::default()
    };
    let report = enrich_with_language_servers_configured(
        &temp_root,
        &extractions,
        &sources,
        &mut resolution,
        &config,
        &cancel,
    );
    let _ = std::fs::remove_dir_all(&temp_root);

    assert_eq!(report.edges_added, 0);
    assert_eq!(report.servers.len(), 1);
    assert_eq!(report.servers[0].binary, "pyright-langserver");
    assert_eq!(
        report.servers[0].did_not_run,
        Some(LspDidNotRun::MissingBinary)
    );
}
