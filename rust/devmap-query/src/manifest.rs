use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts::{file_area, write_consumer_artifact};
use crate::model::*;
use devmap_analyze::model::*;
use devmap_analyze::{
    extraction_gaps, ranked_communities, select_subsystem_communities, CommunitySelection,
    ExtractionGap,
};
use devmap_extract::model::*;
use devmap_resolve::model::ResolvedEdge;
use serde_json::{json, Value};

pub(crate) const CONSUMER_MAP_ENGINE: &str = "devmap-rust";
const DEAD_CANDIDATE_CAP: usize = 200;
/// Unwired candidates share the dead-symbol cap: both are debt lists read by an
/// agent for orientation, both are budget-bearing, and a second constant would
/// only let the two drift. The true total travels beside the list in
/// `liveness_meta.unwired`, so the cap costs no information.
pub(crate) const UNWIRED_CANDIDATE_CAP: usize = DEAD_CANDIDATE_CAP;
const DEPENDENTS_CAP: usize = 1_024;
/// Entry roots the lean manifest carries before the token budget bites.
const ENTRY_ROOT_CAP: usize = 20;
/// Subsystems the lean manifest carries.
const SUBSYSTEM_CAP: usize = 20;
/// Subsystems the consumer manifest (`repo_map.json`) carries after
/// production-file ranking and duplicate/root-area backfill.
pub const CONSUMER_SUBSYSTEM_CAP: usize = devmap_analyze::SUBSYSTEM_AREA_CAP;
/// Important files the lean manifest carries.
const IMPORTANT_FILE_CAP: usize = 15;

pub fn generate_manifest(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: FreshnessInfo,
) -> (Manifest, String) {
    let mut manifest = lean_manifest(extractions, analysis, freshness);
    let max_json_bytes = Budget::MANIFEST as usize * 4;
    let mut json_str = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    while json_str.len() > max_json_bytes {
        if manifest.subsystems.pop().is_none()
            && manifest.entry_roots.pop().is_none()
            && manifest.important_files.pop().is_none()
        {
            break;
        }
        json_str = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    }
    (manifest, json_str)
}

/// T1-bounded JSON used by token-budget tests. Identical to `generate_manifest`.
pub fn generate_lean_manifest_json(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: FreshnessInfo,
) -> String {
    generate_manifest(extractions, analysis, freshness).1
}

/// Consumer-schema map: the keys Python `repo_map.json` readers already look
/// up (`files`, `dependents`, `dead_symbol_candidates`, `liveness_meta`, …).
/// Not token-budgeted — agents need the file list, not a 2k-token sketch.
///
/// `repo_root` is the tree this generation indexed, and it is what makes
/// `package_managers` and `test_commands` answerable: both are questions about
/// files the extraction pass never sees (lock files are not indexable source)
/// or about manifest *contents* rather than manifest declarations. The same
/// parameter `build_code_graph_value` already takes, for the same reason.
///
/// `None` is a real state, not a default: the store can fail to record a repo
/// root, and a caller that cannot name the tree gets `*_computed: false` with
/// the reason attached rather than an empty list that looks derived.
pub fn generate_manifest_with_edges(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: FreshnessInfo,
    edges: &[ResolvedEdge],
    repo_root: Option<&Path>,
) -> (Manifest, String) {
    generate_manifest_with_edges_and_inventory_cap(
        extractions,
        analysis,
        freshness,
        edges,
        repo_root,
        None,
    )
}

/// Like [`generate_manifest_with_edges`], optionally stamping
/// `meta.devmap_rust.inventory_capped_from` when a capped inventory produced
/// the freshness digests so downstream validators never mistake a partial
/// snapshot for fresh.
pub fn generate_manifest_with_edges_and_inventory_cap(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: FreshnessInfo,
    edges: &[ResolvedEdge],
    repo_root: Option<&Path>,
    inventory_capped_from: Option<usize>,
) -> (Manifest, String) {
    let (lean, _) = generate_manifest(extractions, analysis, freshness.clone());
    let inventory = match repo_root {
        Some(root) => crate::inventory::scan(root),
        None => crate::inventory::RepoInventory::unavailable(
            "no repository root was recorded for this generation, so the \
             manifests and lock files that name a package manager or a test \
             command were never read",
        ),
    };
    let json = consumer_manifest_json(
        extractions,
        analysis,
        &freshness,
        &lean,
        edges,
        &inventory,
        inventory_capped_from,
    );
    (lean, json)
}

/// Whether wiring evidence marks this file as an entry point.
///
/// One owner for the rule. `lean_manifest` truncates its answer to fit a token
/// budget and `code_graph.json` carries it uncapped, so having each derive
/// "what is an entry root" separately is how the two artifacts start
/// disagreeing about the same repository.
///
/// `ToolConfig` is here and `AmbientDeclaration` is not, though both are
/// file-level exemptions and both used to arrive as `TargetRoot`. An entry
/// root is where execution *starts* — `subsystem_map.is_entry_root` passes
/// this on to a reader as exactly that claim — and a `vite.config.ts` is such
/// a place while a `.d.ts` is a declaration the compiler consults and nothing
/// runs. The exemption each one earns is the same; the sentence they let a
/// consumer say is not.
pub(crate) fn is_entry_root(ext: &Extraction) -> bool {
    ext.wiring.iter().any(|w| {
        matches!(
            w.kind,
            WiringKind::ScriptEntry
                | WiringKind::FrameworkDecorator
                | WiringKind::TargetRoot
                | WiringKind::ToolConfig
        )
    })
}

/// Every entry-root file path, sorted and uncapped.
pub(crate) fn entry_root_paths(extractions: &[Extraction]) -> Vec<String> {
    let mut roots: Vec<String> = extractions
        .iter()
        .filter(|ext| is_entry_root(ext))
        .map(|ext| ext.file_path.clone())
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Where an important file sits in the ranking, or `None` if it is not one.
///
/// One owner for both halves of the rule, for the same reason `is_entry_root`
/// has one: the list is truncated and the truncation has to report a
/// *pre-truncation* total, so membership has to be applicable to the corpus a
/// second time. A copy of the `ends_with("PLAN.md")` chain beside the counter
/// is how the count and the list come to disagree about what they are counting,
/// and a separate predicate beside a separate ranking is how a file comes to be
/// in the list with no rank, or ranked and not in the list.
///
/// The list is cut at [`IMPORTANT_FILE_CAP`], so ordering it by path alone was
/// R7 inverted in the same shape `dead_symbol_candidates` was: fifteen
/// `docs/*_PLAN.md` files sort ahead of `package.json` and `pyproject.toml`
/// and take the whole cap, and the first thing an agent reads to orient itself
/// in a repository is fifteen plan documents and nothing that says what the
/// repository *is*. The four named manifests answer "what is this project and
/// how is it built"; the plan glob is unbounded and answers something narrower,
/// so the named ones rank first and the glob fills what is left.
fn important_file_rank(path: &str) -> Option<u8> {
    match path {
        "README.md" | "Cargo.toml" | "package.json" | "pyproject.toml" => Some(0),
        _ if path.ends_with("PLAN.md") => Some(1),
        _ => None,
    }
}

/// Every important file path, ranked and uncapped.
///
/// Ranked, then deduplicated by a total order — `(rank, path)` — so two builds
/// of one generation emit the same list in the same order (R4).
fn important_file_paths(extractions: &[Extraction]) -> Vec<String> {
    let mut files: Vec<(u8, String)> = extractions
        .iter()
        .filter_map(|ext| {
            important_file_rank(&ext.file_path).map(|rank| (rank, ext.file_path.clone()))
        })
        .collect();
    files.sort();
    files.dedup();
    files.into_iter().map(|(_, path)| path).collect()
}

fn lean_manifest(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: FreshnessInfo,
) -> Manifest {
    let mut subsystems = Vec::new();
    let mut entry_roots = Vec::new();
    let mut important_files = Vec::new();

    entry_roots.extend(entry_root_paths(extractions));
    important_files.extend(important_file_paths(extractions));

    entry_roots.truncate(ENTRY_ROOT_CAP);
    important_files.truncate(IMPORTANT_FILE_CAP);

    for selection in ranked_communities(&analysis.communities)
        .into_iter()
        .take(SUBSYSTEM_CAP)
    {
        subsystems.push(SubsystemEntry {
            name: selection.community.name.clone(),
            path: selection.representative_path,
            entry_points: selection.entry_points,
        });
    }

    Manifest {
        subsystems,
        entry_roots,
        important_files,
        freshness,
    }
}

/// Findings per Python `Confidence` tier.
///
/// Keyed through `code_graph.rs::confidence_label`, the one owner of the
/// numeric-to-tier mapping, so `repo_map.json` and `code_graph.json` can never
/// disagree about which tier a finding is in. Every tier is emitted, zero
/// included: an absent key would read as "not counted", and "no confident
/// findings" is a result worth stating.
fn confidence_histogram<'a>(
    reports: impl Iterator<Item = &'a DeadSymbolReport>,
) -> BTreeMap<&'static str, usize> {
    let mut counts: BTreeMap<&'static str, usize> =
        [("extracted", 0), ("inferred", 0), ("ambiguous", 0)]
            .into_iter()
            .collect();
    for report in reports {
        *counts
            .entry(crate::code_graph::confidence_label(report.confidence))
            .or_insert(0) += 1;
    }
    counts
}

