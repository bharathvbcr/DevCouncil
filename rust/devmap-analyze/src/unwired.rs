//! File-level unwiredness scan: source files nothing in production depends on.
//!
//! Owned by `devmap-analyze` so both persisted generations (`generations.analysis_json`)
//! and static artifacts (`code_graph.json`, `repo_map.json`) compute file unwiredness
//! from one place and never disagree.

use devmap_extract::languages::Capability;
use devmap_extract::model::{
    confidence_millis, EdgeKind, Extraction, FileLiveness, ParseOutcome, WiringKind,
};
use devmap_resolve::model::ResolvedEdge;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Milliconfidence floor for the confident (`extracted`) tier.
///
/// Compared in milliconfidence rather than as `f32` because SQLite REAL cannot
/// round-trip `f32` 0.9: an edge persisted at HIGH reads back as 0.89999997,
/// so a `>= 0.9` float comparison would silently stop counting every
/// unique-global call as wiring on a store round trip while counting it
/// in-process.
const EXTRACTED_FLOOR_MILLIS: i64 = 900;

/// Result of scanning a corpus for unwired source files, alongside the counts
/// of files excluded by each gate so an empty list can be distinguished from a
/// corpus the gates swallowed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwiredScan {
    pub paths: Vec<String>,
    /// Files dropped because their own imports were never extracted.
    #[serde(default)]
    pub excluded_coverage_loss: usize,
    /// Files dropped because **no importer could ever have been seen** — their
    /// language has no import extractor in this build.
    #[serde(default)]
    pub excluded_import_blind: usize,
    /// Paths dropped by the import-blind gate, sorted.
    #[serde(default)]
    pub excluded_import_blind_paths: Vec<String>,
    /// Files that were never in the population: prose, data, configuration,
    /// lockfiles, environment files.
    #[serde(default)]
    pub excluded_not_code: usize,
    /// How many of each kind, keyed by the reason `FileLiveness::NotCode`
    /// carries.
    #[serde(default)]
    pub excluded_not_code_reasons: BTreeMap<String, usize>,
    /// Files that are code, reached by something no import edge records: an
    /// entry root, a test, a fixture, a package marker, a tool config, an
    /// ambient declaration, a vendored or generated file.
    #[serde(default)]
    pub excluded_exempt: usize,
    /// The subset of `excluded_exempt` whose language puts the unit of use at
    /// the directory (for example, a Terraform `.tf` file).
    #[serde(default)]
    pub excluded_directory_unit: usize,
}

/// Coverage / exclusion counts from an [`UnwiredScan`], without duplicating the
/// candidate path list. Carried on live query responses beside
/// `unwired_candidates`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwiredExcluded {
    #[serde(default)]
    pub excluded_coverage_loss: usize,
    #[serde(default)]
    pub excluded_import_blind: usize,
    #[serde(default)]
    pub excluded_import_blind_paths: Vec<String>,
    #[serde(default)]
    pub excluded_not_code: usize,
    #[serde(default)]
    pub excluded_not_code_reasons: BTreeMap<String, usize>,
    #[serde(default)]
    pub excluded_exempt: usize,
    #[serde(default)]
    pub excluded_directory_unit: usize,
}

impl UnwiredScan {
    /// Extract the coverage / exclusion metadata without duplicating `paths`.
    pub fn excluded(&self) -> UnwiredExcluded {
        UnwiredExcluded {
            excluded_coverage_loss: self.excluded_coverage_loss,
            excluded_import_blind: self.excluded_import_blind,
            excluded_import_blind_paths: self.excluded_import_blind_paths.clone(),
            excluded_not_code: self.excluded_not_code,
            excluded_not_code_reasons: self.excluded_not_code_reasons.clone(),
            excluded_exempt: self.excluded_exempt,
            excluded_directory_unit: self.excluded_directory_unit,
        }
    }
}

