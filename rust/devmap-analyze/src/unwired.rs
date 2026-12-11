//! File-level liveness analysis: unwired candidates and shared classification helpers.
//!
//! Shared across static JSON artifacts (`code_graph.json`, `repo_map.json`),
//! SQLite generation persistence (`generation_file_liveness`), and incremental
//! stacked-worktree evaluation (`StackedStore::unwired_page`) so all surfaces
//! agree on root Go package matching, non-authoring importers, dynamic imports,
//! and `FileLiveness` exclusions.

use std::collections::{BTreeMap, BTreeSet};

use devmap_extract::languages::Capability;
use devmap_extract::model::{
    confidence_millis, EdgeKind, Extraction, FileLiveness, ParseOutcome, WiringKind,
};
use devmap_resolve::model::ResolvedEdge;
use serde::{Deserialize, Serialize};

/// Milliconfidence floor for the confident (`extracted`) tier.
///
/// Compared in milliconfidence rather than `f32` because an edge persisted at
/// `0.9` reads back from SQLite as `0.8999999761581421`, so a raw `>= 0.9`
/// float comparison would silently stop counting high-confidence edges after a
/// store round trip.
pub const EXTRACTED_FLOOR_MILLIS: i64 = 900;

/// Per-file liveness row persisted in `generation_file_liveness` and returned
/// by `StoreQueryEngine::unwired_files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLivenessReport {
    pub file_path: String,
    pub language: String,
    pub is_unwired: bool,
    pub is_unreachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_reason: Option<String>,
}

/// Generation-level exclusion counts accompanying unwired-file queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwiredExclusions {
    pub coverage_loss: usize,
    pub import_blind: usize,
    pub import_blind_paths: Vec<String>,
    pub not_code: usize,
    pub not_code_reasons: BTreeMap<String, usize>,
    pub exempt: usize,
    pub directory_unit: usize,
}

/// Output of [`unwired_candidates`]: the unwired candidate paths plus counts of
/// files excluded by each gate so an empty list can be distinguished from a
/// filter that swallowed the repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwiredScan {
    pub paths: Vec<String>,
    /// Files excluded because extraction failed or fell back to pattern recovery.
    pub excluded_coverage_loss: usize,
    /// Files excluded because their language has no import extraction capability.
    pub excluded_import_blind: usize,
    /// Sorted paths of import-blind files.
    pub excluded_import_blind_paths: Vec<String>,
    /// Files excluded as non-code (prose, data, lockfiles, configs, etc.).
    pub excluded_not_code: usize,
    /// Breakdown of `excluded_not_code` by reason label.
    pub excluded_not_code_reasons: BTreeMap<String, usize>,
    /// Files excluded by a `FileLiveness::Exempt` wiring annotation.
    pub excluded_exempt: usize,
    /// Subset of `excluded_exempt` whose language unit of use is a directory (e.g. `.tf`).
    pub excluded_directory_unit: usize,
}

impl UnwiredScan {
    pub fn exclusions(&self) -> UnwiredExclusions {
        UnwiredExclusions {
            coverage_loss: self.excluded_coverage_loss,
            import_blind: self.excluded_import_blind,
            import_blind_paths: self.excluded_import_blind_paths.clone(),
            not_code: self.excluded_not_code,
            not_code_reasons: self.excluded_not_code_reasons.clone(),
            exempt: self.excluded_exempt,
            directory_unit: self.excluded_directory_unit,
        }
    }
}

/// Combined file-liveness scan written to SQLite per generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLivenessScan {
    pub rows: Vec<FileLivenessReport>,
    pub exclusions: UnwiredExclusions,
}

/// Classification of a single file when no production wiring evidence reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileLivenessDecision {
    Candidate,
    NotCode { reason: &'static str },
    Exempt { kind: WiringKind, reason: String },
    CoverageLoss,
    ImportBlind,
}

impl FileLivenessDecision {
    /// Human-readable exclusion token stored in `generation_file_liveness.exclusion_reason`.
    pub fn exclusion_reason(&self) -> Option<String> {
        match self {
            Self::Candidate => None,
            Self::NotCode { reason } => Some(format!("not_code:{reason}")),
            Self::Exempt { reason, .. } => Some(format!("exempt:{reason}")),
            Self::CoverageLoss => Some("coverage_loss".to_string()),
            Self::ImportBlind => Some("import_blind".to_string()),
        }
    }
}