fn consumer_manifest_json(
    extractions: &[Extraction],
    analysis: &AnalysisSummary,
    freshness: &FreshnessInfo,
    lean: &Manifest,
    edges: &[ResolvedEdge],
    inventory: &crate::inventory::RepoInventory,
    inventory_capped_from: Option<usize>,
) -> String {
    let mut languages: BTreeSet<String> = BTreeSet::new();
    // Frameworks, from the routes that prove them.
    //
    // This was the literal `[]` while `wiki.py:285` rendered a "## Frameworks"
    // section from it and `mcp/handlers/map.py:327` put it in the map envelope,
    // so both were permanently blank with nothing saying why.
    //
    // The evidence is the route extractor's own `framework` field: a framework
    // is named here because `frameworks.rs` matched its route syntax in this
    // repository's source, not because a filename or a dependency list looked
    // like it. That is a narrower claim than the Python writer's — it can only
    // see frameworks that declare routes — and it is a claim this producer can
    // actually support. A `BTreeSet` because the order has to be the same on
    // two renderings of one generation (R4).
    let mut frameworks: BTreeSet<String> = BTreeSet::new();
    let mut files = Vec::new();
    for ext in extractions {
        let lang = if ext.language == "c" {
            devmap_extract::model::code_language_of(&ext.language, &ext.engine)
        } else {
            ext.language.as_str()
        };
        if !lang.is_empty() && lang != "unknown" {
            languages.insert(lang.to_string());
        }
        for route in &ext.routes {
            if !route.framework.is_empty() {
                frameworks.insert(route.framework.clone());
            }
        }
        // No `summary` key. It was emitted as a constant `""` on every one of
        // these entries — 1,306 of them on this repository — and nothing reads
        // it: not the Python consumers, not the agent guides, not the visualizer
        // (which reads `summary` off *subsystems*, a different structure that
        // keeps its own). A field that always holds the same empty value is
        // bytes in a file agents are told to open, and nothing else.
        files.push(json!({
            "path": ext.file_path,
            "area": file_area(&ext.file_path),
            "kind": file_kind(&ext.file_path, lang),
            "language": lang,
        }));
    }
    files.sort_by(|left, right| {
        left["path"]
            .as_str()
            .unwrap_or("")
            .cmp(right["path"].as_str().unwrap_or(""))
    });

    let (dependents, dependents_total) = build_dependents(edges);
    // R7: rank, then truncate. This took the first `DEAD_CANDIDATE_CAP` in
    // `analyze()`'s extraction order, which is file order — so 250 findings at
    // 0.4 declared before 5 at 0.9 filled the list and every confident one fell
    // off the end. The counts were honest (`{shown: 200, total: 255,
    // truncated: true}`); the cut was not, and a consumer told to prefer the
    // `extracted` tier saw none of it.
    //
    // Sorted by confidence descending, then by the identity itself so two
    // builds of one generation are byte-identical. `latest_dead_symbols` in the
    // store already sorts `is_exempt, confidence DESC, …`; this is that rule
    // applied to the path that reads the analysis blob instead.
    let mut ranked: Vec<&_> = analysis
        .dead_symbols
        .iter()
        .filter(|report| !report.is_exempt)
        .collect();
    ranked.sort_by(|left, right| {
        confidence_millis(right.confidence)
            .cmp(&confidence_millis(left.confidence))
            .then_with(|| left.file_path.cmp(&right.file_path))
            .then_with(|| left.symbol_name.cmp(&right.symbol_name))
    });
    let dead_symbol_total = ranked.len();
    let dead_by_confidence_total = confidence_histogram(ranked.iter().copied());
    let dead_symbol_candidates: Vec<String> = ranked
        .iter()
        .take(DEAD_CANDIDATE_CAP)
        .map(|report| format!("{}::{}", report.file_path, report.symbol_name))
        .collect();
    let dead_by_confidence_shown =
        confidence_histogram(ranked.iter().copied().take(DEAD_CANDIDATE_CAP));

    // A subsystem `area` must be a real directory prefix, not a cluster label.
    //
    // `files[].area` is the file's parent directory (`file_area`) while this
    // used `entry.name`, which clustering generates as `community-1`. The two
    // never joined: `subsystem_map.area_for_path` matches an area against a
    // path, so every lookup silently found nothing, and the artifact contract
    // ("some file lives under this area") was violated for every entry.
    //
    // Derived from the subsystem's own representative file so both fields come
    // from one rule. An area with no file under it is dropped rather than
    // emitted empty — a subsystem nothing belongs to is not a subsystem, and
    // emitting it would keep the join broken while looking populated.
    let file_paths: BTreeSet<&str> = extractions
        .iter()
        .map(|ext| ext.file_path.as_str())
        .collect();
    // One rule with the architecture pass (`select_subsystem_communities`),
    // so every area kept here has an architecture record.
    let (kept, subsystems_dropped_no_area): (Vec<CommunitySelection<'_>>, usize) =
        select_subsystem_communities(&file_paths, &analysis.communities);
    // The areas a consumer can resolve a path to, longest first — the order
    // `subsystem_map.area_for_path` matches in, so adjacency is computed in the
    // vocabulary the lookup will use rather than in a second one beside it.
    let mut lookup_areas: Vec<String> = kept
        .iter()
        .map(|selection| selection.area.clone())
        .collect();
    lookup_areas.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    let AreaCoupling {
        adjacency,
        handoffs,
        contract_handoffs,
        unresolved_endpoints,
    } = area_adjacency(&lookup_areas, &file_paths, edges);
    let mut neighbors_shown = 0usize;
    let mut neighbors_total = 0usize;
    let mut handoff_paths_shown = 0usize;
    let mut handoff_paths_total = 0usize;
    let mut role_files_shown = 0usize;
    let mut role_files_total = 0usize;
    let computed_arch;
    let arch: &devmap_analyze::ArchitectureSummary = if analysis.architecture.computed {
        &analysis.architecture
    } else {
        computed_arch =
            devmap_analyze::analyze_architecture(extractions, edges, &analysis.communities);
        &computed_arch
    };
    let extractions_by_path: BTreeMap<&str, &Extraction> = extractions
        .iter()
        .map(|ext| (ext.file_path.as_str(), ext))
        .collect();
    let subsystems: Vec<Value> = kept
        .iter()
        .map(|selection| {
            let area = &selection.area;
            let coupled = adjacency.get(area);
            let total = coupled.map_or(0, BTreeMap::len);
            // Ranked by how many coupling edges run between the two areas, then
            // by name so a tie is not decided by hash order (R4). Emitted in
            // rank order rather than alphabetically: membership is what the
            // policy gate asks, but a reader deciding which coupling matters
            // needs the strongest first, and the cap has to cut the weakest.
            let mut ranked: Vec<(&String, &usize)> =
                coupled.map(|map| map.iter().collect()).unwrap_or_default();
            ranked.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
            let names: Vec<&str> = ranked
                .iter()
                .take(SUBSYSTEM_NEIGHBOR_CAP)
                .map(|(name, _)| name.as_str())
                .collect();
            neighbors_shown += names.len();
            neighbors_total += total;
            // The same coupling at file granularity and with its direction
            // kept. `neighbors` answers "which areas is this one bound to";
            // `handoff_paths` answers "through which files does this one reach
            // them", which is what the generated agent guide's step 6 tells an
            // agent to follow. Ranked and tie-broken by the same rule, so the
            // strongest flow survives the cap and the order is not hash order.
            let crossings = handoffs.get(area);
            let contract_crossings = contract_handoffs.get(area);
            let handoff_total = crossings.map_or(0, BTreeMap::len);
            let mut ranked_handoffs: Vec<(&(&str, &str), &usize)> = crossings
                .map(|map| map.iter().collect())
                .unwrap_or_default();
            // Contract-mediated handoffs represent explicit cross-boundary
            // protocol/schema couplings (often across languages) whose edge
            // count is small (1 per shared contract) compared to intra-language
            // call volume. Prioritize them ahead of lower-level call pairs so
            // they survive `SUBSYSTEM_HANDOFF_CAP` while keeping deterministic
            // count + lexical tie-breaking.
            ranked_handoffs.sort_by(|left, right| {
                let left_contract = contract_crossings.is_some_and(|set| set.contains(left.0));
                let right_contract = contract_crossings.is_some_and(|set| set.contains(right.0));
                right_contract
                    .cmp(&left_contract)
                    .then_with(|| right.1.cmp(left.1))
                    .then_with(|| left.0.cmp(right.0))
            });
            let handoff_paths: Vec<String> = ranked_handoffs
                .iter()
                .take(SUBSYSTEM_HANDOFF_CAP)
                .map(|((source, target), _)| format!("{source} -> {target}"))
                .collect();
            handoff_paths_shown += handoff_paths.len();
            handoff_paths_total += handoff_total;
            // The subsystem's own files, in the map's sorted order so the
            // buckets are deterministic (R4). `kept` guarantees at least one,
            // so every subsystem gets a non-empty answer.
            let prefix = format!("{area}/");
            let area_files: Vec<&str> = file_paths
                .iter()
                .copied()
                .filter(|path| path.starts_with(&prefix))
                .collect();
            let (buckets, bucket_counts) = role_buckets(&area_files, arch, &extractions_by_path);
            role_files_shown += buckets.values().map(Vec::len).sum::<usize>();
            role_files_total += bucket_counts.values().sum::<usize>();
            let sub_arch = arch.subsystem(area);
            let mut entry = json!({
                "area": area,
                "summary": subsystem_summary(
                    area,
                    &area_files,
                    &bucket_counts,
                    extractions,
                    sub_arch,
                    inventory,
                ),
                "entry_points": selection.entry_points,
                "critical_files": [selection.representative_path],
                "neighbors": names,
                "handoff_paths": handoff_paths,
                "role_files": buckets,
                // The real per-role totals. Without these the capped sample
                // reads as an inventory: four names in `tests` says "this
                // subsystem has four tests" to every consumer that does not
                // know about the cap.
                "role_file_counts": bucket_counts,
            });
            // An area the architecture pass did not measure (a summary stored
            // under an older selection rule) carries no layer fields: reading
            // it as `isolated` with no dependencies would be a false claim.
            if let (Some(sub), Some(obj)) = (sub_arch, entry.as_object_mut()) {
                obj.insert("layer".into(), json!(sub.layer.as_str()));
                obj.insert("topological_depth".into(), json!(sub.topological_depth));
                obj.insert("in_cycle".into(), json!(sub.in_cycle));
                obj.insert("upstream".into(), json!(sub.upstream));
                obj.insert("downstream".into(), json!(sub.downstream));
                obj.insert("key_exports".into(), json!(sub.key_exports));
            }
            entry
        })
        .collect();
    // Two independent narrowings, reported as two numbers. `CONSUMER_SUBSYSTEM_CAP`
    // cuts the ranked communities after backfilling past root-only or unindexed
    // areas; `dropped_no_area` counts communities skipped for having no real
    // directory area while filling the cap.
    let subsystems_total = analysis.communities.len();
    let important_files_total = important_file_paths(extractions).len();

    let (graph_degraded, graph_degraded_reason) = match &analysis.status {
        AnalysisStatus::Ok => (false, String::new()),
        AnalysisStatus::Partial { reason } => (true, format!("partial: {reason}")),
        AnalysisStatus::Timeout { reason } => (true, format!("timeout: {reason}")),
    };
    let entry_root_total = entry_root_paths(extractions).len();
    // Mirrors `code_graph.json`: the marker is written only when the component
    // pass could not answer, so a populated list and a "never computed" note
    // are never both published.
    let unreachable_unreliable = analysis.dead_clusters.refused_oversized_graph
        || !matches!(analysis.status, AnalysisStatus::Ok);
    let unreachable_unavailable = if unreachable_unreliable {
        serde_json::json!({
            "unreachable_files": "the component pass could not answer \
                 reachability for this generation: it refused an oversized \
                 graph, or call coverage had a hole and one missing edge into \
                 a component invalidates the whole finding",
        })
    } else {
        serde_json::json!({})
    };

    let all_unwired = devmap_analyze::unwired_candidates(extractions, edges);
    let unwired_excluded = all_unwired.excluded_coverage_loss;
    let unwired_excluded_import_blind = all_unwired.excluded_import_blind;
    let unwired_excluded_not_code = all_unwired.excluded_not_code;
    let unwired_excluded_not_code_reasons: serde_json::Map<String, Value> = all_unwired
        .excluded_not_code_reasons
        .iter()
        .map(|(reason, count)| (reason.to_string(), json!(count)))
        .collect();
    let unwired_excluded_exempt = all_unwired.excluded_exempt;
    let unwired_excluded_directory_unit = all_unwired.excluded_directory_unit;
    let unwired_excluded_import_blind_files: Vec<String> = all_unwired
        .excluded_import_blind_paths
        .iter()
        .take(UNWIRED_CANDIDATE_CAP)
        .cloned()
        .collect();
    let unwired_total = all_unwired.paths.len();
    let unwired_shown: Vec<String> = all_unwired
        .paths
        .into_iter()
        .take(UNWIRED_CANDIDATE_CAP)
        .collect();
    let mut import_blind_files: Vec<String> = extraction_gaps(extractions)
        .into_iter()
        .filter(|entry| entry.gap == ExtractionGap::ImportBlind)
        .map(|entry| entry.path)
        .collect();
    import_blind_files.sort();
    import_blind_files.dedup();
    let import_blind_total = import_blind_files.len();
    import_blind_files.truncate(UNWIRED_CANDIDATE_CAP);
    let import_blind_shown = import_blind_files.len();
    let import_blind_truncated = import_blind_total > import_blind_shown;
    let mut payload = json!({
        "languages": languages.into_iter().collect::<Vec<_>>(),
        // Computed. See the derivation above, and `frameworks_computed` in
        // `meta` for the claim that goes with it: an empty list here means this
        // repository declares no routes any matcher recognises, not that
        // nothing looked.
        "frameworks": frameworks.into_iter().collect::<Vec<_>>(),
        // Computed from the repository inventory, which is the thing this
        // function was previously not handed. The old note was right about the
        // *extractions* — a `.lock` file matches no language spec, so
        // `is_indexable_source` excludes it and it never becomes an
        // `Extraction`, and a test command needs manifest contents rather than
        // manifest declarations — and wrong about the kernel: the repository
        // root is available here now, and `inventory::scan` reads both under a
        // depth cap, a directory cap and a per-file size cap.
        //
        // `tests/unit/test_cli_commands.py:91`'s rule survives the port: a bare
        // `pyproject.toml` is not evidence of uv, only `uv.lock` is. See
        // `inventory::package_managers` for the whole ported table.
        "package_managers": inventory.package_managers,
        "test_commands": inventory.test_commands,
        "important_files": lean.important_files,
        "files": files,
        "subsystems": subsystems,
        "dependents": dependents,
        "dependents_total": dependents_total,
        // Caller-supplied when available, empty otherwise — the same rule the
        // code graph applies, from the same `FreshnessInfo`, so the two
        // artifacts cannot disagree about how fresh they are.
        "generated_head": freshness.generated_head(),
        "indexed_hash": freshness.stamped.indexed_hash.clone().unwrap_or_default(),
        "content_fingerprint": freshness
            .stamped
            .content_fingerprint
            .clone()
            .unwrap_or_default(),
        // Derived from the same `AnalysisSummary` `code_graph.json` renders as
        // `analysis_status`, because the two artifacts of one build must not
        // disagree about whether the graph settled. These were literals, and
        // `RepoMapper.map_is_stale`'s fail-closed branch
        // (`if bool(repo_map.get("graph_degraded")): return True`) could
        // therefore never fire: a map built from a partition that never
        // converged was accepted as healthy by `--if-stale`, `watch` and
        // `verify`.
        "graph_degraded": graph_degraded,
        "graph_degraded_reason": graph_degraded_reason,
        "entry_roots": lean.entry_roots,
        // Computed, not asserted empty. `code_graph.json` has always derived
        // this from the same `extractions` and `edges` this function already
        // receives; emitting `[]` here made the two artifacts contradict each
        // other, and read to a consumer as "nothing is unwired".
        "unwired_candidates": unwired_shown,
        // Files whose language has no import extractor in this build.
        //
        // `unwired_candidates` excludes them — they cannot answer "does
        // anything import this" — and used to publish only a count. A count
        // of 61 with an empty candidate list is how "we did not look" came
        // to read as "nothing is unwired". The paths are the work list.
        "import_blind_files": import_blind_files,
        // Source files discovery skipped for exceeding the size limit, with
        // their sizes: whatever they declared or called is in none of the
        // lists above. `null` when the generation did not record a walk —
        // "not measured", which an empty list would misstate.
        "over_limit_files": analysis.over_limit_files.as_ref().map(|files| json!({
            "count": files.len(),
            "files": files,
        })),
        // Computed since W1.1, from the strongly-connected-component pass
        // rather than from a BFS out of the entry roots. The distinction is the
        // whole reason this key could be filled in at all: a static BFS is
        // genuinely noisy for routers, dynamic imports and JSX — which is what
        // `liveness_unreachable_unreliable` was warning about — while this is
        // the much narrower claim that every symbol the file declares sits in a
        // component nothing outside reaches, over deterministic edges only,
        // with everything exported or wired already exempt.
        "unreachable_files": analysis.dead_clusters.unreachable_files,
        "dead_symbol_candidates": dead_symbol_candidates,
        // The W2.1 figure, published where a consumer that already reads this
        // artifact can fence it. It was emitted only by `build --json`, which
        // the liveness ratchet does not run — so the metric built to be the
        // earliest signal that extraction regressed was unreachable from the
        // only check that would have ratcheted it.
        //
        // Here rather than on `status` because this payload and the lists above
        // are written from one `analysis`, in one generation. A consumer that
        // read the rate from a second command could pair a rate from one
        // generation with candidate lists from another and call the difference
        // a regression.
        "resolution_rate": analysis.resolution_rate,
        // No longer unconditional. It now means what its name says: the
        // reachability answer cannot be trusted, because the component pass
        // refused an oversized graph or because call coverage had a hole in it
        // and a missing edge into a component invalidates the whole finding.
        //
        // Four Python consumers suppress this key whenever the flag is set, so
        // leaving it hardcoded `true` while filling the key would have been the
        // worst of the three states: computed, published, and ignored.
        "liveness_unreachable_unreliable": analysis.dead_clusters.refused_oversized_graph
            || !matches!(analysis.status, AnalysisStatus::Ok),
        // One finding per abandoned cycle. Reported beside the single-symbol
        // list rather than inside it: a 40-symbol dead subsystem is one thing a
        // reader acts on, and forty entries would push real single-symbol
        // findings past the cap.
        //
        // `null` when the component pass refused an oversized graph. The flag
        // above says the *reachability* answer is untrustworthy; this key used
        // to publish the refusal's empty `clusters` as a computed result beside
        // it, which is the same fact stated two ways with opposite meanings.
        "dead_clusters": analysis.dead_clusters.reported_clusters(),
        "dead_clusters_truncated": analysis.dead_clusters.truncated_clusters,
        "dead_clusters_incomplete": analysis.dead_clusters.incomplete_reason(),
        "liveness_meta": {
            "engine": CONSUMER_MAP_ENGINE,
            "dead_symbol": {
                "shown": dead_symbol_candidates.len(),
                "total": dead_symbol_total,
                "truncated": dead_symbol_total > dead_symbol_candidates.len(),
                // Retained under its original name for readers that predate
                // the shown/total split; it has always meant the true total.
                "count": dead_symbol_total,
                // The tier the flat `dead_symbol_candidates` strings cannot
                // carry, kept as a per-tier census over both populations
                // rather than by reshaping the list: `RepoMap` declares
                // `dead_symbol_candidates: List[str]`
                // (`repo_mapper.py:134`), and six `model_validate` call sites
                // would raise on objects, taking the whole map with them.
                //
                // Two histograms, not one, because the pair is what proves the
                // truncation ranked before it cut: equal `extracted` counts
                // mean no confident finding fell off the end. `CLAUDE.md`
                // tells agents to act on `extracted` and treat `inferred` as
                // unconfirmed, so that is the number they need.
                "by_confidence": {
                    "shown": dead_by_confidence_shown,
                    "total": dead_by_confidence_total,
                },
            },
            // `entry_roots` is capped at ENTRY_ROOT_CAP to hold the token
            // budget, so `count` — which was the post-truncation length —
            // reported the cap as the total. `is_entry_root` in
            // `subsystem_map.py` reads the capped list, so every genuine entry
            // root sorting after the cap was answered `false`; `truncated`
            // is what lets a consumer tell that answer is not knowable here.
            "entry_roots": {
                "shown": lean.entry_roots.len(),
                "total": entry_root_total,
                "truncated": entry_root_total > lean.entry_roots.len(),
            },
            // The two peers `entry_roots` was disclosed without. Both lists are
            // cut — `subsystems` at `SUBSYSTEM_CAP`, `important_files` at
            // `IMPORTANT_FILE_CAP`, and both again by `generate_manifest`
            // popping entries to hold the byte budget — and until now the only
            // keys that mentioned either were the lists themselves. An agent is
            // told to navigate this repository by `subsystems`; a repository
            // with 400 of them and one with 20 handed it the same artifact.
            //
            // `shown` counts what was emitted, not what the cap admitted, so it
            // stays true through every later drop.
            "subsystems": {
                "shown": subsystems.len(),
                "total": subsystems_total,
                "truncated": subsystems_total > subsystems.len(),
                "dropped_no_area": subsystems_dropped_no_area,
                // The shown/total pair for the capped neighbour lists. The
                // *provenance* — whether this producer computes the field at
                // all — is one key and lives in `meta.devmap_rust` below,
                // where `code_graph.json` already keeps a producer's account of
                // its own run and where `subsystem_map.neighbors_established`
                // reads it. Two copies of one boolean in one artifact is the
                // shape that drifts.
                "neighbors_shown": neighbors_shown,
                "neighbors_total": neighbors_total,
                "neighbors_truncated": neighbors_total > neighbors_shown,
                // The same pair for the capped handoff lists, which come out of
                // the same sweep. Counted separately from the neighbour pair
                // because they cap different populations: an area with two
                // neighbours can reach them through fifty file pairs, so
                // `neighbors_truncated: false` says nothing about whether the
                // handoff lists are whole.
                "handoff_paths_shown": handoff_paths_shown,
                "handoff_paths_total": handoff_paths_total,
                "handoff_paths_truncated": handoff_paths_total > handoff_paths_shown,
                // And for the role buckets, which are capped per role rather
                // than per subsystem. `role_file_counts` on each subsystem says
                // which role was cut; this pair says how much was cut overall,
                // so a reader can tell "these are samples" without walking
                // every subsystem to work it out.
                "role_files_shown": role_files_shown,
                "role_files_total": role_files_total,
                "role_files_truncated": role_files_total > role_files_shown,
                // Coupling edges whose endpoint named nothing this generation
                // indexed, so no area could be assigned to it. Zero on every
                // corpus measured; carried because "no neighbours" and "some
                // couplings could not be placed" are different answers. One
                // sweep feeds both fields, so this counts the rejects for both.
                "neighbors_endpoints_unresolved": unresolved_endpoints,
            },
            "important_files": {
                "shown": lean.important_files.len(),
                "total": important_files_total,
                "truncated": important_files_total > lean.important_files.len(),
            },
            "unwired": {
                "shown": unwired_shown.len(),
                "total": unwired_total,
                "truncated": unwired_total > unwired_shown.len(),
                // `total` counts the population the filter left behind, so on
                // its own it is an honest number over a quietly narrowed set.
                // A file whose imports were never extracted cannot answer
                // "does anything import it", so it is excluded — and how many
                // were excluded travels with the count that would otherwise
                // read as the whole story.
                "excluded_coverage_loss": unwired_excluded,
                // A file whose language has no import extractor was never a
                // candidate to begin with. Published so a caller reading an
                // empty `unwired_candidates` list can tell "nothing is unwired"
                // from "we cannot see imports in this language at all".
                "excluded_import_blind": unwired_excluded_import_blind,
                "excluded_import_blind_files": unwired_excluded_import_blind_files,
                // Files that were never in the population at all — prose, data,
                // configuration, lockfiles, environment files — and files that
                // are code something outside the import graph reaches: an entry
                // root, a test, a fixture, a package marker, a tool config.
                //
                // Both were excluded before this key existed and neither was
                // counted, so an empty `unwired_candidates` could not be told
                // from a filter that had swallowed the repository. Additive:
                // every counter above keeps its meaning, and GitPulse's
                // `RepoMapUnwiredMeta` reads the new pair as optional.
                "excluded_not_code": unwired_excluded_not_code,
                // A bare count cannot tell "this repository is mostly
                // documentation" from "a lockfile is being parsed as code", and
                // those have different remedies.
                "excluded_not_code_reasons": unwired_excluded_not_code_reasons,
                "excluded_exempt": unwired_excluded_exempt,
                // A sub-count of `excluded_exempt`, not a peer of it. Kept
                // apart because no re-index can ever turn a `.tf` file into an
                // answerable question: the unit of use is its directory.
                "excluded_directory_unit": unwired_excluded_directory_unit,
            },
            "import_blind": {
                "shown": import_blind_shown,
                "total": import_blind_total,
                "truncated": import_blind_truncated,
            },
            "unavailable": unreachable_unavailable,
        },
        "map_engine": CONSUMER_MAP_ENGINE,
        "freshness": freshness,
        // This producer's account of its own run, under the key
        // `code_graph.json` already uses for the same purpose.
        //
        // `neighbors_computed` is the distinction `backend/go_orchestrator/repomap`
        // could not make and gave up on the field over: an empty
        // `subsystems[].neighbors` is what a repository with no coupling
        // produces *and* what a producer that stubs the field produces, and its
        // package doc says a consumer "cannot tell 'this repository has no
        // adjacent subsystems' from 'this producer does not compute the
        // field'". `subsystem_map.neighbors_established` reads exactly this
        // key; the counts that go with it are in
        // `liveness_meta.subsystems.neighbors_*`.
        // `handoff_paths_computed` is the same claim for the same reason, kept
        // as its own key rather than folded into the one above: the two fields
        // could be derived in different passes of this file's history, and a
        // single "subsystems_computed" boolean would let a reader vouch for a
        // field nothing had computed yet. `subsystem_map.handoff_paths_established`
        // reads exactly this key; its counts are in
        // `liveness_meta.subsystems.handoff_paths_*`.
        "meta": {
            "devmap_rust": {
                "neighbors_computed": true,
                "handoff_paths_computed": true,
                // `role_files` was `{}` for every subsystem and `files[].kind`
                // was the constant `"code"`, so both carried the same defect:
                // a consumer could not tell an answer from an unimplemented
                // field. One key each, for the same reason the two above are
                // separate — they were derived in different passes, and a
                // single boolean would let a reader vouch for a field nothing
                // had computed yet.
                "role_files_computed": true,
                "file_kinds_computed": true,
                // The eight fields that shipped in every response at the same
                // constant value with nothing saying whether anyone had looked.
                // One key each, on the rule established above: a single
                // "extras_computed" boolean would let a reader vouch for seven
                // fields on the evidence of one.
                //
                // `true` means this producer derived the value and an empty
                // result is the answer. `false` means it emitted a constant —
                // the field is still there because its readers index it
                // directly, but nothing computed it.
                "frameworks_computed": true,
                "subsystem_summaries_computed": true,
                "architecture_computed": true,
                // Both read from the repository inventory rather than from the
                // extractions. `true` here means the walk ran and the lists
                // above are its answer, empty or not; `false` means no
                // repository root reached this writer and
                // `inventory_unavailable_reason` says so.
                "package_managers_computed": inventory.computed,
                "test_commands_computed": inventory.computed,
                // What the inventory could not read, never silently dropped: a
                // manifest past the size cap is named here, and its *contents*
                // therefore contributed no command even though its existence
                // still contributed a manager.
                "inventory_refused_oversize": inventory.refused_oversize,
                // The other half of the same promise: a manifest that existed
                // and could not be read at all — permissions, encoding, a file
                // that stopped being one — with the reason. Its *existence*
                // still contributed a package manager above, so without this a
                // reader sees npm and no scripts, which is what a `package.json`
                // with an empty `scripts` block also produces.
                "inventory_unreadable": inventory.unreadable,
                // Whether a walk bound stopped the search before the tree ran
                // out. `true` makes both lists a lower bound rather than the
                // repository's full set.
                "inventory_walk_truncated": inventory.walk_truncated,
            "inventory_complete": inventory.is_complete(),
            "inventory_source": inventory.source,
            "inventory_entries_examined": inventory.entries_examined,
            "inventory_files_total": inventory.files_total,
            "inventory_unreadable_count": inventory.unreadable_count,
                "inventory_directories_visited": inventory.directories_visited,
                "inventory_unavailable_reason": inventory.unavailable_reason,
                // Paths of files this build cannot see imports for. `true`
                // means the list above is the answer, empty or not.
                "import_blind_files_computed": true,
            },
        },
    });
    if let Some(capped_from) = inventory_capped_from {
        if let Some(rust_meta) = payload
            .pointer_mut("/meta/devmap_rust")
            .and_then(serde_json::Value::as_object_mut)
        {
            rust_meta.insert("inventory_capped_from".to_string(), json!(capped_from));
        }
    }
    // Compact, not pretty. This artifact is not read by a person: it is the
    // file the agent guides instruct an agent to open before searching, and on
    // this repository indentation and newlines were 22% of it — 23,000 tokens
    // of whitespace in a 105,000-token file.
    //
    // It is not, however, evicting content: the *lean* manifest that feeds this
    // one is separately budgeted at 8,000 bytes and measures 5,524 pretty, so
    // nothing was being dropped to make room for the formatting. This is a size
    // win, not a recovery — `code_graph.json` was compacted for the same reason
    // earlier in this pass.
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(all(test, feature = "parse"))]
mod wire_format_tests {
    use super::*;
    use devmap_extract::extract_file;

    fn manifest_json() -> String {
        let extractions = vec![
            extract_file("src/a.py", "def one():\n    return 1\n"),
            extract_file("src/b.py", "def two():\n    return 2\n"),
        ];
        let analysis = AnalysisSummary {
            // No discovery step ran over this hand-built corpus, so there is no
            // refusal count to report. `None` says that; `0` would claim a walk.
            discovery_refused_files: None,
            total_files: 2,
            total_symbols: 2,
            total_edges: 0,
            dead_symbols: Vec::new(),
            communities: Vec::new(),
            status: AnalysisStatus::Ok,
            unresolved_calls: 0,
            clone_coverage: Default::default(),
            // Fields this fixture does not exercise. Spread rather than
            // enumerated so a new analysis field does not break every test
            // literal in the workspace; the one production construction in
            // `analyze()` still names every field exhaustively.
            ..Default::default()
        };
        let freshness = FreshnessInfo::new("head".into(), 1, 0);
        let (_, json) = generate_manifest_with_edges(&extractions, &analysis, freshness, &[], None);
        json
    }

    /// The artifact agents are told to open must not spend a quarter of itself
    /// on indentation. Measured on this repository, pretty-printing was 22% of
    /// `repo_map.json`; with the constant `summary` field it came to 26.2%,
    /// 27,578 tokens.
    #[test]
    fn the_consumer_manifest_is_not_pretty_printed() {
        let json = manifest_json();
        assert!(
            !json.contains("\n  \""),
            "the consumer manifest is indented; this is a file for a machine to \
             read and the whitespace is a fifth of it"
        );
        // Still valid JSON, and still the schema consumers index into.
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        for key in [
            "files",
            "dependents",
            "subsystems",
            "entry_roots",
            "map_engine",
        ] {
            assert!(parsed.get(key).is_some(), "consumer key {key} disappeared");
        }
    }

    /// `summary` was emitted as a constant empty string on every file entry.
    /// Nothing read it. Subsystems keep theirs, because the visualizer indexes
    /// it directly and would raise on its absence.
    #[test]
    fn file_entries_carry_no_constant_summary_but_subsystems_keep_theirs() {
        let parsed: serde_json::Value = serde_json::from_str(&manifest_json()).unwrap();
        let files = parsed["files"].as_array().expect("files is an array");
        assert!(!files.is_empty(), "fixture produced no files");
        for file in files {
            assert!(
                file.get("summary").is_none(),
                "a constant empty summary is back on file entries: {file}"
            );
            for key in ["path", "area", "kind", "language"] {
                assert!(file.get(key).is_some(), "file entry lost {key}: {file}");
            }
        }
        for subsystem in parsed["subsystems"].as_array().unwrap_or(&Vec::new()) {
            assert!(
                subsystem.get("summary").is_some(),
                "subsystem summary was removed; map_viz.py indexes it directly"
            );
        }
    }
}

/// How many neighbours one subsystem may name.
///
/// A cap, because `area_for_path` falls back to a file's own parent directory
/// when no subsystem prefix matches it, so a repository with a wide flat tree
/// can couple one area to hundreds. What is cut is reported beside it.
const SUBSYSTEM_NEIGHBOR_CAP: usize = 32;

/// How many handoff pairs one subsystem may name.
///
/// Half the neighbour cap because each entry costs about four times as much:
/// a neighbour is one area name, a handoff is two full repository paths joined
/// by an arrow. The artifact is written compact precisely because it is the
/// file an agent opens before searching, so the field has to buy its bytes —
/// and the readers already show far fewer than this (`prompt_builder` prints
/// the first four). What the cap cuts is reported beside it.
const SUBSYSTEM_HANDOFF_CAP: usize = 16;

/// Examples per role bucket.
///
/// The buckets are a **capped sample for orientation, never an inventory**:
/// `role_files["tests"]` naming four files does not mean the subsystem has four
/// tests. `role_file_counts` carries the real total beside them so a reader can
/// tell a small subsystem from a truncated one, and a consumer that needs
/// completeness goes to `files`. Four is the retired Python writer's figure,
/// kept so the two producers' artifacts stay comparable.
const SUBSYSTEM_ROLE_FILE_CAP: usize = 4;

/// The lowercased extension of a path, without the dot; `""` when it has none.
fn path_suffix(lower_name: &str) -> &str {
    match lower_name.rsplit_once('.') {
        // A dotfile such as `.env` has no stem, so the whole name is the
        // extension by this rule — which is what the role table's `env` entry
        // expects.
        Some((_, suffix)) => suffix,
        None => "",
    }
}

/// What kind of thing a file is, for `files[].kind`.
///
/// This was the literal `"code"` for every entry — 1,417 of 1,417 on this
/// repository, including 108 markdown files and `README.md`, which the same
/// record already labelled `language: markdown`. A constant is not a
/// classification, and the wiki renders this field per file.
///
/// The vocabulary is the retired Python writer's `_kind_for_file`. **One rule
/// is deliberately wider than its ancestor:** that version only looked at the
/// *top-level* directory for `tests`/`docs`, which was sound when the Python
/// engine mapped `src/devcouncil` alone. This kernel maps the whole repository,
/// where every test directory is nested — `rust/devmap-*/tests/`,
/// `backend/go_orchestrator/**`, `benchmarks/` — so a top-only check classifies
/// none of them. Any path segment counts here.
fn file_kind(path: &str, language: &str) -> &'static str {
    if devmap_extract::languages::is_test_path(path) {
        return "test";
    }
    let normalized = path.replace('\\', "/");
    let lowered = normalized.to_ascii_lowercase();
    let lower_name = lowered.rsplit('/').next().unwrap_or(&lowered);

    let in_doc_dir = lowered
        .split('/')
        .any(|segment| matches!(segment, "docs" | "doc"));
    if in_doc_dir {
        return "doc";
    }
    match path_suffix(lower_name) {
        "md" | "markdown" | "rst" | "adoc" => "doc",
        // Static markup stays `file` rather than `module`: it is labelled in
        // `language` via the markup overlay but excluded from the code
        // extensions, so it must not read as a source module.
        "html" | "htm" => "file",
        "yaml" | "yml" | "toml" | "json" | "ini" | "cfg" => "config",
        "sh" | "ps1" | "bat" => "script",
        "sqlite" | "db" => "database",
        _ if lower_name == "__init__.py" => "package",
        _ if !language.is_empty() && language != "unknown" => "module",
        _ => "file",
    }
}