/// Whether any dynamic reference in the corpus names this file.
///
/// Three spellings, because a specifier does not have to name a file the way
/// the filesystem does:
///
/// * the path as written — `import('./src/App.tsx')`;
/// * the path without its extension — `import('./src/App')`, and `pkg.mod`
///   arriving as the form `pkg/mod` for `pkg/mod.py`;
/// * the package directory, for `importlib.import_module("pkg")` reaching
///   `pkg/__init__.py`.
pub fn reached_dynamically(path: &str, forms: &BTreeSet<&str>) -> bool {
    if forms.contains(path) {
        return true;
    }
    if let Some((stem, _)) = path.rsplit_once('.') {
        if forms.contains(stem) {
            return true;
        }
    }
    for init in [
        "/__init__.py",
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/mod.rs",
    ] {
        if let Some(package) = path.strip_suffix(init) {
            if forms.contains(package) {
                return true;
            }
        }
    }
    false
}

/// Whether one resolved edge is evidence that another file depends on this one.
fn is_wiring_evidence(edge: &ResolvedEdge) -> bool {
    if matches!(
        edge.edge_kind,
        EdgeKind::Contains | EdgeKind::Defines | EdgeKind::MemberOf
    ) {
        return false;
    }
    edge.edge_kind == EdgeKind::Imports
        || confidence_millis(edge.confidence.0) >= EXTRACTED_FLOOR_MILLIS
}

/// Whether this file sits in a Go package something imports.
///
/// Matched on the file's own directory, not on a prefix: a package does not
/// include its subdirectories, and treating `app/store` as covering
/// `app/store/internal/x.go` would exempt a genuinely stranded file one level
/// down.
///
/// Files at the repository root have no `/` in `file_path` and normalize to
/// `"."` to match `package:./<pkg>` (emitted by `go_import_edge_targets` via
/// `parent_dir`) and slashless `package:<pkg>` nodes.
fn file_is_in_imported_go_package(ext: &Extraction, imported: &BTreeSet<&str>) -> bool {
    if ext.language != "go" || imported.is_empty() {
        return false;
    }
    let directory = match ext.file_path.rsplit_once('/') {
        Some((directory, _file)) if !directory.is_empty() => directory,
        _ => ".",
    };
    imported.contains(directory)
}