/// Classify a file that has no inbound production wiring evidence.
///
/// Shared by [`unwired_candidates`], [`file_liveness_scan`], and stacked
/// overlay evaluation so every surface applies the exact same gates in the
/// exact same order.
pub fn classify_file_liveness(ext: &Extraction) -> FileLivenessDecision {
    match ext.file_liveness() {
        FileLiveness::NotCode { reason } => return FileLivenessDecision::NotCode { reason },
        FileLiveness::Exempt { kind, reason } => {
            return FileLivenessDecision::Exempt { kind, reason };
        }
        FileLiveness::Candidate => {}
    }
    if ext.is_parse_failure() || matches!(ext.parse_outcome, ParseOutcome::Fallback { .. }) {
        return FileLivenessDecision::CoverageLoss;
    }
    if !ext.capabilities().contains(Capability::Imports) {
        return FileLivenessDecision::ImportBlind;
    }
    FileLivenessDecision::Candidate
}

/// Whether an extraction's imports and dynamic references should NOT count as
/// evidence that a human wired a target module into production.
pub fn is_non_authoring_importer(ext: &Extraction) -> bool {
    ext.wiring.iter().any(|w| {
        matches!(
            w.kind,
            WiringKind::TestFile | WiringKind::Vendored | WiringKind::GeneratedFile
        )
    })
}

/// Whether an edge with the given kind and confidence is evidence that its
/// source file depends on its target file.
pub fn is_wiring_evidence_parts(edge_kind: EdgeKind, confidence: f32) -> bool {
    if matches!(
        edge_kind,
        EdgeKind::Contains | EdgeKind::Defines | EdgeKind::MemberOf
    ) {
        return false;
    }
    edge_kind == EdgeKind::Imports || confidence_millis(confidence) >= EXTRACTED_FLOOR_MILLIS
}

/// Whether one resolved edge is evidence that another file depends on this one.
pub fn is_wiring_evidence(edge: &ResolvedEdge) -> bool {
    is_wiring_evidence_parts(edge.edge_kind, edge.confidence.0)
}

/// Extract the normalized Go package directory from a synthetic `package:...`
/// edge target.
///
/// Handles:
/// * `package:./<pkg>` -> `Some(".")` (root package as emitted by `go_import_edge_targets`)
/// * `package:<pkg>` -> `Some(".")` (slashless root package)
/// * `package:<dir>/<pkg>` -> `Some("<dir>")` (nested package)
/// * `package:./<dir>/<pkg>` -> `Some("<dir>")`
pub fn go_package_dir_from_target(target_file: &str) -> Option<&str> {
    let package_node = target_file.strip_prefix("package:")?;
    match package_node.rsplit_once('/') {
        Some((directory, _package)) if !directory.is_empty() => {
            if directory == "." {
                Some(".")
            } else {
                Some(directory.strip_prefix("./").unwrap_or(directory))
            }
        }
        _ => Some("."),
    }
}

/// Normalize a Go source file's path to its package directory.
///
/// Root Go files (e.g. `main.go`) map to `"."` to match `package:./<pkg>` and
/// slashless `package:<pkg>` nodes.
pub fn go_file_package_dir(file_path: &str) -> &str {
    match file_path.rsplit_once('/') {
        Some((directory, _file)) if !directory.is_empty() => {
            if directory == "." {
                "."
            } else {
                directory.strip_prefix("./").unwrap_or(directory)
            }
        }
        _ => ".",
    }
}

/// Whether this file sits in a Go package something imports.
///
/// Matched on the file's own directory, not on a prefix: a package does not
/// include its subdirectories.
pub fn file_is_in_imported_go_package(ext: &Extraction, imported: &BTreeSet<&str>) -> bool {
    if ext.language != "go" || imported.is_empty() {
        return false;
    }
    imported.contains(go_file_package_dir(&ext.file_path))
}

/// Whether any dynamic reference in the corpus names this file.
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

