//! Per-file analysis contributions for proportional incremental builds (schema v31 / T8).
//!
//! Each file's [`FileAnalysisContribution`] captures the compact, serializable facts
//! derived from its [`Extraction`], its resolved edges, and its unresolved ledger rows.
//! Combining updated contributions for affected files with stored contributions for
//! unchanged files via [`analyze_from_contributions`] produces an [`AnalysisSummary`]
//! byte-for-byte identical to [`crate::analyze_with_discovery`] without decoding
//! unaffected full extractions or loading unaffected edges/unresolved rows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use devmap_extract::model::{EdgeKind, Extraction, ExtractionEngine, ReferenceKind};
use devmap_resolve::model::{
    Resolution, ResolutionResult, ResolvedEdge, UnresolvedKind, UnresolvedReference,
};
use serde::{Deserialize, Serialize};

use crate::clustering::detect_communities_from_weights;
use crate::dead_clusters::{dead_clusters_from_summary, is_reaching_edge, is_symbol_edge};
use crate::liveness::{
    ambiguous_ledger_rows_slice, analyze_liveness_from_summary, is_ambiguous_edge,
    is_namesake_veto_row, record_ambiguous, site_byte, DiscoveryCoverage,
};
use crate::model::{AnalysisStatus, AnalysisSummary, PartialCauses};
use crate::resolution_rate::{
    is_attribution, is_explained, is_grammar_read, is_vendored_path, reported_language,
    resolution_rate_from_contributions, UnresolvedTaxonomy,
};
use crate::{combine_reasons, CloneCoverage};

/// Pre-aggregated ambiguous-edge evidence emitted by one source file for a
/// `(target_file, target_symbol)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbiguousSiteEvidence {
    pub target_file: String,
    pub target_symbol: String,
    pub sites: u32,
    pub first_enclosing: String,
    pub first_member: String,
    pub first_byte: Option<u32>,
}

/// Pre-aggregated namesake-veto unresolved evidence emitted by one source file
/// for a bare `callee_name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedSiteEvidence {
    pub callee_name: String,
    pub sites: u32,
    pub first_enclosing: String,
    pub first_byte: Option<u32>,
}

/// Per-file analysis contribution stored in schema v31 (`analysis_contribution_rows`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileAnalysisContribution {
    pub file_path: String,
    /// Lightweight stripped `Extraction` holding only what liveness and
    /// dead-cluster exemptions inspect (symbols without docstrings/signatures,
    /// wiring, parse_outcome, and minimal Go/Swift/C/Heritage facts).
    pub analysis_extraction: Extraction,
    pub symbol_count: usize,
    pub edge_count: usize,
    pub unresolved_count: usize,
    pub signed_symbols: usize,
    pub unsigned_symbols: usize,

    // Resolution-rate additive fields
    pub reported_language: String,
    pub is_vendored: bool,
    pub is_grammar_read: bool,
    pub resolved_sites: usize,
    pub unresolved_sites: usize,
    pub explained_sites: usize,
    pub taxonomy: UnresolvedTaxonomy,

    // Community-detection file-graph fields
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cross_file_edges: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_target_files: BTreeSet<String>,
    /// Target files reached by production wiring evidence edges from this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wiring_target_files: Vec<String>,

    // Liveness & dead-cluster graph projections
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub called_targets: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_targets: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch_targets: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_dispatch_ambiguous_targets: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supertypes: Vec<((String, String), (String, String))>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_namesake_names: Vec<String>,
    /// Reaching edges emitted by this file, preserved in R4 emission order so
    /// `dead_clusters` assigns identical node and cluster IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reaching_edges: Vec<(String, String)>,
    /// Deterministic non-structural edges `(source_symbol, target_file, target_symbol)`
    /// used by iterative dead-caller peeling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peel_edges: Vec<(String, String, String)>,
    /// Targets kept alive by implicit-receiver subtype overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implicit_override_targets: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifying_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_evidence: Vec<AmbiguousSiteEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_evidence: Vec<UnresolvedSiteEvidence>,
}

