//! Canonical Draft 2020-12 JSON Schema generator for `devmap --json` stdio contracts.
//!
//! Emits byte-identical schemas to both `protocols/devmap/stdio.v1.schema.json`
//! and `backend/contracts/devmap.stdio.v1.schema.json`. Re-generate with:
//! `DC_UPDATE_SCHEMA=1 cargo test -p devmap-cli --bin devmap stdio_schema_matches_rust_types`

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Serialize;

use crate::commands::build::UnchangedBuildResponse;

#[derive(Debug, Serialize, JsonSchema)]
struct DiscoveryRefusalsDto {
    total: usize,
    shown: usize,
    items: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BuildResponseDto {
    generation_id: u32,
    files_indexed: usize,
    files_resolved: usize,
    symbols: usize,
    edges: usize,
    communities: usize,
    dead_candidates: usize,
    discovery_refused_files: usize,
    discovery_refusals: DiscoveryRefusalsDto,
    over_limit_files: Vec<serde_json::Value>,
    parse_budget: serde_json::Value,
    parse_failed_files: Vec<serde_json::Value>,
    resolution_budget: Vec<serde_json::Value>,
    resolution_rate: serde_json::Value,
    file_progress: serde_json::Value,
    timings: serde_json::Value,
    progress_output: serde_json::Value,
    lsp: Option<serde_json::Value>,
    manifest: Option<serde_json::Value>,
    unresolved_builtin: usize,
    unresolved_calls: usize,
    unresolved_external: usize,
    unresolved_host_global: usize,
    unresolved_local_binding: usize,
    unresolved_member: usize,
    unresolved_module_path: usize,
    unresolved_no_namesake: usize,
    unresolved_unattributed: usize,
    unresolved_uninferred_receiver: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct StatusResponseDto {
    host_contract_version: u32,
    binary_version: String,
    schema_relation: String,
    reader_ready: bool,
    query_ready: bool,
    schema_outdated: bool,
    schema_version: Option<u32>,
    expected_schema_version: u32,
    db_path: String,
    generation_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edge_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_fresh: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_freshness: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_freshness_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    analyzer_freshness: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rebuild_required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rebuild_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_index_damaged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantined_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantined_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edge_confidence_mismatches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edge_resolution_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_rule_set: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_stamp_current: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifacts: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_refused: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_gaps: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution_rate: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_log_warning: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SearchResponseDto {
    repository: serde_json::Value,
    items: Vec<serde_json::Value>,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DeadResponseDto {
    repository: serde_json::Value,
    items: Vec<serde_json::Value>,
    dead_clusters: Vec<serde_json::Value>,
    excluded: serde_json::Value,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DepsResponseDto {
    repository: serde_json::Value,
    items: Vec<serde_json::Value>,
    rungs: serde_json::Value,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct NeighborsResponseDto {
    repository: serde_json::Value,
    neighbors: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ManifestResponseDto {
    generation_id: u32,
    output: String,
    graph_output: String,
    compact_graph_output: Option<String>,
    artifacts_unchanged: bool,
    freshness_source: String,
    freshness_unavailable_reason: Option<String>,
    guides: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ExploreResponseDto {
    repository: serde_json::Value,
    query: String,
    limit: usize,
    definitions: serde_json::Value,
    blast_radius: serde_json::Value,
    budget: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ImpactResponseDto {
    repository: serde_json::Value,
    items: Vec<serde_json::Value>,
    rungs: serde_json::Value,
    unresolved_namesakes: serde_json::Value,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct TraceResponseDto {
    repository: serde_json::Value,
    items: Vec<serde_json::Value>,
    rungs: serde_json::Value,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AffectedResponseDto {
    repository: serde_json::Value,
    targets: Vec<String>,
    blast_radius: serde_json::Value,
    tests: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AskResponseDto {
    repository: serde_json::Value,
    files: Vec<serde_json::Value>,
    related_tests: serde_json::Value,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BlastResponseDto {
    repository: serde_json::Value,
    change: String,
    complete: bool,
    changed_files: Vec<serde_json::Value>,
    files: Vec<serde_json::Value>,
    impacted: Vec<serde_json::Value>,
    modules: Vec<serde_json::Value>,
    owners: Vec<serde_json::Value>,
    seeds: Vec<serde_json::Value>,
    tests: Vec<serde_json::Value>,
    unattributed: Vec<serde_json::Value>,
    unavailable: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct IntegrateReportDto {
    host: String,
    scope: String,
    guides: Vec<serde_json::Value>,
    skills_written: Vec<serde_json::Value>,
    skills_differing: Vec<serde_json::Value>,
    skills_withheld: Option<serde_json::Value>,
    global_mcp: Vec<serde_json::Value>,
    project_mcp: Vec<serde_json::Value>,
    hooks: Vec<serde_json::Value>,
    servers: Vec<serde_json::Value>,
    kept_foreign: Vec<serde_json::Value>,
    notes: Vec<serde_json::Value>,
    dry_run: bool,
    check: bool,
    check_ok: bool,
    servers_only: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RemoveReportDto {
    host: String,
    scope: String,
    removed: Vec<serde_json::Value>,
    notes: Vec<serde_json::Value>,
    dry_run: bool,
    check: bool,
    check_ok: bool,
    servers_only: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AgentsInstallResponseDto {
    written: Vec<String>,
    differing: Vec<String>,
    managed: Vec<String>,
    receipt: String,
    check_ok: bool,
    dry_run: bool,
    check: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SuspectsResponseDto {
    repository: serde_json::Value,
    symptom: String,
    complete: bool,
    cone_size: usize,
    blamed_symbols: usize,
    suspects: Vec<serde_json::Value>,
    unavailable: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SkeletonResponseDto {
    repository: serde_json::Value,
    file: String,
    presence: String,
    items: Vec<serde_json::Value>,
    shown: usize,
    total: usize,
    truncated: bool,
    resolution: String,
    source_freshness: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct LiteralsResponseDto {
    repository: serde_json::Value,
    query: String,
    exact: bool,
    items: Vec<serde_json::Value>,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DocDriftResponseDto {
    repository: serde_json::Value,
    available: bool,
    checked: serde_json::Value,
    skipped: serde_json::Value,
    default_excludes: Vec<String>,
    docs_excluded_by_default: usize,
    docs_scanned: usize,
    docs_total: usize,
    references: usize,
    findings: Vec<serde_json::Value>,
    shown: usize,
    total: usize,
    hidden: usize,
    truncated: bool,
    tokens_used: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RoutesResponseDto {
    repository: serde_json::Value,
    count: usize,
    routes: Vec<serde_json::Value>,
    capabilities: serde_json::Value,
    scan: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ApiImpactResponseDto {
    repository: serde_json::Value,
    route: String,
    found: bool,
    risk: String,
    risk_reason: String,
    consumers: Vec<serde_json::Value>,
    shape_mismatches: Vec<serde_json::Value>,
    scan: serde_json::Value,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CypherResponseDto {
    repository: serde_json::Value,
    ok: bool,
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shown: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_requested: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_applied: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_capped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PreviewResponseDto {
    repository: serde_json::Value,
    file_path: String,
    file_is_indexed: bool,
    parse_status: String,
    delta_available: bool,
    compared_against: String,
    ambiguous_callers: usize,
    bodies_not_compared: usize,
    broken_callers: serde_json::Value,
    symbols: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SeedSyncDeltaDto {
    synced_files: usize,
    deleted_files: usize,
    cleaned_files: usize,
    rebased_to_standalone: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SeedRetiredLeaseDto {
    retired_stale_lease: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SeedStackedDto {
    mode: String,
    root: String,
    source: String,
    generation_id: u32,
    base_dir: String,
    base_sqlite_path: String,
    synced_files: usize,
    deleted_files: usize,
    rebased_to_standalone: Option<serde_json::Value>,
    elapsed_ms: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SeedGcBasesDto {
    removed_generations: Vec<serde_json::Value>,
    retained_generations: Vec<serde_json::Value>,
}

#[allow(dead_code)]
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum SeedResponseDto {
    SyncDelta(SeedSyncDeltaDto),
    RetiredStaleLease(SeedRetiredLeaseDto),
    Stacked(SeedStackedDto),
    GcBases(SeedGcBasesDto),
}

#[derive(Debug, Serialize, JsonSchema)]
struct DoctorResponseDto {
    version: String,
    store_path: String,
    schema_version: Option<u32>,
    expected_schema_version: u32,
    code_graph_schema_version: u32,
    linked_grammar_count: usize,
    edge_confidence_mismatches: usize,
    build: serde_json::Value,
    git: serde_json::Value,
    binaries: Vec<serde_json::Value>,
    mcp_registrations: serde_json::Value,
    agent_tool_gaps: Vec<serde_json::Value>,
    agent_tools_warning: Option<String>,
    binary_skew_warning: Option<String>,
    duplicate_mcp_registration_warning: Option<String>,
    edge_confidence_warning: Option<String>,
    hooks_marker_dir_warning: Option<String>,
    host_command_defect_warning: Option<String>,
    missing_binary_warning: Option<String>,
    plugin_cleanup_note: Option<String>,
    plugin_warning: Option<String>,
    post_tool_use_matcher_warning: Option<String>,
    profile_hooks_warning: Option<String>,
    session_log_warning: Option<String>,
    skills_receipt_warning: Option<String>,
    stale_server_warning: Option<String>,
    stray_state_warning: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PathsResponseDto {
    version: String,
    root: String,
    workspace: String,
    state_dir: String,
    state_dir_exists: bool,
    db_path: String,
    store_exists: bool,
    sqlite_store_exists: bool,
    stacked_exists: bool,
    stack_lease_path: String,
    repo_map: String,
    code_graph: String,
    plugin_dir: String,
    build: serde_json::Value,
    binaries: Vec<serde_json::Value>,
    agent_tool_gaps: Vec<serde_json::Value>,
    agent_tools_warning: Option<String>,
    binary_skew_warning: Option<String>,
    duplicate_mcp_registration_warning: Option<String>,
    missing_binary_warning: Option<String>,
    plugin_cleanup_note: Option<String>,
    plugin_warning: Option<String>,
    stale_server_warning: Option<String>,
    stray_state_warning: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ClonesResponseDto {
    repository: serde_json::Value,
    groups: serde_json::Value,
    signed_symbols: usize,
    unsigned_symbols: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct VersionResponseDto {
    ok: bool,
    id: String,
    component: String,
    version: String,
    store_schema: u32,
    code_graph_schema: u32,
    build: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ErrorEnvelopeDto {
    error: String,
    diagnostic_context: serde_json::Value,
    progress_output: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    timings: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DevmapCommandsSchema<'a> {
    build: BuildResponseDto,
    build_unchanged: UnchangedBuildResponse<'a>,
    status: StatusResponseDto,
    search: SearchResponseDto,
    dead: DeadResponseDto,
    deps: DepsResponseDto,
    neighbors: NeighborsResponseDto,
    manifest: ManifestResponseDto,
    explore: ExploreResponseDto,
    impact: ImpactResponseDto,
    trace: TraceResponseDto,
    affected: AffectedResponseDto,
    ask: AskResponseDto,
    blast: BlastResponseDto,
    integrate: IntegrateReportDto,
    integrate_remove: RemoveReportDto,
    agents_install: AgentsInstallResponseDto,
    suspects: SuspectsResponseDto,
    skeleton: SkeletonResponseDto,
    literals: LiteralsResponseDto,
    doc_drift: DocDriftResponseDto,
    routes: RoutesResponseDto,
    api_impact: ApiImpactResponseDto,
    cypher: CypherResponseDto,
    preview: PreviewResponseDto,
    seed: SeedResponseDto,
    doctor: DoctorResponseDto,
    paths: PathsResponseDto,
    clones: ClonesResponseDto,
    version: VersionResponseDto,
    error_envelope: ErrorEnvelopeDto,
}

/// Root schema document for `devmap` stdio JSON contracts (v1).
#[derive(Debug, Serialize, JsonSchema)]
struct DevmapStdioV1Contract<'a> {
    commands: DevmapCommandsSchema<'a>,
}

fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json(v)))
                .collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}

fn render_schema_document() -> String {
    let settings = schemars::generate::SchemaSettings::draft2020_12();
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<DevmapStdioV1Contract<'static>>();
    let mut value = serde_json::to_value(schema).expect("schema serializes to JSON");
    if let serde_json::Value::Object(ref mut obj) = value {
        obj.insert(
            "$id".into(),
            serde_json::Value::String(
                "https://devcouncil.vbcr.dev/schemas/devmap.stdio.v1.schema.json".into(),
            ),
        );
        obj.insert(
            "title".into(),
            serde_json::Value::String("DevCouncil devmap stdio v1 contract".into()),
        );
        obj.insert(
            "description".into(),
            serde_json::Value::String(
                "Generated from devmap-cli Rust wire types. Additive-only within v1.".into(),
            ),
        );
    }
    let canonical = canonicalize_json(value);
    let mut rendered =
        serde_json::to_string_pretty(&canonical).expect("canonical schema renders to JSON");
    rendered.push('\n');
    rendered
}

#[test]
fn stdio_schema_matches_rust_types() {
    let rendered = render_schema_document();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root")
        .to_path_buf();
    let targets = [
        repo_root.join("protocols/devmap/stdio.v1.schema.json"),
        repo_root.join("backend/contracts/devmap.stdio.v1.schema.json"),
    ];
    let update = std::env::var_os("DC_UPDATE_SCHEMA").is_some();
    for path in &targets {
        if update {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create schema parent dir");
            }
            std::fs::write(path, &rendered).expect("write schema file");
        } else {
            let committed = std::fs::read_to_string(path).unwrap_or_else(|err| {
                panic!(
                    "missing schema {}: {err} (run with DC_UPDATE_SCHEMA=1 to regenerate)",
                    path.display()
                )
            });
            assert_eq!(
                committed,
                rendered,
                "schema drift in {} (run DC_UPDATE_SCHEMA=1 cargo test -p devmap-cli --bin devmap stdio_schema_matches_rust_types)",
                path.display()
            );
        }
    }
}