/// One subsystem described by what it is made of.
///
/// This field was the literal `""` for the whole life of the kernel writer,
/// and six consumers render it as prose: `wiki.py:214` opens a subsystem page
/// with it, `wiki.py:311` writes `- [area](…) — ` and `map_artifacts.py:69`
/// writes ``1. `area/` — ``, both of which have been emitting a dangling dash.
///
/// A generated sentence about *purpose* would be a fabrication — this producer
/// has no way to know why a subsystem exists. Composition it does know, from
/// the same `role_buckets` and language data the entry beside it already
/// carries, so the summary states that and nothing more: how many files, which
/// languages, and which roles are present. Every clause is a count this
/// function can point at.
///
/// Deterministic by construction (R4): the inputs are sorted maps and a slice
/// in the map's own file order, and the language tally is resolved by count
/// then by name so a tie cannot be broken by hash order.
/// Look up a verified package manifest description for `area` (exact match or
/// nearest non-root owning package directory such as `rust/devmap-analyze/src`
/// -> `rust/devmap-analyze`), falling back to the subsystem's extracted root
/// `module_docstring`. Never fabricates prose when neither exists.
fn subsystem_verified_description<'a>(
    area: &str,
    sub_arch: Option<&'a devmap_analyze::SubsystemArchitecture>,
    inventory: &'a crate::inventory::RepoInventory,
) -> Option<&'a str> {
    // 1. Exact directory match in package manifest descriptions.
    if let Some(desc) = inventory.package_descriptions.get(area) {
        return Some(desc.as_str());
    }
    // 2. Nearest non-root parent directory (e.g. `rust/devmap-analyze/src` -> `rust/devmap-analyze`).
    let mut cursor = area;
    while let Some((parent, _)) = cursor.rsplit_once('/') {
        if parent.is_empty() || parent == "." {
            break;
        }
        if let Some(desc) = inventory.package_descriptions.get(parent) {
            return Some(desc.as_str());
        }
        cursor = parent;
    }
    // 3. Verified module docstring from the subsystem's root/primary file.
    sub_arch.and_then(|s| s.module_docstring.as_deref())
}