/// Merged corpus-wide graph summary assembled from per-file contributions,
/// consumed by `liveness` and `dead_clusters`.
pub(crate) struct MergedGraphSummary<'a> {
    pub called_symbols: HashSet<(String, String)>,
    pub ambiguous_symbols: HashSet<(String, String)>,
    pub dispatch_only: HashSet<(String, String)>,
    pub supertypes: HashMap<(&'a str, &'a str), Vec<(&'a str, &'a str)>>,
    pub unresolved_names: BTreeSet<String>,
    pub reaching_edges: Vec<(&'a str, &'a str)>,
    pub peel_edges: Vec<(&'a str, &'a str, &'a str)>,
    pub implicit_override_targets: HashSet<(String, String)>,
    pub qualifying_targets: BTreeSet<&'a str>,
    pub contributions: &'a [FileAnalysisContribution],
}

fn is_c_family_lang(language: &str) -> bool {
    matches!(language, "c" | "cpp" | "objc" | "cuda")
}

fn is_c_header(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".h")
        || lower.ends_with(".hh")
        || lower.ends_with(".hpp")
        || lower.ends_with(".hxx")
        || lower.ends_with(".cuh")
}

/// Strip an [`Extraction`] down to only the fields read by `liveness` and
/// `dead_clusters` so stored contributions stay compact.
pub fn strip_extraction_for_analysis(ext: &Extraction) -> Extraction {
    let keep_exports = is_c_family_lang(&ext.language) && is_c_header(&ext.file_path);
    let has_heritage = ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Heritage);
    let is_go = ext.language == "go";
    let is_swift = ext.language == "swift";
    let is_python = ext.code_language() == "python";

    let mut symbols = ext.symbols.clone();
    for sym in &mut symbols {
        sym.docstring = None;
        sym.body_signature = None;
        sym.declaration_hash = None;
    }

    let references = ext
        .references
        .iter()
        .filter(|r| {
            if r.kind == ReferenceKind::Heritage {
                return true;
            }
            if is_swift && r.kind == ReferenceKind::HeritageInterface {
                return true;
            }
            if is_go
                && (matches!(r.kind, ReferenceKind::Type | ReferenceKind::TypeQualifier)
                    || (r.kind == ReferenceKind::Name && r.receiver_expr.is_none()))
            {
                return true;
            }
            false
        })
        .cloned()
        .collect();

    let diagnostics = ext
        .diagnostics
        .iter()
        .filter(|line| line.starts_with(devmap_extract::model::CALLS_DROPPED_PREFIX))
        .cloned()
        .collect();

    let scope_locals = if is_python && has_heritage {
        ext.scope_locals
            .iter()
            .filter(|(scope, _)| scope == &ext.file_path)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    Extraction {
        file_path: ext.file_path.clone(),
        language: ext.language.clone(),
        content_hash: ext.content_hash,
        engine: ext.engine.clone(),
        parse_outcome: ext.parse_outcome.clone(),
        symbols,
        imports: if has_heritage {
            ext.imports.clone()
        } else {
            Vec::new()
        },
        calls: Vec::new(),
        exports: if keep_exports {
            ext.exports.clone()
        } else {
            Vec::new()
        },
        references,
        diagnostics,
        routes: Vec::new(),
        wiring: ext.wiring.clone(),
        go_package: ext.go_package.clone(),
        jvm_package: ext.jvm_package.clone(),
        scope_receivers: Vec::new(),
        kotlin_lambda_spans: Vec::new(),
        kotlin_fn_facts: Vec::new(),
        kotlin_call_type_args: Vec::new(),
        cpp_template_fn_facts: Vec::new(),
        cpp_call_type_args: Vec::new(),
        swift_type_aliases: Vec::new(),
        go_build_constrained: ext.go_build_constrained,
        go_interface_methods: ext.go_interface_methods.clone(),
        go_method_params: ext.go_method_params.clone(),
        go_member_names: None,
        go_facts: None,
        scope_locals,
        rust_inline_modules: Vec::new(),
        rust_scope_facts: None,
        rust_deref_targets: Vec::new(),
        rust_blanket_impl_params: Vec::new(),
        rust_implicit_calls: Vec::new(),
        rust_try_conversions: Vec::new(),
        local_bindings: Vec::new(),
        source_code: None,
        literals: Vec::new(),
        js_objects: Vec::new(),
        jvm_decls: Vec::new(),
        package_scopes: Vec::new(),
        local_extents: Vec::new(),
        decl_gaps: Vec::new(),
        recovered_decl_ranges: Vec::new(),
        dynamic_dispatch: Vec::new(),
        tu_private_statics: Vec::new(),
        java_facts: None,
        cpp_usings: Vec::new(),
        cpp_namespace_scopes: Vec::new(),
        cpp_using_extracted: false,
        csharp_usings: Vec::new(),
        csharp_namespace_scopes: Vec::new(),
        csharp_using_extracted: false,
        py_facts: None,
        csharp_project_root: None,
        php_uses: Vec::new(),
        php_namespace_scopes: Vec::new(),
        clone_blocks: Vec::new(),
        process_invocations: Vec::new(),
        go_binary_hints: Vec::new(),
        embedded_assets: Vec::new(),
        http_client_calls: Vec::new(),
    }
}