/// Scan `extractions` and `edges` for production code files with no inbound
/// production wiring evidence.
pub fn unwired_candidates(extractions: &[Extraction], edges: &[ResolvedEdge]) -> UnwiredScan {
    // Files whose *import* of something is not evidence that a human wired it.
    //
    // Only the *source* side is filtered. A vendored file can still be an
    // unwired candidate itself — that question is answered by the
    // `WiringKind::Vendored` exemption further down, on its own grounds.
    let non_authoring_importers: BTreeSet<&str> = extractions
        .iter()
        .filter(|ext| {
            ext.wiring.iter().any(|w| {
                matches!(
                    w.kind,
                    WiringKind::TestFile | WiringKind::Vendored | WiringKind::GeneratedFile
                )
            })
        })
        .map(|ext| ext.file_path.as_str())
        .collect();

    let mut depended_on_by_production: BTreeSet<&str> = BTreeSet::new();
    let mut imported_go_packages: BTreeSet<&str> = BTreeSet::new();
    for edge in edges {
        if !is_wiring_evidence(edge) || edge.source_file == edge.target_file {
            continue;
        }
        if non_authoring_importers.contains(edge.source_file.as_str()) {
            continue;
        }
        if let Some(package_node) = edge.target_file.strip_prefix("package:") {
            if !package_node.is_empty() {
                // `package:<dir>/<pkg>` — the package name is the last segment
                // and the directory is what precedes it (`package:./<pkg>`
                // yields `"."`). Slashless `package:<pkg>` also refers to the
                // repository root package `"."`.
                let directory = match package_node.rsplit_once('/') {
                    Some((directory, _package)) if !directory.is_empty() => directory,
                    _ => ".",
                };
                imported_go_packages.insert(directory);
            }
            continue;
        }
        // A Swift `import Kit` lands on `module:Kit`. That names the module,
        // not every file in it: a sibling production never mentions is still
        // unwired, the same way a Python module imported only by its test is.
        // A synthetic `contract:<path>` boundary node (#346) is not a file.
        if edge.target_file.starts_with("module:")
            || edge
                .target_file
                .starts_with(devmap_resolve::resolver::CONTRACT_NODE_PREFIX)
        {
            continue;
        }
        depended_on_by_production.insert(edge.target_file.as_str());
    }

    // Files a *dynamic* reference reaches, which no import edge records.
    // Filtered by `non_authoring_importers` (tests, vendored bundles, and
    // generated files) for the same reason static edges are: a dynamic import
    // from a test, vendored, or generated file is not production wiring.
    let dynamic_forms: BTreeSet<&str> = extractions
        .iter()
        .filter(|ext| !non_authoring_importers.contains(ext.file_path.as_str()))
        .flat_map(|ext| ext.wiring.iter())
        .filter(|wiring| wiring.kind == WiringKind::DynamicImport)
        .map(|wiring| wiring.target_symbol.as_str())
        .collect();

    let mut excluded_coverage_loss = 0usize;
    let mut excluded_import_blind = 0usize;
    let mut excluded_import_blind_paths: Vec<String> = Vec::new();
    let mut excluded_not_code = 0usize;
    let mut excluded_not_code_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut excluded_exempt = 0usize;
    let mut excluded_directory_unit = 0usize;
    let mut candidates: Vec<String> = extractions
        .iter()
        .filter(|ext| {
            // Wiring evidence first, and uncounted: a file something depends on
            // is not *excluded* from the finding, it simply is not one.
            if depended_on_by_production.contains(ext.file_path.as_str())
                || file_is_in_imported_go_package(ext, &imported_go_packages)
                || reached_dynamically(&ext.file_path, &dynamic_forms)
            {
                return false;
            }
            match ext.file_liveness() {
                FileLiveness::NotCode { reason } => {
                    excluded_not_code += 1;
                    *excluded_not_code_reasons
                        .entry(reason.to_string())
                        .or_default() += 1;
                    return false;
                }
                FileLiveness::Exempt { kind, .. } => {
                    excluded_exempt += 1;
                    if kind == WiringKind::DirectoryUnit {
                        excluded_directory_unit += 1;
                    }
                    return false;
                }
                FileLiveness::Candidate => {}
            }
            if ext.is_parse_failure() || matches!(ext.parse_outcome, ParseOutcome::Fallback { .. })
            {
                excluded_coverage_loss += 1;
                return false;
            }
            if !ext.capabilities().contains(Capability::Imports) {
                excluded_import_blind += 1;
                excluded_import_blind_paths.push(ext.file_path.clone());
                return false;
            }
            true
        })
        .map(|ext| ext.file_path.clone())
        .collect();
    candidates.sort();
    candidates.dedup();
    excluded_import_blind_paths.sort();
    UnwiredScan {
        paths: candidates,
        excluded_coverage_loss,
        excluded_import_blind,
        excluded_import_blind_paths,
        excluded_not_code,
        excluded_not_code_reasons,
        excluded_exempt,
        excluded_directory_unit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_extract::model::{Confidence, WiringAnnotation};

    fn synthetic_extraction(
        path: &str,
        language: &str,
        wiring: Vec<WiringAnnotation>,
    ) -> Extraction {
        let mut ext: Extraction = serde_json::from_value(serde_json::json!({
            "file_path": path,
            "language": language,
            "content_hash": 0,
            "symbols": [],
            "imports": [],
            "calls": [],
            "exports": [],
            "references": [],
            "routes": [],
            "wiring": [],
            "diagnostics": [],
            "parse_outcome": "Clean",
            "engine": {"TreeSitter": {"grammar": language, "grammar_version": 1}}
        }))
        .expect("synthetic extraction");
        ext.wiring = wiring;
        ext
    }

    fn import_edge(source: &str, target: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_file: source.to_string(),
            source_symbol: source.to_string(),
            target_file: target.to_string(),
            target_symbol: target.to_string(),
            edge_kind: EdgeKind::Imports,
            confidence: Confidence(1.0),
            resolution: None,
            evidence: None,
            details: None,
        }
    }

    #[test]
    fn root_go_package_imported_via_dot_slash_is_not_unwired() {
        let extractions = vec![
            synthetic_extraction("util.go", "go", vec![]),
            synthetic_extraction("cmd/app/main.go", "go", vec![]),
        ];
        let edges = vec![import_edge("cmd/app/main.go", "package:./rootpkg")];
        let scan = unwired_candidates(&extractions, &edges);
        assert!(
            !scan.paths.iter().any(|p| p == "util.go"),
            "root Go file imported via package:./<pkg> must not be unwired: {:?}",
            scan.paths
        );
    }

    #[test]
    fn root_go_package_imported_via_slashless_package_node_is_not_unwired() {
        let extractions = vec![
            synthetic_extraction("util.go", "go", vec![]),
            synthetic_extraction("cmd/app/main.go", "go", vec![]),
        ];
        let edges = vec![import_edge("cmd/app/main.go", "package:rootpkg")];
        let scan = unwired_candidates(&extractions, &edges);
        assert!(
            !scan.paths.iter().any(|p| p == "util.go"),
            "root Go file imported via slashless package:<pkg> must not be unwired: {:?}",
            scan.paths
        );
    }

    #[test]
    fn vendored_and_generated_dynamic_imports_do_not_clear_unwired_files() {
        let extractions = vec![
            synthetic_extraction("src/stranded_vendored.ts", "typescript", vec![]),
            synthetic_extraction("src/stranded_generated.ts", "typescript", vec![]),
            synthetic_extraction("src/wired_prod.ts", "typescript", vec![]),
            synthetic_extraction(
                "vendor/bundle.ts",
                "typescript",
                vec![
                    WiringAnnotation {
                        kind: WiringKind::Vendored,
                        target_symbol: "vendor/bundle.ts".to_string(),
                        details: "vendored".to_string(),
                    },
                    WiringAnnotation {
                        kind: WiringKind::DynamicImport,
                        target_symbol: "src/stranded_vendored".to_string(),
                        details: "dynamic".to_string(),
                    },
                ],
            ),
            synthetic_extraction(
                "gen/registry.ts",
                "typescript",
                vec![
                    WiringAnnotation {
                        kind: WiringKind::GeneratedFile,
                        target_symbol: "gen/registry.ts".to_string(),
                        details: "generated".to_string(),
                    },
                    WiringAnnotation {
                        kind: WiringKind::DynamicImport,
                        target_symbol: "src/stranded_generated".to_string(),
                        details: "dynamic".to_string(),
                    },
                ],
            ),
            synthetic_extraction(
                "src/app.ts",
                "typescript",
                vec![WiringAnnotation {
                    kind: WiringKind::DynamicImport,
                    target_symbol: "src/wired_prod".to_string(),
                    details: "dynamic".to_string(),
                }],
            ),
        ];
        let scan = unwired_candidates(&extractions, &[]);
        assert!(
            scan.paths.iter().any(|p| p == "src/stranded_vendored.ts"),
            "vendored dynamic import must not clear production file: {:?}",
            scan.paths
        );
        assert!(
            scan.paths.iter().any(|p| p == "src/stranded_generated.ts"),
            "generated dynamic import must not clear production file: {:?}",
            scan.paths
        );
        assert!(
            !scan.paths.iter().any(|p| p == "src/wired_prod.ts"),
            "production dynamic import must clear production file: {:?}",
            scan.paths
        );
    }

    #[test]
    fn analysis_summary_without_unwired_deserializes_as_none() {
        let legacy = r#"{
            "total_files": 2,
            "total_symbols": 3,
            "total_edges": 1,
            "status": "Ok",
            "dead_symbols": [],
            "communities": []
        }"#;
        let summary: crate::AnalysisSummary =
            serde_json::from_str(legacy).expect("legacy summary without unwired must deserialize");
        assert!(
            summary.unwired.is_none(),
            "older generations without unwired must report None, not empty"
        );
    }
}