/// Identify unwired candidate files from extractions and resolved edges.
pub fn unwired_candidates(extractions: &[Extraction], edges: &[ResolvedEdge]) -> UnwiredScan {
    let non_authoring_importers: BTreeSet<&str> = extractions
        .iter()
        .filter(|ext| is_non_authoring_importer(ext))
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
        if let Some(directory) = go_package_dir_from_target(&edge.target_file) {
            imported_go_packages.insert(directory);
            continue;
        }
        if edge.target_file.starts_with("module:") {
            continue;
        }
        depended_on_by_production.insert(edge.target_file.as_str());
    }

    // Dynamic references from non-authoring importers (tests, vendored trees,
    // generated files) are not evidence of production wiring.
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
            if depended_on_by_production.contains(ext.file_path.as_str())
                || file_is_in_imported_go_package(ext, &imported_go_packages)
                || reached_dynamically(&ext.file_path, &dynamic_forms)
            {
                return false;
            }
            match classify_file_liveness(ext) {
                FileLivenessDecision::NotCode { reason } => {
                    excluded_not_code += 1;
                    *excluded_not_code_reasons
                        .entry(reason.to_string())
                        .or_default() += 1;
                    false
                }
                FileLivenessDecision::Exempt { kind, .. } => {
                    excluded_exempt += 1;
                    if kind == WiringKind::DirectoryUnit {
                        excluded_directory_unit += 1;
                    }
                    false
                }
                FileLivenessDecision::CoverageLoss => {
                    excluded_coverage_loss += 1;
                    false
                }
                FileLivenessDecision::ImportBlind => {
                    excluded_import_blind += 1;
                    excluded_import_blind_paths.push(ext.file_path.clone());
                    false
                }
                FileLivenessDecision::Candidate => true,
            }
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