/// One subsystem described from its authoritative [`devmap_analyze::SubsystemArchitecture`]
/// and verified [`crate::inventory::RepoInventory`] metadata: layer tier,
/// verified package or module description when present, file/language/role
/// composition, key exports, and upstream/downstream dependencies.
fn subsystem_summary(
    area: &str,
    area_files: &[&str],
    role_counts: &BTreeMap<String, usize>,
    extractions: &[Extraction],
    sub_arch: Option<&devmap_analyze::SubsystemArchitecture>,
    inventory: &crate::inventory::RepoInventory,
) -> String {
    let file_count = area_files.len();
    let members: BTreeSet<&str> = area_files.iter().copied().collect();
    let mut by_language: BTreeMap<&str, usize> = BTreeMap::new();
    for ext in extractions {
        let lang = if ext.language == "c" {
            devmap_extract::model::code_language_of(&ext.language, &ext.engine)
        } else {
            ext.language.as_str()
        };
        if members.contains(ext.file_path.as_str()) && !lang.is_empty() && lang != "unknown" {
            *by_language.entry(lang).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<(&&str, &usize)> = by_language.iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));

    let layer_tag = match sub_arch {
        Some(s) if s.in_cycle => format!("{}, cycle", s.layer.as_str()),
        Some(s) => s.layer.as_str().to_string(),
        // Not measured is not the same claim as measured with no coupling.
        None => "unmeasured".to_string(),
    };

    let mut summary = format!("{area} [{layer_tag}]: ");
    if let Some(desc) = subsystem_verified_description(area, sub_arch, inventory) {
        summary.push_str(desc);
        summary.push_str(" — ");
    }

    summary.push_str(&format!(
        "{file_count} file{}",
        if file_count == 1 { "" } else { "s" }
    ));
    match ranked.len() {
        0 => {}
        1 => summary.push_str(&format!(", {}", ranked[0].0)),
        _ => {
            let named: Vec<&str> = ranked.iter().take(3).map(|(name, _)| **name).collect();
            summary.push_str(&format!(", mostly {}", named.join(", ")));
        }
    }

    let roles: Vec<String> = role_counts
        .iter()
        .filter(|(role, count)| role.as_str() != "other" && **count > 0)
        .map(|(role, count)| format!("{count} {role}"))
        .collect();
    if !roles.is_empty() {
        summary.push_str(&format!(" ({})", roles.join(", ")));
    }

    if let Some(arch) = sub_arch {
        if !arch.key_exports.is_empty() {
            let exports: Vec<&str> = arch
                .key_exports
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            summary.push_str(&format!("; exports {}", exports.join(", ")));
        }
        if !arch.downstream.is_empty() {
            let deps: Vec<&str> = arch.downstream.iter().take(3).map(String::as_str).collect();
            summary.push_str(&format!("; depends on {}", deps.join(", ")));
        }
        if !arch.upstream.is_empty() {
            let callers: Vec<&str> = arch.upstream.iter().take(3).map(String::as_str).collect();
            summary.push_str(&format!("; used by {}", callers.join(", ")));
        }
    }

    summary
}

/// Bucket one subsystem's files by their authoritative structural role from
/// [`devmap_analyze::ArchitectureSummary`], with real per-role totals.
fn role_buckets(
    area_files: &[&str],
    arch: &devmap_analyze::ArchitectureSummary,
    extractions_by_path: &BTreeMap<&str, &Extraction>,
) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, usize>) {
    let mut by_role: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    for path in area_files {
        let role = arch
            .role_of(path)
            .or_else(|| {
                extractions_by_path
                    .get(path)
                    .map(|ext| devmap_analyze::classify_file_role(ext))
            })
            .unwrap_or("other");
        let bucket = by_role.entry(role.to_string()).or_default();
        if bucket.len() < SUBSYSTEM_ROLE_FILE_CAP {
            bucket.push((*path).to_string());
        }
        *counts.entry(role.to_string()).or_default() += 1;
    }

    (by_role, counts)
}

/// One sweep's account of how the generation's areas couple.
///
/// Both fields come from the same pass over the same filtered edges so they can
/// never contradict each other: `adjacency` is the relation made symmetric and
/// projected onto area names, `handoffs` is the same relation kept directed and
/// kept at file granularity.
struct AreaCoupling<'edges> {
    /// area -> coupled area -> how many edges run between them, both ways.
    adjacency: BTreeMap<String, BTreeMap<String, usize>>,
    /// area -> ordered (source file, target file) -> how many edges leave this
    /// area through that pair. Keys borrow from `edges` rather than allocating:
    /// a generation has hundreds of thousands of edges, and the same handful of
    /// paths appear in most of them.
    handoffs: BTreeMap<String, BTreeMap<(&'edges str, &'edges str), usize>>,
    /// Subset of `handoffs` pairs that were projected through a shared
    /// synthetic contract boundary node, prioritized when capping handoffs.
    contract_handoffs: BTreeMap<String, BTreeSet<(&'edges str, &'edges str)>>,
    /// Coupling edges with an endpoint this generation could place in no area.
    unresolved_endpoints: usize,
}