/// Build one file's [`FileAnalysisContribution`] from its [`Extraction`] and
/// the edges and unresolved rows whose `source_file == ext.file_path` (in R4
/// emission order).
pub fn build_file_contribution(
    ext: &Extraction,
    file_edges: &[&ResolvedEdge],
    file_unresolved: &[&UnresolvedReference],
) -> FileAnalysisContribution {
    let mut signed_symbols = 0usize;
    let mut unsigned_symbols = 0usize;
    for sym in &ext.symbols {
        if sym.body_signature.is_some() {
            signed_symbols += 1;
        } else {
            unsigned_symbols += 1;
        }
    }

    let reported_lang = reported_language(ext).to_string();
    let vendored = is_vendored_path(&ext.file_path);
    let grammar_read = is_grammar_read(ext);

    // Resolution rate: count resolved attribution sites (deduplicating shared
    // fan-out Arc<Resolution> within this file).
    let mut resolved_sites = 0usize;
    let mut seen_fanouts: HashSet<*const Resolution> = HashSet::new();

    // Communities
    let mut cross_file_edges: BTreeMap<String, u32> = BTreeMap::new();
    let mut extra_target_files: BTreeSet<String> = BTreeSet::new();

    // Liveness & dead clusters
    let mut called_set: BTreeSet<(String, String)> = BTreeSet::new();
    let mut ambiguous_set: HashSet<(String, String)> = HashSet::new();
    let mut dispatch_set: BTreeSet<(String, String)> = BTreeSet::new();
    let mut non_dispatch_ambiguous_set: BTreeSet<(String, String)> = BTreeSet::new();
    let mut supertypes: Vec<((String, String), (String, String))> = Vec::new();
    let mut reaching_edges: Vec<(String, String)> = Vec::new();
    let mut peel_edges: Vec<(String, String, String)> = Vec::new();
    let mut implicit_override_set: BTreeSet<(String, String)> = BTreeSet::new();
    let mut qualifying_set: BTreeSet<String> = BTreeSet::new();
    let mut wiring_targets: BTreeSet<String> = BTreeSet::new();

    // Site evidence for ambiguous edges: keyed by (target_file, target_symbol) ->
    // (sites, (enclosing, member)).
    let mut amb_ev_map: BTreeMap<(String, String), (u32, String, String)> = BTreeMap::new();

    for edge in file_edges {
        // Communities: record cross-file edge weights and any synthetic target_file.
        if edge.target_file != ext.file_path {
            *cross_file_edges
                .entry(edge.target_file.clone())
                .or_default() += 1;
            extra_target_files.insert(edge.target_file.clone());
            if crate::unwired::is_wiring_evidence(edge) && !edge.target_file.starts_with("module:")
            {
                wiring_targets.insert(edge.target_file.clone());
            }
        }

        // Resolution rate
        if is_attribution(edge.edge_kind) {
            let count_it = match &edge.resolution {
                Some(resolution) => {
                    if matches!(**resolution, Resolution::Unresolved { .. }) {
                        false
                    } else if matches!(
                        **resolution,
                        Resolution::AmbiguousGlobal { .. }
                            | Resolution::LanguageServerDispatch { .. }
                            | Resolution::Dispatch { .. }
                    ) {
                        seen_fanouts.insert(std::sync::Arc::as_ptr(resolution))
                    } else {
                        true
                    }
                }
                None => true,
            };
            if count_it {
                resolved_sites += 1;
            }
        }

        // Supertypes (Extends / Implements)
        if matches!(edge.edge_kind, EdgeKind::Extends | EdgeKind::Implements)
            && !matches!(
                edge.resolution.as_deref(),
                Some(Resolution::AmbiguousGlobal { .. })
                    | Some(Resolution::LanguageServerDispatch { .. })
                    | Some(Resolution::Unresolved { .. })
            )
        {
            if let (Some(declarer), Some(supertype)) = (
                edge.source_symbol.rsplit("::").next(),
                edge.target_symbol.rsplit("::").next(),
            ) {
                supertypes.push((
                    (edge.source_file.clone(), declarer.to_string()),
                    (edge.target_file.clone(), supertype.to_string()),
                ));
            }
        }

        // Dead clusters: reaching edges & qualifying symbols
        if is_reaching_edge(edge) {
            reaching_edges.push((edge.source_symbol.clone(), edge.target_symbol.clone()));
        } else if is_symbol_edge(edge)
            && edge.resolution.as_deref().is_some_and(|resolution| {
                resolution.is_unproven_candidate_set()
                    || matches!(resolution, Resolution::Unresolved { .. })
            })
        {
            qualifying_set.insert(edge.target_symbol.clone());
        }

        // Liveness: called & ambiguous & dispatch_only & ambiguous site evidence
        if !matches!(
            edge.edge_kind,
            EdgeKind::Contains | EdgeKind::Defines | EdgeKind::MemberOf
        ) {
            if is_ambiguous_edge(edge) {
                record_ambiguous(&mut ambiguous_set, &edge.target_file, &edge.target_symbol);
                let short = edge
                    .target_symbol
                    .rsplit("::")
                    .next()
                    .unwrap_or(edge.target_symbol.as_str());
                let member = short.rsplit('.').next().unwrap_or(short);
                let bucket = if matches!(
                    edge.resolution.as_deref(),
                    Some(Resolution::Dispatch { .. })
                ) {
                    &mut dispatch_set
                } else {
                    &mut non_dispatch_ambiguous_set
                };
                for form in [edge.target_symbol.as_str(), short, member] {
                    bucket.insert((edge.target_file.clone(), form.to_string()));
                }

                // Ambiguous site evidence
                let key = (edge.target_file.clone(), edge.target_symbol.clone());
                match amb_ev_map.get_mut(&key) {
                    Some((count, best_enclosing, best_member)) => {
                        *count = count.saturating_add(1);
                        if (edge.source_symbol.as_str(), member)
                            < (best_enclosing.as_str(), best_member.as_str())
                        {
                            *best_enclosing = edge.source_symbol.clone();
                            *best_member = member.to_string();
                        }
                    }
                    None => {
                        amb_ev_map.insert(key, (1, edge.source_symbol.clone(), member.to_string()));
                    }
                }
            } else if !matches!(
                edge.resolution.as_deref(),
                Some(Resolution::Unresolved { .. })
            ) {
                called_set.insert((edge.target_file.clone(), edge.target_symbol.clone()));
                if let Some(short_name) = edge.target_symbol.rsplit("::").next() {
                    called_set.insert((edge.target_file.clone(), short_name.to_string()));
                }
                if edge.edge_kind != EdgeKind::Imports {
                    peel_edges.push((
                        edge.source_symbol.clone(),
                        edge.target_file.clone(),
                        edge.target_symbol.clone(),
                    ));
                }
            }
        }
    }

    // Unresolved ledger rows for this file
    let mut unresolved_sites = 0usize;
    let mut explained_sites = 0usize;
    let mut taxonomy = UnresolvedTaxonomy::default();
    let mut namesake_set: BTreeSet<String> = BTreeSet::new();
    let mut unres_ev_map: BTreeMap<String, (u32, String)> = BTreeMap::new();

    for (_, candidates) in ambiguous_ledger_rows_slice(file_unresolved) {
        for (file, symbol) in candidates {
            record_ambiguous(&mut ambiguous_set, file, symbol);
        }
    }

    for row in file_unresolved {
        unresolved_sites += 1;
        if is_explained(row) {
            explained_sites += 1;
        }
        taxonomy.record(&row.class);

        if is_namesake_veto_row(row) {
            namesake_set.insert(row.callee_name.clone());
            match unres_ev_map.get_mut(&row.callee_name) {
                Some((count, best_enclosing)) => {
                    *count = count.saturating_add(1);
                    if row.source_symbol.as_str() < best_enclosing.as_str() {
                        *best_enclosing = row.source_symbol.clone();
                    }
                }
                None => {
                    unres_ev_map.insert(row.callee_name.clone(), (1, row.source_symbol.clone()));
                }
            }
        }

        if row.kind == UnresolvedKind::Call {
            if let Resolution::Unresolved { ref reason } = *row.resolution {
                if reason == "implicit receiver method is overridden by an indexed subtype" {
                    if let Some(short_caller) = row.source_symbol.rsplit("::").next() {
                        if let Some((type_name, _)) = short_caller.rsplit_once('.') {
                            called_set.insert((
                                row.source_file.clone(),
                                format!("{type_name}.{}", row.callee_name),
                            ));
                            called_set.insert((row.source_file.clone(), row.callee_name.clone()));
                            implicit_override_set.insert((
                                row.source_file.clone(),
                                format!("{type_name}.{}", row.callee_name),
                            ));
                            implicit_override_set
                                .insert((row.source_file.clone(), row.callee_name.clone()));
                        }
                    }
                }
            }
        }
    }

    let ambiguous_evidence: Vec<AmbiguousSiteEvidence> = amb_ev_map
        .into_iter()
        .map(
            |((target_file, target_symbol), (sites, first_enclosing, first_member))| {
                let first_byte = site_byte(ext, &first_enclosing, &first_member);
                AmbiguousSiteEvidence {
                    target_file,
                    target_symbol,
                    sites,
                    first_enclosing,
                    first_member,
                    first_byte,
                }
            },
        )
        .collect();

    let unresolved_evidence: Vec<UnresolvedSiteEvidence> = unres_ev_map
        .into_iter()
        .map(|(callee_name, (sites, first_enclosing))| {
            let first_byte = site_byte(ext, &first_enclosing, &callee_name);
            UnresolvedSiteEvidence {
                callee_name,
                sites,
                first_enclosing,
                first_byte,
            }
        })
        .collect();

    let mut ambiguous_targets: Vec<(String, String)> = ambiguous_set.into_iter().collect();
    ambiguous_targets.sort();

    FileAnalysisContribution {
        file_path: ext.file_path.clone(),
        analysis_extraction: strip_extraction_for_analysis(ext),
        symbol_count: ext.symbols.len(),
        edge_count: file_edges.len(),
        unresolved_count: file_unresolved.len(),
        signed_symbols,
        unsigned_symbols,
        reported_language: reported_lang,
        is_vendored: vendored,
        is_grammar_read: grammar_read,
        resolved_sites,
        unresolved_sites,
        explained_sites,
        taxonomy,
        cross_file_edges,
        extra_target_files,
        wiring_target_files: wiring_targets.into_iter().collect(),
        called_targets: called_set.into_iter().collect(),
        ambiguous_targets,
        dispatch_targets: dispatch_set.into_iter().collect(),
        non_dispatch_ambiguous_targets: non_dispatch_ambiguous_set.into_iter().collect(),
        supertypes,
        unresolved_namesake_names: namesake_set.into_iter().collect(),
        reaching_edges,
        peel_edges,
        implicit_override_targets: implicit_override_set.into_iter().collect(),
        qualifying_targets: qualifying_set.into_iter().collect(),
        ambiguous_evidence,
        unresolved_evidence,
    }
}