/// Produce per-file liveness rows and generation-level exclusion counts from
/// extractions, resolved edges, and `DeadClusterScan.unreachable_files`.
///
/// Every file that is unwired, unreachable, or excluded from unwired analysis
/// gets a row in `rows`; wired production files that are also reachable need no
/// row.
pub fn file_liveness_scan(
    extractions: &[Extraction],
    edges: &[ResolvedEdge],
    unreachable_files: &[String],
) -> FileLivenessScan {
    let non_authoring_importers: BTreeSet<&str> = extractions
        .iter()
        .filter(|ext| is_non_authoring_importer(ext))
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
        if let Some(directory) = go_package_dir_from_target(&edge.target_file) {
            imported_go_packages.insert(directory);
            continue;
        }
        if edge.target_file.starts_with("module:") {
            continue;
        }
        depended_on_by_production.insert(edge.target_file.as_str());
    }

    let dynamic_forms: BTreeSet<&str> = extractions
        .iter()
        .filter(|ext| !non_authoring_importers.contains(ext.file_path.as_str()))
        .flat_map(|ext| ext.wiring.iter())
        .filter(|wiring| wiring.kind == WiringKind::DynamicImport)
        .map(|wiring| wiring.target_symbol.as_str())
        .collect();

    let unreachable_set: BTreeSet<&str> = unreachable_files.iter().map(String::as_str).collect();

    let mut exclusions = UnwiredExclusions::default();
    let mut by_path: BTreeMap<String, FileLivenessReport> = BTreeMap::new();

    for ext in extractions {
        let is_unreachable = unreachable_set.contains(ext.file_path.as_str());
        let wired = depended_on_by_production.contains(ext.file_path.as_str())
            || file_is_in_imported_go_package(ext, &imported_go_packages)
            || reached_dynamically(&ext.file_path, &dynamic_forms);

        let (is_unwired, exclusion_reason) = if wired {
            (false, None)
        } else {
            let decision = classify_file_liveness(ext);
            match &decision {
                FileLivenessDecision::NotCode { reason } => {
                    exclusions.not_code += 1;
                    *exclusions
                        .not_code_reasons
                        .entry((*reason).to_string())
                        .or_default() += 1;
                }
                FileLivenessDecision::Exempt { kind, .. } => {
                    exclusions.exempt += 1;
                    if *kind == WiringKind::DirectoryUnit {
                        exclusions.directory_unit += 1;
                    }
                }
                FileLivenessDecision::CoverageLoss => {
                    exclusions.coverage_loss += 1;
                }
                FileLivenessDecision::ImportBlind => {
                    exclusions.import_blind += 1;
                    exclusions.import_blind_paths.push(ext.file_path.clone());
                }
                FileLivenessDecision::Candidate => {}
            }
            (
                matches!(decision, FileLivenessDecision::Candidate),
                decision.exclusion_reason(),
            )
        };

        if is_unwired || is_unreachable || exclusion_reason.is_some() {
            by_path.insert(
                ext.file_path.clone(),
                FileLivenessReport {
                    file_path: ext.file_path.clone(),
                    language: ext.language.clone(),
                    is_unwired,
                    is_unreachable,
                    exclusion_reason,
                },
            );
        }
    }

    // Preserve any unreachable file that wasn't already inserted (defensive).
    for path in unreachable_files {
        by_path
            .entry(path.clone())
            .or_insert_with(|| FileLivenessReport {
                file_path: path.clone(),
                language: String::new(),
                is_unwired: false,
                is_unreachable: true,
                exclusion_reason: None,
            });
    }

    exclusions.import_blind_paths.sort();
    FileLivenessScan {
        rows: by_path.into_values().collect(),
        exclusions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_extract::model::{Confidence, ExtractionEngine, WiringAnnotation};

    fn make_ext(path: &str, language: &str, wiring: Vec<WiringAnnotation>) -> Extraction {
        let mut ext: Extraction = serde_json::from_value(serde_json::json!({
            "file_path": path,
            "language": language,
            "content_hash": 1,
            "parse_outcome": "Clean",
            "symbols": [],
            "imports": [],
            "calls": []
        }))
        .expect("minimal extraction json");
        ext.wiring = wiring;
        ext.engine = ExtractionEngine::TreeSitter {
            grammar: language.to_string(),
            grammar_version: 1,
        };
        ext
    }

    fn import_edge(source_file: &str, target_file: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_file: source_file.to_string(),
            target_file: target_file.to_string(),
            source_symbol: source_file.to_string(),
            target_symbol: target_file.to_string(),
            edge_kind: EdgeKind::Imports,
            confidence: Confidence(1.0),
            resolution: None,
            details: None,
            evidence: None,
        }
    }

    #[test]
    fn root_go_package_matches_dot_slash_and_slashless_targets() {
        assert_eq!(go_package_dir_from_target("package:./rootpkg"), Some("."));
        assert_eq!(go_package_dir_from_target("package:rootpkg"), Some("."));
        assert_eq!(
            go_package_dir_from_target("package:app/store/store"),
            Some("app/store")
        );
        assert_eq!(go_file_package_dir("helper.go"), ".");
        assert_eq!(go_file_package_dir("app/store/helper.go"), "app/store");

        let extractions = vec![
            make_ext("helper.go", "go", vec![]),
            make_ext("cmd/app/main.go", "go", vec![]),
            make_ext("sub/orphan.go", "go", vec![]),
        ];
        let edges_dot = vec![import_edge("cmd/app/main.go", "package:./rootpkg")];
        let scan_dot = unwired_candidates(&extractions, &edges_dot);
        assert!(
            !scan_dot.paths.contains(&"helper.go".to_string()),
            "root Go file must be cleared by package:./rootpkg, got {:?}",
            scan_dot.paths
        );
        assert!(
            scan_dot.paths.contains(&"sub/orphan.go".to_string()),
            "subdirectory Go file must NOT be cleared by root package import"
        );

        let edges_slashless = vec![import_edge("cmd/app/main.go", "package:rootpkg")];
        let scan_slashless = unwired_candidates(&extractions, &edges_slashless);
        assert!(
            !scan_slashless.paths.contains(&"helper.go".to_string()),
            "root Go file must be cleared by slashless package:rootpkg, got {:?}",
            scan_slashless.paths
        );
    }

    #[test]
    fn vendored_and_generated_dynamic_imports_do_not_clear_unwired_files() {
        let target = make_ext("src/orphan.ts", "typescript", vec![]);
        let vendored = make_ext(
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
                    target_symbol: "src/orphan".to_string(),
                    details: "import('src/orphan')".to_string(),
                },
            ],
        );
        let generated = make_ext(
            "gen/routes.ts",
            "typescript",
            vec![
                WiringAnnotation {
                    kind: WiringKind::GeneratedFile,
                    target_symbol: "gen/routes.ts".to_string(),
                    details: "generated".to_string(),
                },
                WiringAnnotation {
                    kind: WiringKind::DynamicImport,
                    target_symbol: "src/orphan.ts".to_string(),
                    details: "import('src/orphan.ts')".to_string(),
                },
            ],
        );
        let scan = unwired_candidates(&[target.clone(), vendored, generated], &[]);
        assert!(
            scan.paths.contains(&"src/orphan.ts".to_string()),
            "vendored/generated dynamic imports must not clear production unwired file: {:?}",
            scan.paths
        );

        // Contrast: a real production file's dynamic import DOES clear it.
        let prod = make_ext(
            "src/app.ts",
            "typescript",
            vec![WiringAnnotation {
                kind: WiringKind::DynamicImport,
                target_symbol: "src/orphan".to_string(),
                details: "import('src/orphan')".to_string(),
            }],
        );
        let scan_prod = unwired_candidates(&[target, prod], &[]);
        assert!(
            !scan_prod.paths.contains(&"src/orphan.ts".to_string()),
            "production dynamic import must clear unwired file: {:?}",
            scan_prod.paths
        );
    }
}