/// Whether an edge kind means one area actually depends on another.
///
/// Named rather than inlined because the same set has to hold in
/// `backend/go_orchestrator/repomap`'s `couplingKinds`, and a bare `matches!`
/// in the middle of a loop is not a thing the other implementation can be
/// pointed at. The two are one relation computed twice; the list has to be
/// somewhere a reader of either can find.
///
/// The dependency half:
///
/// - `Calls` and `References` — one area's code reaches the other's.
/// - `Imports` — the file-granular form of the same.
/// - `Extends` and `Implements` (`inherits`/`implements` in the graph) — the
///   *strongest* coupling there is. A subclass cannot be understood, changed,
///   or compiled without its base, which is more binding than any call. These
///   were omitted while the weaker relations were admitted, and the omission
///   is not evenly distributed: imports are absent entirely in 24 of the 35
///   languages the extractor handles, among them Java, C#, Swift, Kotlin and
///   Scala, where inheritance is the primary way one area binds to another.
///   Measured on a two-file Ruby corpus with no `require_relative`, the
///   inheritance edge is the *only* edge between the two areas.
/// - `HandlesRoute` (`routes_to`) — a route node and the handler it dispatches
///   to. When the handler lives outside the file that declares the route, this
///   is the only edge that says the two are bound.
///
/// The structural half stays out. `Contains`, `Defines` and `MemberOf` are
/// relations inside one file and say nothing about one area depending on
/// another; admitting them would make the neighbour rule vacuous rather than
/// more honest.
///
/// The remaining kinds are deliberately not listed. `Instantiates`,
/// `SubscribesTo`, `Registers`, `DependsOn` and `TaintFlow` are each
/// arguably a coupling, but this relation is read by a write gate to *widen* what a task
/// may touch, and each one needs its own evidence that it is a dependency and
/// not a coincidence before it earns that. `WiredTo` carries deterministic
/// cross-language seam edges (process spawns, embedded asset bundles, and
/// static HTTP route-to-client bindings) and is admitted at `extracted`
/// confidence so polyglot subsystems connect in `neighbors` and
/// `handoff_paths`.
pub(crate) fn is_area_coupling(kind: EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::Calls
            | EdgeKind::References
            | EdgeKind::Imports
            | EdgeKind::Extends
            | EdgeKind::Implements
            | EdgeKind::HandlesRoute
            | EdgeKind::WiredTo
    )
}

fn is_contract_node(endpoint: &str) -> bool {
    endpoint.starts_with(devmap_resolve::resolver::CONTRACT_NODE_PREFIX)
}

/// Whether `edge` is a coupling edge admitted into area adjacency:
/// standard code-coupling edges from [`is_area_coupling`], plus
/// `EdgeKind::DependsOn` edges targeting a synthetic contract boundary node.
fn is_area_coupling_edge(edge: &ResolvedEdge) -> bool {
    is_area_coupling(edge.edge_kind)
        || (edge.edge_kind == EdgeKind::DependsOn && is_contract_node(&edge.target_file))
}

/// Which areas are coupled, and how strongly, from the generation's own edges.
///
/// The same derivation `backend/go_orchestrator/repomap` performs, deliberately:
/// that package gave up on `subsystems[].neighbors` because this writer emitted
/// a literal `[]`, and two implementations of one relation are how the map and
/// its readers come to disagree about repository structure. If the two must
/// coexist they must at least compute the same thing.
///
/// - Only the kinds [`is_area_coupling`] admits couple two areas — the call,
///   reference and import relations, plus inheritance, interface
///   implementation and route dispatch. `contains`, `defines` and `member_of`
///   are structural relations inside a file and say nothing about one area
///   depending on another.
/// - Only edges at `extracted` confidence. An `ambiguous` edge is a resolution
///   the analyser explicitly declined to make, and this relation is read by the
///   write gate to *widen* what a task may touch — a scope decision resting on
///   a guess is the opposite of evidence. Measured on this repository by the Go
///   side: ambiguous edges account for 288 of 431 linked area pairs, so
///   admitting them roughly triples the neighbourhood.
/// - Symmetric: a reference in one direction is a coupling in both.
///
/// Areas are resolved the way `subsystem_map.area_for_path` resolves them — the
/// longest declared subsystem area that prefixes the file, else the file's own
/// parent directory — because a relation keyed by a vocabulary the lookup does
/// not use is an empty relation with extra steps. That exact mismatch
/// (`community-4` against a directory path) is why the field joined nothing
/// before it was a literal.
/// Returns the adjacency, the directed file-pair handoffs, and the number of
/// coupling edges whose endpoint could not be placed in any area.
fn area_adjacency<'edges>(
    lookup_areas: &[String],
    file_paths: &BTreeSet<&str>,
    edges: &'edges [ResolvedEdge],
) -> AreaCoupling<'edges> {
    // Not every endpoint is a file. The resolver emits a synthetic node for
    // each Go package (`package:<dir>/<pkg>`) and points the package's imports
    // at it, so `backend/.../dcgrep` came out coupled to both
    // `backend/go_orchestrator/internal/proc` and
    // `package:backend/go_orchestrator/internal/proc` — the same coupling
    // twice, once in a vocabulary `area_for_path` can never produce, spending a
    // slot of the cap to say it.
    //
    // Resolved through the graph rather than by knowing how the node is spelled:
    // each file of a package carries a `MemberOf` edge to its package node, so
    // the node's own area is the area of any member. A generation this reads
    // holds those edges by construction.
    let mut member_file: BTreeMap<&str, &str> = BTreeMap::new();
    // Synthetic contract boundary nodes (`contract:<repo-relative-path>`)
    // connect producers and consumers across languages via two-hop paths:
    // `file_a --DependsOn--> contract:<path> <--DependsOn-- file_b`.
    // Collect concrete indexed member files per contract node so we can
    // project two-hop couplings onto real areas and concrete `handoff_paths`
    // without ever exposing raw `contract:` prefixes in `neighbors`.
    let mut contract_members: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for edge in edges {
        if edge.edge_kind == EdgeKind::MemberOf
            && !file_paths.contains(edge.target_file.as_str())
            && file_paths.contains(edge.source_file.as_str())
        {
            member_file
                .entry(edge.target_file.as_str())
                .or_insert(edge.source_file.as_str());
        } else if edge.edge_kind == EdgeKind::DependsOn
            && is_contract_node(&edge.target_file)
            && crate::code_graph::confidence_label(edge.confidence.0) == "extracted"
            && file_paths.contains(edge.source_file.as_str())
        {
            contract_members
                .entry(edge.target_file.as_str())
                .or_default()
                .insert(edge.source_file.as_str());
        }
    }
    // One memo for the sweep. A generation has thousands of files and hundreds
    // of thousands of edges, so resolving the area per edge would repeat the
    // prefix scan 271,000 times on the benchmark corpus. Keyed by an owned
    // string: the map outlives each edge's borrow, and the miss path allocates
    // once per distinct endpoint rather than once per edge.
    let mut area_of: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut adjacency: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut handoffs: BTreeMap<String, BTreeMap<(&str, &str), usize>> = BTreeMap::new();
    let mut contract_handoffs: BTreeMap<String, BTreeSet<(&str, &str)>> = BTreeMap::new();
    let mut unresolved = 0usize;
    for edge in edges {
        if !is_area_coupling_edge(edge) {
            continue;
        }
        if crate::code_graph::confidence_label(edge.confidence.0) != "extracted" {
            continue;
        }
        if edge.source_file == edge.target_file {
            continue;
        }
        // Contract-node edges are projected as two-hop paths below rather than
        // directly, so synthetic `contract:` prefixes never appear as areas or
        // unresolved endpoints.
        if is_contract_node(&edge.source_file) || is_contract_node(&edge.target_file) {
            continue;
        }
        let (Some(from), Some(to)) = (
            endpoint_area(
                &edge.source_file,
                lookup_areas,
                file_paths,
                &member_file,
                &mut area_of,
            ),
            endpoint_area(
                &edge.target_file,
                lookup_areas,
                file_paths,
                &member_file,
                &mut area_of,
            ),
        ) else {
            // An endpoint naming nothing this generation indexed. Counted, not
            // dropped in silence: a relation missing an edge and a relation
            // that found none are different answers.
            unresolved += 1;
            continue;
        };
        if from == to {
            continue;
        }
        // The handoff is recorded only on the area the edge *leaves*, and names
        // the concrete files on both ends. A synthetic Go package node is
        // replaced by the member file the area was resolved through, for the
        // same reason it is replaced in the neighbour list: `package:<dir>/<pkg>`
        // is a vocabulary no consumer can match, and both Python readers of
        // this field assert that each half is an indexed path.
        if let (Some(source), Some(target)) = (
            endpoint_file(&edge.source_file, file_paths, &member_file),
            endpoint_file(&edge.target_file, file_paths, &member_file),
        ) {
            *handoffs
                .entry(from.clone())
                .or_default()
                .entry((source, target))
                .or_default() += 1;
        }
        *adjacency
            .entry(from.clone())
            .or_default()
            .entry(to.clone())
            .or_default() += 1;
        *adjacency.entry(to).or_default().entry(from).or_default() += 1;
    }

    // Two-hop projection through synthetic contract nodes: every pair of
    // distinct areas whose concrete files bind to the same contract node
    // becomes symmetric neighbors with concrete member-file handoffs.
    //
    // Only a displayed area's side of a pair is aggregated: the map reads these
    // relations back for `lookup_areas` alone, and a contract shared by `A`
    // fallback directories would otherwise materialize `A * (A - 1)` entries in
    // each relation. A displayed area still gets every partner, so its
    // `neighbors` and `handoff_paths` totals stay true.
    let displayed: BTreeSet<&str> = lookup_areas.iter().map(String::as_str).collect();
    for members in contract_members.values() {
        let mut by_area: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for &file in members {
            let area = resolved_area(file, lookup_areas);
            by_area.entry(area).or_default().push(file);
        }
        for (area_a, files_a) in &by_area {
            if !displayed.contains(area_a.as_str()) {
                continue;
            }
            let rep_a = files_a[0];
            for (area_b, files_b) in &by_area {
                if area_b == area_a {
                    continue;
                }
                let rep_b = files_b[0];
                *handoffs
                    .entry(area_a.clone())
                    .or_default()
                    .entry((rep_a, rep_b))
                    .or_default() += 1;
                contract_handoffs
                    .entry(area_a.clone())
                    .or_default()
                    .insert((rep_a, rep_b));
                *adjacency
                    .entry(area_a.clone())
                    .or_default()
                    .entry(area_b.clone())
                    .or_default() += 1;
            }
        }
    }

    AreaCoupling {
        adjacency,
        handoffs,
        contract_handoffs,
        unresolved_endpoints: unresolved,
    }
}

/// The concrete file one edge endpoint stands for, or `None` when it stands for
/// nothing this generation indexed.
///
/// The file half of [`endpoint_area`]: that function answers which area an
/// endpoint belongs to, this one answers which file the consumer can open. They
/// resolve a synthetic package node the same way — through the `MemberOf` edge
/// — so an endpoint can never contribute an area without also contributing the
/// path that justifies it.
fn endpoint_file<'edges>(
    endpoint: &'edges str,
    file_paths: &BTreeSet<&str>,
    member_file: &BTreeMap<&'edges str, &'edges str>,
) -> Option<&'edges str> {
    if file_paths.contains(endpoint) {
        return Some(endpoint);
    }
    member_file.get(endpoint).copied()
}

/// The area one edge endpoint belongs to, or `None` when it belongs to nothing
/// this generation indexed.
fn endpoint_area(
    endpoint: &str,
    lookup_areas: &[String],
    file_paths: &BTreeSet<&str>,
    member_file: &BTreeMap<&str, &str>,
    memo: &mut BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(known) = memo.get(endpoint) {
        return known.clone();
    }
    let answer = if file_paths.contains(endpoint) {
        Some(resolved_area(endpoint, lookup_areas))
    } else {
        member_file
            .get(endpoint)
            .map(|file| resolved_area(file, lookup_areas))
    };
    memo.insert(endpoint.to_string(), answer.clone());
    answer
}

/// `subsystem_map.area_for_path`, in this kernel: the longest declared
/// subsystem area that prefixes the path, and the file's own parent directory
/// when none does. `lookup_areas` must already be longest-first.
fn resolved_area(path: &str, lookup_areas: &[String]) -> String {
    for area in lookup_areas {
        if path == area
            || (path.len() > area.len()
                && path.as_bytes()[area.len()] == b'/'
                && path.starts_with(area.as_str()))
        {
            return area.clone();
        }
    }
    file_area(path)
}

fn build_dependents(
    edges: &[ResolvedEdge],
) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, usize>) {
    let mut importers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for edge in edges {
        if !matches!(edge.edge_kind, EdgeKind::Imports | EdgeKind::WiredTo) {
            continue;
        }
        if edge.source_file == edge.target_file {
            continue;
        }
        importers
            .entry(edge.target_file.clone())
            .or_default()
            .insert(edge.source_file.clone());
    }
    let mut dependents = BTreeMap::new();
    let mut totals = BTreeMap::new();
    for (target, sources) in importers {
        let total = sources.len();
        let listed: Vec<String> = sources.into_iter().take(DEPENDENTS_CAP).collect();
        if total > listed.len() {
            totals.insert(target.clone(), total);
        }
        dependents.insert(target, listed);
    }
    (dependents, totals)
}