/// Partition `resolution` by `source_file` in one linear pass and build a
/// [`FileAnalysisContribution`] for each extraction in `extractions`.
pub fn build_contributions_from_resolution(
    extractions: &[Extraction],
    resolution: &ResolutionResult,
) -> Vec<FileAnalysisContribution> {
    let mut edges_by_file: HashMap<&str, Vec<&ResolvedEdge>> =
        HashMap::with_capacity(extractions.len());
    for edge in &resolution.edges {
        edges_by_file
            .entry(edge.source_file.as_str())
            .or_default()
            .push(edge);
    }
    let mut unresolved_by_file: HashMap<&str, Vec<&UnresolvedReference>> =
        HashMap::with_capacity(extractions.len());
    for row in &resolution.unresolved {
        unresolved_by_file
            .entry(row.source_file.as_str())
            .or_default()
            .push(row);
    }

    extractions
        .iter()
        .map(|ext| {
            let file_edges = edges_by_file
                .get(ext.file_path.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let file_unresolved = unresolved_by_file
                .get(ext.file_path.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            build_file_contribution(ext, file_edges, file_unresolved)
        })
        .collect()
}

/// Combine per-file contributions (sorted by `file_path` for deterministic
/// ordering) into the global [`AnalysisSummary`], matching
/// [`crate::analyze_with_discovery`] byte-for-byte.
pub fn analyze_from_contributions(
    contributions: &[FileAnalysisContribution],
    discovery: DiscoveryCoverage,
    budget_reason: Option<String>,
) -> AnalysisSummary {
    analyze_from_contributions_with_packages(contributions, discovery, budget_reason, None)
}

/// Combine per-file contributions with optional normalized package boundaries
/// into the global [`AnalysisSummary`], matching [`crate::analyze_with_packages`]
/// byte-for-byte.
pub fn analyze_from_contributions_with_packages(
    contributions: &[FileAnalysisContribution],
    discovery: DiscoveryCoverage,
    budget_reason: Option<String>,
    packages: Option<&devmap_extract::PackageManifestSet>,
) -> AnalysisSummary {
    const CONTRACT_EDGE_WEIGHT: f64 = 0.25;
    let is_contract_node =
        |path: &str| path.starts_with(devmap_resolve::resolver::CONTRACT_NODE_PREFIX);

    let discovery_refused_files = discovery.refused_files();
    let over_limit_files = discovery.over_limit_files();

    // Ensure deterministic file_path order so `dead_symbols` and `dead_clusters`
    // match a sorted `extractions` / R4-sorted `resolution.edges` pass.
    let mut order: Vec<usize> = (0..contributions.len()).collect();
    order.sort_by(|&a, &b| contributions[a].file_path.cmp(&contributions[b].file_path));
    let ordered: Vec<&FileAnalysisContribution> =
        order.iter().map(|&idx| &contributions[idx]).collect();

    let mut total_symbols = 0usize;
    let mut total_edges = 0usize;
    let mut unresolved_calls = 0usize;
    let mut clone_cov = CloneCoverage::default();

    let mut community_names: BTreeSet<String> = BTreeSet::new();
    let mut community_weights: BTreeMap<(String, String), f64> = BTreeMap::new();
    let mut community_inbound_callers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let mut called_symbols: HashSet<(String, String)> = HashSet::new();
    let mut ambiguous_symbols: HashSet<(String, String)> = HashSet::new();
    let mut dispatch_all: HashSet<(String, String)> = HashSet::new();
    let mut non_dispatch_ambiguous: HashSet<(String, String)> = HashSet::new();
    let mut supertypes: HashMap<(&str, &str), Vec<(&str, &str)>> = HashMap::new();
    let mut unresolved_names: BTreeSet<String> = BTreeSet::new();
    let mut reaching_edges: Vec<(&str, &str)> = Vec::new();
    let mut peel_edges: Vec<(&str, &str, &str)> = Vec::new();
    let mut implicit_override_targets: HashSet<(String, String)> = HashSet::new();
    let mut qualifying_targets: BTreeSet<&str> = BTreeSet::new();

    let mut extractions: Vec<Extraction> = Vec::with_capacity(ordered.len());

    for c in &ordered {
        total_symbols += c.symbol_count;
        total_edges += c.edge_count;
        unresolved_calls += c.unresolved_count;
        clone_cov.signed_symbols += c.signed_symbols;
        clone_cov.unsigned_symbols += c.unsigned_symbols;

        let src_is_test = devmap_extract::languages::is_test_path(&c.file_path);
        if !src_is_test {
            community_names.insert(c.file_path.clone());
            for target in &c.extra_target_files {
                if !devmap_extract::languages::is_test_path(target)
                    && !(c.file_path == *target && is_contract_node(&c.file_path))
                {
                    community_names.insert(target.clone());
                }
            }
            for (target, &count) in &c.cross_file_edges {
                if c.file_path == *target || devmap_extract::languages::is_test_path(target) {
                    continue;
                }
                community_names.insert(target.clone());
                community_inbound_callers
                    .entry(target.clone())
                    .or_default()
                    .insert(c.file_path.clone());
                let key = if c.file_path < *target {
                    (c.file_path.clone(), target.clone())
                } else {
                    (target.clone(), c.file_path.clone())
                };
                if is_contract_node(&c.file_path) || is_contract_node(target) {
                    let entry = community_weights.entry(key).or_insert(0.0);
                    *entry = (*entry + CONTRACT_EDGE_WEIGHT).min(CONTRACT_EDGE_WEIGHT);
                } else {
                    *community_weights.entry(key).or_insert(0.0) += f64::from(count);
                }
            }
        }

        called_symbols.extend(c.called_targets.iter().cloned());
        ambiguous_symbols.extend(c.ambiguous_targets.iter().cloned());
        dispatch_all.extend(c.dispatch_targets.iter().cloned());
        non_dispatch_ambiguous.extend(c.non_dispatch_ambiguous_targets.iter().cloned());
        for ((sf, decl), (tf, sup)) in &c.supertypes {
            supertypes
                .entry((sf.as_str(), decl.as_str()))
                .or_default()
                .push((tf.as_str(), sup.as_str()));
        }
        unresolved_names.extend(c.unresolved_namesake_names.iter().cloned());
        for (src, tgt) in &c.reaching_edges {
            reaching_edges.push((src.as_str(), tgt.as_str()));
        }
        for (src, tf, tgt) in &c.peel_edges {
            peel_edges.push((src.as_str(), tf.as_str(), tgt.as_str()));
        }
        implicit_override_targets.extend(c.implicit_override_targets.iter().cloned());
        for q in &c.qualifying_targets {
            qualifying_targets.insert(q.as_str());
        }

        extractions.push(c.analysis_extraction.clone());
    }

    dispatch_all.retain(|key| !non_dispatch_ambiguous.contains(key));

    let summary = MergedGraphSummary {
        called_symbols,
        ambiguous_symbols,
        dispatch_only: dispatch_all,
        supertypes,
        unresolved_names,
        reaching_edges,
        peel_edges,
        implicit_override_targets,
        qualifying_targets,
        contributions,
    };

    let liveness = analyze_liveness_from_summary(&extractions, &summary, discovery);
    let dead_symbols = liveness.reports;
    let detection = detect_communities_from_weights(
        community_names,
        community_weights,
        community_inbound_callers,
        packages,
    );
    let resolution_rate = resolution_rate_from_contributions(&ordered);

    let corpus_wide = detection.degraded.is_some() || budget_reason.is_some();
    let status = match combine_reasons(
        combine_reasons(
            detection.degraded.clone(),
            liveness.coverage.degraded_reason(),
        ),
        budget_reason,
    ) {
        None => AnalysisStatus::Ok,
        Some(reason) => AnalysisStatus::Partial { reason },
    };
    let partial_causes = matches!(status, AnalysisStatus::Partial { .. }).then(|| PartialCauses {
        parse_failed: liveness.coverage.parse_failed_files,
        pattern_recovered: liveness.coverage.pattern_recovered_files,
        call_blind: liveness.coverage.call_blind_files,
        over_limit: liveness.coverage.over_limit_files,
        partial_charged: liveness.coverage.partial_parse_files,
        discovery_refused: discovery_refused_files,
        corpus_wide,
    });

    let dead_clusters = {
        let mut scan = dead_clusters_from_summary(
            &extractions,
            &summary,
            &liveness.exempt_names,
            &liveness.unresolved_names,
            &liveness.peeled_dead_names,
        );
        let degraded = !liveness.coverage.is_complete();
        for cluster in &mut scan.clusters {
            cluster.confidence = liveness
                .coverage
                .cap_cluster(cluster.confidence, cluster.size);
            if degraded {
                cluster.reason.push_str(
                    " — but call extraction did not cover every file, and one \
                     missed call edge into this component makes the whole \
                     finding wrong",
                );
            }
        }
        scan
    };

    let unwired = Some(crate::unwired::unwired_candidates_from_file_edges(
        &extractions,
        ordered.iter().flat_map(|c| {
            c.wiring_target_files
                .iter()
                .map(move |target| (c.file_path.as_str(), target.as_str()))
        }),
    ));

    AnalysisSummary {
        total_files: ordered.len(),
        total_symbols,
        total_edges,
        dead_symbols,
        communities: detection.communities,
        status,
        partial_causes,
        unresolved_calls,
        clone_coverage: clone_cov,
        discovery_refused_files,
        over_limit_files,
        resolution_rate,
        dead_clusters,
        unwired,
    }
}

/// Whether `engine` is a parse failure for build JSON diagnostics.
pub fn contribution_parse_failure_reason(c: &FileAnalysisContribution) -> Option<String> {
    match &c.analysis_extraction.parse_outcome {
        devmap_extract::model::ParseOutcome::Failed { reason } => Some(reason.clone()),
        _ => None,
    }
}

/// Whether `engine` is grammar-read (helper re-export).
pub fn is_grammar_engine(engine: &ExtractionEngine) -> bool {
    matches!(
        engine,
        ExtractionEngine::TreeSitter { .. } | ExtractionEngine::Notebook { .. }
    )
}