/// Join a relative default output to the indexed repo root. Absolute paths
/// are left unchanged so `--output /tmp/map.json` still works.
pub fn resolve_manifest_output(repo_root: Option<&str>, output: &Path) -> PathBuf {
    if output.is_absolute() {
        return output.to_path_buf();
    }
    match repo_root {
        Some(root) if !root.is_empty() => Path::new(root).join(output),
        _ => output.to_path_buf(),
    }
}

/// Refuse to clobber a Python (or otherwise foreign) `repo_map.json` unless
/// `force` is set. Identity is `map_engine == "devmap-rust"` — missing that
/// key is the live Python schema.
pub fn write_manifest_atomically(path: &Path, json: &str, force: bool) -> anyhow::Result<bool> {
    write_consumer_artifact(path, json.as_bytes(), force, "/map_engine", "repo map")
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use crate::artifacts::is_foreign_artifact;
    use crate::artifacts::test_support::{empty_analysis, freshness, tmp_artifact_file};
    use devmap_analyze::select_community_representative;
    use devmap_extract::extract_file;

    fn tmp_map(contents: &str) -> std::path::PathBuf {
        tmp_artifact_file("devmap-manifest", "repo_map.json", contents)
    }

    /// The manifest's important-file list matches on equality, not inequality.
    ///
    /// `==` flipped to `!=` survived: nothing asserted *which* files land in
    /// `important_files`, so a list containing every file except the important
    /// ones read as correct. This is the first thing an agent reads to orient
    /// in a repository.
    #[test]
    fn important_files_are_the_named_ones_and_nothing_else() {
        let extractions = vec![
            extract_file("README.md", "# hi\n"),
            extract_file("Cargo.toml", "[package]\n"),
            extract_file("src/random.py", "def x(): pass\n"),
            extract_file("docs/PLAN.md", "# plan\n"),
        ];
        let manifest = lean_manifest(&extractions, &empty_analysis(), freshness());

        assert!(
            manifest.important_files.contains(&"README.md".to_string()),
            "README.md must be important: {:?}",
            manifest.important_files
        );
        assert!(manifest.important_files.contains(&"Cargo.toml".to_string()));
        assert!(
            manifest
                .important_files
                .contains(&"docs/PLAN.md".to_string()),
            "a PLAN.md suffix match must be important"
        );
        assert!(
            !manifest
                .important_files
                .contains(&"src/random.py".to_string()),
            "an ordinary source file must NOT be important: {:?}",
            manifest.important_files
        );
    }

    /// The JSON budget is a multiple of the token budget, and the JSON is real.
    ///
    /// `*` flipped to `+` survived because nothing exercised the shrink loop,
    /// and the whole body of `generate_lean_manifest_json` could be replaced
    /// with `String::new()` because nothing asserted it returned parseable
    /// JSON carrying the manifest's content.
    #[test]
    fn lean_manifest_json_is_real_parseable_output_within_budget() {
        // `PLAN.md` matches by suffix, so these land in `important_files`
        // (capped at 15). The paths are deliberately long: the lean manifest is
        // small by construction, and unless it exceeds MANIFEST+4 bytes the
        // fixture cannot tell `MANIFEST * 4` from `MANIFEST + 4`.
        let deep = "nested_directory_segment".repeat(8);
        let extractions: Vec<_> = (0..30)
            .map(|i| extract_file(&format!("src/{deep}/mod{i:04}/PLAN.md"), "# doc\n"))
            .collect();

        let json = generate_lean_manifest_json(&extractions, &empty_analysis(), freshness());
        assert!(!json.is_empty(), "the manifest JSON must not be empty");

        let value: Value = serde_json::from_str(&json).expect("manifest JSON must parse");
        assert_eq!(
            value.get("freshness").and_then(|f| f.get("head_sha")),
            Some(&Value::String("abc123".to_string())),
            "the manifest must carry the real freshness identity"
        );
        assert!(
            value.get("important_files").is_some(),
            "the manifest must carry its important_files key: {json}"
        );

        // The shrink loop bounds output at MANIFEST tokens x 4 bytes. With `+`
        // instead of `*` the bound collapses to roughly the token count, and a
        // manifest this size can no longer fit.
        let max = Budget::MANIFEST as usize * 4;
        assert!(
            json.len() <= max,
            "manifest JSON is {} bytes, over the {max}-byte budget",
            json.len()
        );
        assert!(
            json.len() > Budget::MANIFEST as usize + 4,
            "this manifest is {} bytes; it must exceed MANIFEST+4 or the test \
             cannot distinguish `MANIFEST * 4` from `MANIFEST + 4`",
            json.len()
        );
    }

    /// Language collection rejects empty and `unknown`, and needs both guards.
    ///
    /// `&&` flipped to `||` survived: with `||`, an empty language passes the
    /// `!= "unknown"` half and is admitted, so the manifest advertises a
    /// language that does not exist.
    #[test]
    fn manifest_languages_exclude_empty_and_unknown() {
        let mut blank = extract_file("a.txt", "x\n");
        blank.language = String::new();
        let mut unknown = extract_file("b.bin", "x\n");
        unknown.language = "unknown".to_string();
        let real = extract_file("c.py", "def x(): pass\n");

        let json = {
            let extractions = [blank, unknown, real];
            let analysis = empty_analysis();
            let fresh = freshness();
            let lean = lean_manifest(&extractions, &analysis, fresh.clone());
            consumer_manifest_json(
                &extractions,
                &analysis,
                &fresh,
                &lean,
                &[],
                &crate::inventory::RepoInventory::unavailable("fixture: no tree"),
                None,
            )
        };
        let value: Value = serde_json::from_str(&json).expect("consumer manifest parses");
        let languages: Vec<&str> = value["languages"]
            .as_array()
            .expect("languages array")
            .iter()
            .filter_map(Value::as_str)
            .collect();

        assert!(
            languages.contains(&"python"),
            "real languages are kept: {languages:?}"
        );
        assert!(
            !languages.contains(&""),
            "an empty language must never be advertised: {languages:?}"
        );
        assert!(
            !languages.contains(&"unknown"),
            "`unknown` must never be advertised: {languages:?}"
        );
    }

    /// Build the consumer manifest the way `generate_manifest_with_edges` does.
    fn consumer_json(
        extractions: &[Extraction],
        analysis: &AnalysisSummary,
        edges: &[ResolvedEdge],
    ) -> Value {
        let fresh = freshness();
        let lean = lean_manifest(extractions, analysis, fresh.clone());
        let json = consumer_manifest_json(
            extractions,
            analysis,
            &fresh,
            &lean,
            edges,
            &crate::inventory::RepoInventory::unavailable("fixture: no tree"),
            None,
        );
        serde_json::from_str(&json).expect("consumer manifest parses")
    }

    fn script_entry(path: &str) -> Extraction {
        let mut ext = extract_file(path, "def main(): pass\n");
        ext.wiring.push(devmap_extract::model::WiringAnnotation {
            kind: WiringKind::ScriptEntry,
            target_symbol: path.to_string(),
            details: "entry".to_string(),
        });
        ext
    }

    /// `repo_map.json` must not claim a healthy graph when the analysis degraded.
    ///
    /// `graph_degraded` was a literal `false` on every path while the same
    /// `AnalysisSummary` could say `Partial`, and `code_graph.json` — written in
    /// the same build from the same value — rendered it honestly. The consumer
    /// that matters is `RepoMapper.map_is_stale`
    /// (`src/devcouncil/indexing/repo_mapper.py`), whose fail-closed branch
    /// `if bool(repo_map.get("graph_degraded")): return True` could never fire,
    /// so `--if-stale`, `watch` and `verify` accepted a map built from a
    /// partition that never settled.
    #[test]
    fn a_degraded_analysis_is_not_reported_as_a_healthy_graph() {
        let extractions = vec![script_entry("main.py")];
        let mut analysis = empty_analysis();
        analysis.status = AnalysisStatus::Partial {
            reason: "louvain hit MAX_PASSES without converging".to_string(),
        };

        let value = consumer_json(&extractions, &analysis, &[]);

        assert_eq!(
            value["graph_degraded"], true,
            "a Partial analysis must degrade the map: {value}"
        );
        let reason = value["graph_degraded_reason"].as_str().unwrap_or("");
        assert!(
            reason.contains("louvain"),
            "the reason must name the cause, got {reason:?}"
        );

        // The healthy case must stay healthy, or the fail-closed branch becomes
        // an unconditional rebuild.
        let healthy = consumer_json(&extractions, &empty_analysis(), &[]);
        assert_eq!(healthy["graph_degraded"], false);
        assert_eq!(healthy["graph_degraded_reason"], "");
    }

    /// The two artifacts of one build must not contradict each other about
    /// liveness.
    ///
    /// `unwired_candidates` was a literal `[]` in `repo_map.json` while
    /// `code_graph.json` computed it from the same `extractions` and `edges`
    /// that `consumer_manifest_json` already receives. `unreachable_files` is
    /// never computed by this kernel at all, yet `repo_map.json` gated its
    /// unreliability flag on `entry_roots.is_empty()` — false on any repository
    /// with an entry root — while `code_graph.json` sets the same flag
    /// unconditionally.
    #[test]
    fn the_manifest_reports_liveness_it_computed_and_flags_what_it_did_not() {
        let orphan = extract_file("orphan.py", "def g(): pass\n");
        let used = extract_file("used.py", "def h(): pass\n");
        let app = extract_file("app.py", "import used\n");
        let extractions = vec![script_entry("main.py"), orphan, used, app];
        let edges = vec![import_edge("app.py", "used.py")];

        let value = consumer_json(&extractions, &empty_analysis(), &edges);

        let unwired: Vec<&str> = value["unwired_candidates"]
            .as_array()
            .expect("unwired_candidates array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            unwired.contains(&"orphan.py"),
            "an unimported non-entry file is an unwired candidate: {unwired:?}"
        );
        assert!(
            !unwired.contains(&"main.py"),
            "an entry root is never unwired: {unwired:?}"
        );

        // Retired from "the flag is unconditional" (W1.1/W2.4). Reachability is
        // computed by the component pass now, so an `Ok` analysis answers it
        // and neither the flag nor the marker is set. The axis is preserved:
        // the two artifacts must agree, and a populated list must never sit
        // beside a "never computed" note.
        assert_eq!(
            value["liveness_unreachable_unreliable"], false,
            "this fixture's analysis is `Ok`, so the answer stands — and it must \
             match what `code_graph.json` says for the same input"
        );
        assert!(
            value["liveness_meta"]["unavailable"]
                .get("unreachable_files")
                .is_none(),
            "a computed answer must not also be declared unavailable: {:?}",
            value["liveness_meta"]["unavailable"]
        );
    }

    /// The two artifacts must agree about a refused component scan, and neither
    /// may publish its empty `clusters` as a result.
    ///
    /// The manifest already sets `liveness_unreachable_unreliable` on a refusal
    /// and then published `dead_clusters: []` two lines later — the same fact
    /// stated twice with opposite meanings, and the reassuring statement is the
    /// one a reader acts on. Both keys now come from `DeadClusterScan`'s own
    /// accessors, so this asserts the surface, not a second copy of the rule.
    #[test]
    fn a_refused_component_scan_is_absent_from_the_manifest_not_empty_in_it() {
        let extractions = vec![extract_file("k.py", "def a(): pass\n")];

        let computed = consumer_json(&extractions, &empty_analysis(), &[]);
        assert_eq!(
            computed["dead_clusters"],
            json!([]),
            "a scan that ran and found none is a finding, and stays a list"
        );
        assert_eq!(computed["dead_clusters_incomplete"], json!(null));

        let mut refused = empty_analysis();
        refused.dead_clusters.refused_oversized_graph = true;
        refused.dead_clusters.clusters.clear();
        let value = consumer_json(&extractions, &refused, &[]);
        assert_eq!(
            value["liveness_unreachable_unreliable"], true,
            "precondition: the refusal reaches the flag it always reached"
        );
        assert_eq!(
            value["dead_clusters"],
            json!(null),
            "and it must reach the list too; `[]` beside that flag says the \
             component pass ran and found nothing"
        );
        assert!(
            value["dead_clusters_incomplete"]
                .as_str()
                .is_some_and(|reason| reason
                    .contains(&devmap_analyze::dead_clusters::DEAD_CLUSTER_MAX_NODES.to_string())),
            "with the ceiling named, so a reader knows a rebuild will not help: {:?}",
            value["dead_clusters_incomplete"]
        );
    }

    /// A truncated list must not report its truncated length as the total.
    ///
    /// `entry_roots` is capped at 20 for the token budget, and
    /// `liveness_meta.entry_roots.count` was `lean.entry_roots.len()` — the
    /// post-truncation length. `code_graph.json` emits the same list uncapped,
    /// so a 25-root repository had one artifact saying 25 and the other 20.
    #[test]
    fn entry_root_count_is_the_true_total_not_the_truncated_length() {
        let extractions: Vec<Extraction> = (0..25)
            .map(|i| script_entry(&format!("svc{i:02}/main.py")))
            .collect();

        let value = consumer_json(&extractions, &empty_analysis(), &[]);

        assert_eq!(
            value["entry_roots"].as_array().map(Vec::len),
            Some(20),
            "the list itself stays capped"
        );
        let meta = &value["liveness_meta"]["entry_roots"];
        assert_eq!(
            meta["total"], 25,
            "the count must be the real total, not the cap: {meta}"
        );
        assert_eq!(meta["shown"], 20);
        assert_eq!(meta["truncated"], true);
    }

    fn import_edge(source: &str, target: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_file: source.to_string(),
            target_file: target.to_string(),
            source_symbol: format!("{source}::s"),
            target_symbol: format!("{target}::t"),
            edge_kind: EdgeKind::Imports,
            confidence: Confidence::DETERMINISTIC,
            resolution: None,
            details: None,
            evidence: None,
        }
    }

    /// `build_dependents` counts real importers, and only real ones.
    ///
    /// Mutation testing replaced this function wholesale and flipped every
    /// comparison in it without a failure — nothing asserted its output at all.
    /// It feeds the manifest's dependency counts, so a silent miscount there is
    /// a wrong answer a consumer cannot detect.
    #[test]
    fn dependents_counts_distinct_cross_file_importers() {
        let edges = vec![
            import_edge("a.py", "lib.py"),
            import_edge("b.py", "lib.py"),
            // Duplicate importer: a set, so it must count once.
            import_edge("a.py", "lib.py"),
            // Self-import must be skipped, or every file depends on itself.
            import_edge("lib.py", "lib.py"),
            // A non-Imports edge must not contribute.
            ResolvedEdge {
                edge_kind: EdgeKind::Calls,
                ..import_edge("c.py", "lib.py")
            },
        ];

        let (dependents, totals) = build_dependents(&edges);

        assert_eq!(
            dependents.get("lib.py").map(Vec::as_slice),
            Some(["a.py".to_string(), "b.py".to_string()].as_slice()),
            "only distinct cross-file importers over Imports edges count"
        );
        assert!(
            !dependents.contains_key("c.py") && !dependents.contains_key("a.py"),
            "a Calls edge must not create a dependency entry"
        );
        // Under the cap, so nothing is reported as truncated. The `total >
        // listed.len()` guard must be strict: reporting a total here would tell
        // a consumer the list was capped when it was complete.
        assert!(
            totals.is_empty(),
            "an uncapped list must not report a separate total: {totals:?}"
        );
    }

    #[test]
    fn dependents_reports_a_total_only_when_the_list_is_capped() {
        let edges: Vec<ResolvedEdge> = (0..DEPENDENTS_CAP + 5)
            .map(|i| import_edge(&format!("src{i:05}.py"), "lib.py"))
            .collect();

        let (dependents, totals) = build_dependents(&edges);

        assert_eq!(
            dependents["lib.py"].len(),
            DEPENDENTS_CAP,
            "the listed importers must be capped"
        );
        assert_eq!(
            totals.get("lib.py"),
            Some(&(DEPENDENTS_CAP + 5)),
            "a capped list must carry the true total — never present a capped \
             sample as complete coverage"
        );
    }

    /// A relative manifest path is resolved against a non-empty repo root only.
    ///
    /// The `!root.is_empty()` guard was replaceable with `true`: an empty root
    /// would then join to a bare relative path, silently writing the manifest
    /// somewhere other than intended.
    #[test]
    fn manifest_output_resolves_against_a_usable_repo_root() {
        let rel = Path::new("out/repo_map.json");
        assert_eq!(
            resolve_manifest_output(Some("/repo"), rel),
            Path::new("/repo/out/repo_map.json")
        );
        // An empty root is not a root.
        assert_eq!(resolve_manifest_output(Some(""), rel), rel.to_path_buf());
        assert_eq!(resolve_manifest_output(None, rel), rel.to_path_buf());
        // An absolute output ignores the root entirely.
        let abs = Path::new("/tmp/x/repo_map.json");
        assert_eq!(
            resolve_manifest_output(Some("/repo"), abs),
            abs.to_path_buf()
        );
    }

    /// The guard that stops devmap overwriting someone else's repo map.
    ///
    /// Mutation testing replaced this whole function with `Ok(true)` and no
    /// test noticed — meaning nothing pinned the *negative* case, which is the
    /// one that matters for usability: if it always answers "foreign", devmap
    /// can never refresh a map it wrote itself. The positive case matters for
    /// safety: the live `.devcouncil/repo_map.json` in a DevCouncil repo is
    /// generated by the frozen Python mapper and must never be clobbered.
    #[test]
    fn foreign_repo_map_detection_distinguishes_both_directions() {
        // Our own map: not foreign, so a refresh is allowed.
        let ours = tmp_map(&format!(r#"{{"map_engine": "{CONSUMER_MAP_ENGINE}"}}"#));
        assert!(
            !is_foreign_artifact(&ours, "/map_engine").unwrap(),
            "a map devmap wrote itself must be refreshable, or devmap can never \
             update its own output"
        );

        // Someone else's map: foreign, so it is protected.
        let theirs = tmp_map(r#"{"map_engine": "python-repo-mapper"}"#);
        assert!(
            is_foreign_artifact(&theirs, "/map_engine").unwrap(),
            "another engine's map must be protected from being overwritten"
        );

        // No engine marker at all — treat as foreign. Absence of proof that we
        // wrote it is not proof that we did.
        let unmarked = tmp_map(r#"{"files": []}"#);
        assert!(
            is_foreign_artifact(&unmarked, "/map_engine").unwrap(),
            "a map with no engine marker must be treated as foreign"
        );

        // Unparseable content is foreign too: a check that could not run must
        // not report the same result as a check that ran and passed.
        let broken = tmp_map("not json at all {{{");
        assert!(
            is_foreign_artifact(&broken, "/map_engine").unwrap(),
            "unreadable content must fail closed, not be assumed ours"
        );

        for path in [ours, theirs, unmarked, broken] {
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    fn community(id: u32, members: &[&str]) -> CommunityReport {
        CommunityReport {
            community_id: id,
            name: format!("community-{id}"),
            members: members.iter().map(|s| (*s).to_string()).collect(),
            cohesion_score: 0.5,
        }
    }

    #[test]
    fn dominant_directory_selection_prefers_prod_count_then_shorter_path_then_lexicographical() {
        // Community with a test file sorting alphabetically first, plus 1 file in
        // `aaa/small` and 2 production files in `zzz/core`: must select `zzz/core`
        // and production `critical_files`/`entry_points` inside `zzz/core`.
        let mixed = community(
            1,
            &[
                "aaa/a_test.py",
                "aaa/small/one.py",
                "zzz/core/alpha.py",
                "zzz/core/beta.py",
                "zzz/core/gamma.py",
                "zzz/core/test_alpha.py",
            ],
        );
        let sel = select_community_representative(&mixed).expect("selection");
        assert_eq!(sel.area, "zzz/core");
        assert_eq!(sel.representative_path, "zzz/core/alpha.py");
        assert_eq!(
            sel.entry_points,
            vec![
                "zzz/core/alpha.py".to_string(),
                "zzz/core/beta.py".to_string()
            ]
        );
        assert_eq!(sel.prod_member_count, 4);
        assert_eq!(sel.total_member_count, 6);

        // Tie on production count: shorter directory path wins even if lexicographically later.
        let tie_len = community(
            2,
            &[
                "aaa/very/long/dir/a.py",
                "aaa/very/long/dir/b.py",
                "pkg/x.py",
                "pkg/y.py",
            ],
        );
        let sel_len = select_community_representative(&tie_len).expect("selection");
        assert_eq!(sel_len.area, "pkg");
        assert_eq!(sel_len.representative_path, "pkg/x.py");

        // Tie on both count and path length: lexicographically earlier area wins.
        let tie_lex = community(3, &["pkg_b/a.py", "pkg_b/b.py", "pkg_a/c.py", "pkg_a/d.py"]);
        let sel_lex = select_community_representative(&tie_lex).expect("selection");
        assert_eq!(sel_lex.area, "pkg_a");
        assert_eq!(sel_lex.representative_path, "pkg_a/c.py");
    }

    #[test]
    fn test_only_communities_are_demoted_below_production_communities() {
        let extractions = vec![
            extract_file("tests/t1.py", "def test_1(): pass\n"),
            extract_file("tests/t2.py", "def test_2(): pass\n"),
            extract_file("tests/t3.py", "def test_3(): pass\n"),
            extract_file("tests/t4.py", "def test_4(): pass\n"),
            extract_file("core/app.py", "def run(): pass\n"),
            extract_file("core/test_app.py", "def test_run(): pass\n"),
        ];
        let mut analysis = empty_analysis();
        analysis.communities = vec![
            // Larger total member count, but 0 production files.
            community(
                1,
                &["tests/t1.py", "tests/t2.py", "tests/t3.py", "tests/t4.py"],
            ),
            // Smaller total member count, but 1 production file.
            community(2, &["core/app.py", "core/test_app.py"]),
        ];

        let value = consumer_json(&extractions, &analysis, &[]);
        let subs = value["subsystems"].as_array().expect("subsystems");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0]["area"], "core");
        assert_eq!(subs[0]["critical_files"], json!(["core/app.py"]));
        assert_eq!(subs[0]["entry_points"], json!(["core/app.py"]));
        assert_eq!(subs[1]["area"], "tests");
        assert_eq!(subs[1]["critical_files"], json!(["tests/t1.py"]));
        assert_eq!(
            subs[1]["entry_points"],
            json!(["tests/t1.py", "tests/t2.py"])
        );
    }

    #[test]
    fn consumer_manifest_backfills_duplicates_and_root_areas_beyond_lean_cap() {
        let unique_count = CONSUMER_SUBSYSTEM_CAP + 5;
        let mut extractions = Vec::new();
        let mut communities = Vec::new();

        // Root-only community with high member count: must be dropped and backfilled.
        for name in ["root_a.py", "root_b.py", "root_c.py", "root_d.py"] {
            extractions.push(extract_file(name, "def r(): pass\n"));
        }
        communities.push(community(
            0,
            &["root_a.py", "root_b.py", "root_c.py", "root_d.py"],
        ));

        // Duplicate-area community targeting `pkg000` with high member count:
        // second community for `pkg000` must be backfilled without losing a slot.
        for name in ["pkg000/dup_a.py", "pkg000/dup_b.py", "pkg000/dup_c.py"] {
            extractions.push(extract_file(name, "def d(): pass\n"));
        }
        communities.push(community(
            1,
            &["pkg000/dup_a.py", "pkg000/dup_b.py", "pkg000/dup_c.py"],
        ));

        for i in 0..unique_count {
            let a = format!("pkg{i:03}/a.py");
            let b = format!("pkg{i:03}/b.py");
            extractions.push(extract_file(&a, "def a(): pass\n"));
            extractions.push(extract_file(&b, "def b(): pass\n"));
            communities.push(CommunityReport {
                community_id: (i + 2) as u32,
                name: format!("community-{}", i + 2),
                members: vec![a, b],
                cohesion_score: 0.5,
            });
        }

        let mut analysis = empty_analysis();
        analysis.communities = communities;

        // Lean manifest remains capped at SUBSYSTEM_CAP (20).
        let lean = lean_manifest(&extractions, &analysis, freshness());
        assert_eq!(lean.subsystems.len(), SUBSYSTEM_CAP);

        // Consumer manifest decouples from lean_manifest and backfills to CONSUMER_SUBSYSTEM_CAP.
        let value = consumer_json(&extractions, &analysis, &[]);
        let subs = value["subsystems"].as_array().expect("subsystems");
        assert_eq!(subs.len(), CONSUMER_SUBSYSTEM_CAP);
        assert!(subs.len() > lean.subsystems.len());
        let meta = &value["liveness_meta"]["subsystems"];
        assert_eq!(meta["shown"], CONSUMER_SUBSYSTEM_CAP);
        assert_eq!(meta["dropped_no_area"], 1);
        assert_eq!(meta["truncated"], true);

        // Every emitted area is unique and non-root.
        let areas: BTreeSet<&str> = subs.iter().filter_map(|s| s["area"].as_str()).collect();
        assert_eq!(areas.len(), CONSUMER_SUBSYSTEM_CAP);
        assert!(!areas.contains("."));
    }

    /// The map and the architecture pass pick a community's area by one rule:
    /// `{main.py, svc/a.py, svc/b.py}` is `svc` in both, so `svc`'s coupling
    /// to `lib` is measured rather than published as `isolated`. Past twenty
    /// areas every emitted area still has its own architecture record.
    #[test]
    fn every_emitted_subsystem_is_measured_by_the_architecture_pass() {
        let mut extractions = vec![
            extract_file("main.py", "def main(): pass\n"),
            extract_file("svc/a.py", "def a(): pass\n"),
            extract_file("svc/b.py", "def b(): pass\n"),
            extract_file("lib/l.py", "def l(): pass\n"),
        ];
        let mut communities = vec![
            community(0, &["main.py", "svc/a.py", "svc/b.py"]),
            community(1, &["lib/l.py"]),
        ];
        for i in 0..21u32 {
            let path = format!("pkg{i:02}/m.py");
            extractions.push(extract_file(&path, "def m(): pass\n"));
            communities.push(community(i + 2, &[path.as_str()]));
        }
        let mut analysis = empty_analysis();
        analysis.communities = communities;
        let edges = vec![ResolvedEdge {
            source_file: "svc/a.py".to_string(),
            target_file: "lib/l.py".to_string(),
            source_symbol: "svc/a.py::a".to_string(),
            target_symbol: "lib/l.py::l".to_string(),
            edge_kind: EdgeKind::Calls,
            confidence: Confidence::DETERMINISTIC,
            resolution: None,
            details: None,
            evidence: None,
        }];

        let arch =
            devmap_analyze::analyze_architecture(&extractions, &edges, &analysis.communities);
        let value = consumer_json(&extractions, &analysis, &edges);
        let subs = value["subsystems"].as_array().expect("subsystems");
        assert_eq!(subs.len(), 23, "{subs:?}");
        for sub in subs {
            let area = sub["area"].as_str().expect("area");
            assert!(
                arch.subsystem(area).is_some(),
                "emitted area {area} has no architecture record"
            );
        }

        let svc = subs.iter().find(|s| s["area"] == "svc").expect("svc");
        assert_ne!(svc["layer"], "isolated", "{svc}");
        assert_eq!(svc["downstream"], json!(["lib"]), "{svc}");
        let lib = subs.iter().find(|s| s["area"] == "lib").expect("lib");
        assert_eq!(lib["upstream"], json!(["svc"]), "{lib}");
    }

    #[test]
    fn consumer_manifest_subsystem_ordering_is_byte_identical_across_input_permutations() {
        let extractions = vec![
            extract_file("alpha/a.py", "def a(): pass\n"),
            extract_file("alpha/b.py", "def b(): pass\n"),
            extract_file("beta/a.py", "def a(): pass\n"),
            extract_file("beta/b.py", "def b(): pass\n"),
            extract_file("gamma/a.py", "def a(): pass\n"),
            extract_file("gamma/test_a.py", "def test_a(): pass\n"),
        ];
        let c1 = community(1, &["alpha/a.py", "alpha/b.py"]);
        let c2 = community(2, &["beta/a.py", "beta/b.py"]);
        let c3 = community(3, &["gamma/a.py", "gamma/test_a.py"]);

        let mut analysis_a = empty_analysis();
        analysis_a.communities = vec![c1.clone(), c2.clone(), c3.clone()];
        let mut analysis_b = empty_analysis();
        analysis_b.communities = vec![c3, c2, c1];

        let fresh = freshness();
        let (_, json_a) =
            generate_manifest_with_edges(&extractions, &analysis_a, fresh.clone(), &[], None);
        let (_, json_b) = generate_manifest_with_edges(&extractions, &analysis_b, fresh, &[], None);
        assert_eq!(
            json_a, json_b,
            "consumer manifest must be byte-identical regardless of community input order"
        );
    }

    #[test]
    fn area_adjacency_projects_two_hop_contract_couplings_without_raw_prefixes() {
        use devmap_resolve::model::Resolution;
        use std::sync::Arc;

        let go_file = "backend/go_orchestrator/dc/example/wire_contract_test.go";
        let rust_file = "rust/example-cli/tests/cli_json_contract.rs";
        let contract = "contract:protocols/example/wire.v1.json";

        let lookup_areas = vec![
            "backend/go_orchestrator/dc/example".to_string(),
            "rust/example-cli".to_string(),
        ];
        let file_paths: BTreeSet<&str> = [go_file, rust_file].into_iter().collect();
        let edges = vec![
            ResolvedEdge::resolved(
                contract.to_string(),
                contract.to_string(),
                contract.to_string(),
                contract.to_string(),
                EdgeKind::Defines,
                Arc::new(Resolution::Structural {
                    target_symbol: contract.to_string(),
                    target_file: contract.to_string(),
                }),
                None,
            ),
            ResolvedEdge::resolved(
                go_file.to_string(),
                contract.to_string(),
                go_file.to_string(),
                contract.to_string(),
                EdgeKind::DependsOn,
                Arc::new(Resolution::Structural {
                    target_symbol: contract.to_string(),
                    target_file: contract.to_string(),
                }),
                None,
            ),
            ResolvedEdge::resolved(
                rust_file.to_string(),
                contract.to_string(),
                rust_file.to_string(),
                contract.to_string(),
                EdgeKind::DependsOn,
                Arc::new(Resolution::Structural {
                    target_symbol: contract.to_string(),
                    target_file: contract.to_string(),
                }),
                None,
            ),
        ];

        let coupling = area_adjacency(&lookup_areas, &file_paths, &edges);
        assert_eq!(coupling.unresolved_endpoints, 0);
        assert!(
            coupling.adjacency["backend/go_orchestrator/dc/example"]
                .contains_key("rust/example-cli"),
            "Go area must list Rust area as neighbor: {:?}",
            coupling.adjacency
        );
        assert!(
            coupling.adjacency["rust/example-cli"]
                .contains_key("backend/go_orchestrator/dc/example"),
            "Rust area must list Go area as neighbor: {:?}",
            coupling.adjacency
        );
        for (area, neighbors) in &coupling.adjacency {
            assert!(!area.starts_with("contract:"), "raw prefix leaked: {area}");
            for n in neighbors.keys() {
                assert!(!n.starts_with("contract:"), "raw prefix leaked: {n}");
            }
        }
        assert!(
            coupling.handoffs["backend/go_orchestrator/dc/example"]
                .contains_key(&(go_file, rust_file)),
            "handoff must project to concrete indexed member files: {:?}",
            coupling.handoffs
        );
        assert!(
            coupling.handoffs["rust/example-cli"].contains_key(&(rust_file, go_file)),
            "symmetric handoff must project to concrete indexed member files: {:?}",
            coupling.handoffs
        );
        assert!(
            coupling.contract_handoffs["backend/go_orchestrator/dc/example"]
                .contains(&(go_file, rust_file)),
            "contract handoff must be recorded for prioritization"
        );
    }

    /// One contract shared by many directories must not project every pair of
    /// them. Only displayed areas are read back, so only their side of each
    /// pair is aggregated, and each keeps its true partner count.
    #[test]
    fn a_widely_shared_contract_projects_only_displayed_areas() {
        use devmap_resolve::model::Resolution;
        use std::sync::Arc;

        const DIRS: usize = 300;
        let contract = "contract:protocols/shared/wire.v1.json";
        let files: Vec<String> = (0..DIRS).map(|i| format!("pkg{i:03}/use.go")).collect();
        let lookup_areas = vec!["pkg000".to_string(), "pkg001".to_string()];
        let file_paths: BTreeSet<&str> = files.iter().map(String::as_str).collect();
        let edges: Vec<ResolvedEdge> = files
            .iter()
            .map(|file| {
                ResolvedEdge::resolved(
                    file.clone(),
                    contract.to_string(),
                    file.clone(),
                    contract.to_string(),
                    EdgeKind::DependsOn,
                    Arc::new(Resolution::Structural {
                        target_symbol: contract.to_string(),
                        target_file: contract.to_string(),
                    }),
                    None,
                )
            })
            .collect();

        let coupling = area_adjacency(&lookup_areas, &file_paths, &edges);
        let displayed: BTreeSet<&str> = lookup_areas.iter().map(String::as_str).collect();
        for (name, keys) in [
            ("adjacency", coupling.adjacency.keys().collect::<Vec<_>>()),
            ("handoffs", coupling.handoffs.keys().collect()),
            (
                "contract_handoffs",
                coupling.contract_handoffs.keys().collect(),
            ),
        ] {
            assert!(
                keys.iter().all(|area| displayed.contains(area.as_str())),
                "{name} materialized {} areas the map cannot emit",
                keys.iter()
                    .filter(|a| !displayed.contains(a.as_str()))
                    .count()
            );
        }
        for area in &lookup_areas {
            assert_eq!(
                coupling.adjacency[area].len(),
                DIRS - 1,
                "{area} keeps every contract partner"
            );
            assert_eq!(coupling.handoffs[area].len(), DIRS - 1);
            assert_eq!(coupling.contract_handoffs[area].len(), DIRS - 1);
        }
        assert_eq!(coupling.adjacency["pkg000"]["pkg001"], 1);
        assert!(coupling.handoffs["pkg001"].contains_key(&("pkg001/use.go", "pkg000/use.go")));
    }

    #[test]
    fn contract_handoff_survives_subsystem_handoff_cap() {
        use devmap_resolve::model::Resolution;
        use std::sync::Arc;

        let mut extractions = vec![
            extract_file("go/svc/main.go", "package svc\nfunc Main() {}\n"),
            extract_file("rust/cli/main.rs", "fn main() {}\n"),
        ];
        let mut edges = Vec::new();
        // Add more than SUBSYSTEM_HANDOFF_CAP high-weight intra-language handoffs
        // leaving `go/svc` to `go/util`.
        for i in 0..(SUBSYSTEM_HANDOFF_CAP + 4) {
            let target = format!("go/util/helper_{i:02}.go");
            extractions.push(extract_file(&target, "package util\nfunc H() {}\n"));
            for _ in 0..5 {
                edges.push(ResolvedEdge::resolved(
                    "go/svc/main.go".to_string(),
                    target.clone(),
                    "go/svc/main.go".to_string(),
                    target.clone(),
                    EdgeKind::Calls,
                    Arc::new(Resolution::Structural {
                        target_symbol: target.clone(),
                        target_file: target.clone(),
                    }),
                    None,
                ));
            }
        }
        // Add a single shared contract connecting `go/svc/main.go` and `rust/cli/main.rs`.
        let contract = "contract:protocols/example/wire.v1.json".to_string();
        for endpoint in ["go/svc/main.go", "rust/cli/main.rs"] {
            edges.push(ResolvedEdge::resolved(
                endpoint.to_string(),
                contract.clone(),
                endpoint.to_string(),
                contract.clone(),
                EdgeKind::DependsOn,
                Arc::new(Resolution::Structural {
                    target_symbol: contract.clone(),
                    target_file: contract.clone(),
                }),
                None,
            ));
        }

        let mut analysis = empty_analysis();
        analysis.communities = vec![
            CommunityReport {
                community_id: 0,
                name: "go-svc".to_string(),
                members: vec!["go/svc/main.go".to_string()],
                cohesion_score: 1.0,
            },
            CommunityReport {
                community_id: 1,
                name: "rust-cli".to_string(),
                members: vec!["rust/cli/main.rs".to_string()],
                cohesion_score: 1.0,
            },
        ];

        let value = consumer_json(&extractions, &analysis, &edges);
        let go_sub = value["subsystems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["area"] == "go/svc")
            .expect("go/svc subsystem");
        let handoffs: Vec<&str> = go_sub["handoff_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(handoffs.len(), SUBSYSTEM_HANDOFF_CAP);
        assert!(
            handoffs.contains(&"go/svc/main.go -> rust/cli/main.rs"),
            "contract-mediated handoff must survive SUBSYSTEM_HANDOFF_CAP: {handoffs:?}"
        );
    }

    #[test]
    fn wired_to_seam_edges_couple_subsystems_neighbors_handoffs_and_dependents() {
        assert!(is_area_coupling(EdgeKind::WiredTo));

        let edges = vec![devmap_resolve::model::ResolvedEdge::resolved(
            "backend/dc/devmap/devmap.go".into(),
            "rust/devmap-cli/src/main.rs".into(),
            "backend/dc/devmap/devmap.go::Invoke".into(),
            "rust/devmap-cli/src/main.rs".into(),
            EdgeKind::WiredTo,
            std::sync::Arc::new(devmap_resolve::model::Resolution::UniqueNamespaced {
                target_symbol: "rust/devmap-cli/src/main.rs".into(),
                target_file: "rust/devmap-cli/src/main.rs".into(),
            }),
            Some("process_invocation:devmap".into()),
        )];

        let (deps, _) = build_dependents(&edges);
        assert_eq!(
            deps.get("rust/devmap-cli/src/main.rs"),
            Some(&vec!["backend/dc/devmap/devmap.go".to_string()]),
            "build_dependents must include EdgeKind::WiredTo callers"
        );

        let lookup_areas = vec![
            "backend/dc/devmap".to_string(),
            "rust/devmap-cli/src".to_string(),
        ];
        let file_paths: BTreeSet<&str> =
            ["backend/dc/devmap/devmap.go", "rust/devmap-cli/src/main.rs"]
                .into_iter()
                .collect();
        let coupling = area_adjacency(&lookup_areas, &file_paths, &edges);
        assert_eq!(
            coupling
                .adjacency
                .get("backend/dc/devmap")
                .and_then(|m| m.get("rust/devmap-cli/src"))
                .copied(),
            Some(1),
            "WiredTo seam edge must couple Go and Rust areas symmetrically: {:?}",
            coupling.adjacency
        );
        assert_eq!(
            coupling
                .adjacency
                .get("rust/devmap-cli/src")
                .and_then(|m| m.get("backend/dc/devmap"))
                .copied(),
            Some(1),
            "WiredTo seam edge must couple Rust and Go areas symmetrically: {:?}",
            coupling.adjacency
        );
        assert_eq!(
            coupling
                .handoffs
                .get("backend/dc/devmap")
                .and_then(|m| m.get(&("backend/dc/devmap/devmap.go", "rust/devmap-cli/src/main.rs")))
                .copied(),
            Some(1),
            "WiredTo seam edge must record directed file handoff: {:?}",
            coupling.handoffs
        );
    }
}
