//! Transport-free DevMap MCP contract shared across `devmap-serve` and
//! `waylode-mcp`.
//!
//! Owns the canonical tool list (`TOOLS`, `TOOL_NAMES`, `CORE_TOOL_NAMES`),
//! [`ToolSet`] selection, `ToolSet`-aware production instructions,
//! disambiguated tool descriptions with uniform Cursor multi-tab `repo_path` /
//! `repository.root` guidance, and canonical JSON input schemas (`schemas.json`).
//!
//! Intentionally depends only on `serde` and `serde_json` (zero HTTP or async
//! runtime dependencies) so downstream consumers can vendor it without pulling
//! `tokio` or `hyper`.

use std::sync::OnceLock;

use serde_json::{Map, Value};

/// The declared tool surface, as `(mcp tool name, ipc cmd tag)`.
///
/// A single array so the two lists cannot fall out of step: `tool_specs` builds
/// its entries from it and `to_ipc_command` resolves through it, so a tool that
/// is declared is by construction a tool that can be called. Ordered, not a
/// hash map — `tools/list` output is a wire artifact and must stay deterministic.
pub const TOOLS: &[(&str, &str)] = &[
    ("devmap_status", "status"),
    ("devmap_search", "search"),
    ("devmap_ask", "ask"),
    ("devmap_ask_evidence", "ask_evidence"),
    ("devmap_dependencies", "deps"),
    ("devmap_impact", "impact"),
    ("devmap_trace", "trace"),
    ("devmap_neighbors", "neighbors"),
    ("devmap_dead_symbols", "dead"),
    ("devmap_skeleton", "skeleton"),
    ("devmap_clones", "clones"),
    ("devmap_bloat", "bloat"),
    ("devmap_intel", "intel"),
    ("devmap_diagnostics", "diagnostics"),
    ("devmap_preview", "preview"),
    ("devmap_explore", "explore"),
    ("devmap_literals", "literals"),
    ("devmap_doc_drift", "doc_drift"),
    ("devmap_arch_check", "arch_check"),
    ("devmap_affected_tests", "affected"),
    ("devmap_suspects", "suspects"),
    ("devmap_blast", "blast"),
    ("devmap_routes", "routes"),
    ("devmap_api_impact", "api_impact"),
    ("devmap_cypher", "cypher"),
    ("devmap_workspace_search", "workspace_search"),
    ("devmap_workspace_links", "workspace_links"),
    ("devmap_federate_impact", "federate_impact"),
    ("devmap_architecture", "architecture"),
    ("devmap_semantic_conflicts", "semantic_conflicts"),
    ("devmap_workspace_clones", "workspace_clones"),
    ("devmap_workspace_dead", "workspace_dead"),
];

/// The declared tool names, in published order.
pub const TOOL_NAMES: &[&str] = &{
    let mut names = [""; TOOLS.len()];
    let mut index = 0;
    while index < TOOLS.len() {
        names[index] = TOOLS[index].0;
        index += 1;
    }
    names
};

/// The tools a server lists in `tools/list` and answers in `tools/call`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolSet {
    /// Every tool in [`TOOL_NAMES`].
    #[default]
    All,
    /// [`CORE_TOOL_NAMES`]: the navigation questions the agent guide names,
    /// plus status for an index that answers nothing.
    Core,
}

/// The tools [`ToolSet::Core`] serves. Every one is in [`TOOL_NAMES`].
/// Bounded to 11 tools (navigation, status, architecture, and structural
/// diagnostics) to respect the per-session prompt token budget.
pub const CORE_TOOL_NAMES: &[&str] = &[
    "devmap_status",
    "devmap_search",
    "devmap_ask_evidence",
    "devmap_impact",
    "devmap_explore",
    "devmap_trace",
    "devmap_affected_tests",
    "devmap_architecture",
    "devmap_diagnostics",
    "devmap_dead_symbols",
    "devmap_clones",
];

impl ToolSet {
    /// Whether this set lists and answers `name`.
    pub fn serves(self, name: &str) -> bool {
        match self {
            Self::All => TOOL_NAMES.contains(&name),
            Self::Core => CORE_TOOL_NAMES.contains(&name),
        }
    }
}

/// Production instructions for [`ToolSet::Core`].
pub const INSTRUCTIONS_CORE: &str =
    "DevMap answers code-structure questions from a local index. Pass \
absolute repo_path on every call and verify repository.root (Cursor shares one process across \
tabs).\n\
Core tools: devmap_search (name), devmap_ask_evidence (behavior+source+tests), devmap_explore \
(symbol+neighborhood), devmap_impact (callers), devmap_trace (call paths), devmap_affected_tests \
(tests), devmap_architecture (layers, subsystems), devmap_dead_symbols (unused code), \
devmap_clones (duplicate bodies), devmap_diagnostics (dead code, clones, graph health).\n\
Check truncated and walk_incomplete before treating empty results as absence; if answers are \
empty or missing, inspect devmap_status and read source files directly.";

/// Production instructions for [`ToolSet::All`].
pub const INSTRUCTIONS_ALL: &str = "DevMap queries a local code index. Pass absolute repo_path on \
every call and check repository.root (Cursor shares one process across tabs).\n\
Tools:\n\
- Navigation: devmap_search (name), devmap_literals (strings), devmap_skeleton (outline), \
devmap_ask (behavior hits) vs devmap_ask_evidence (hits+source+tests), devmap_explore \
(neighborhood), devmap_dependencies (outbound), devmap_trace (call paths), \
devmap_architecture (layers, subsystems).\n\
- Impact: devmap_impact (callers), devmap_neighbors (batch callers+callees), \
devmap_affected_tests (tests), devmap_preview (unsaved edit).\n\
- Diff/audit: devmap_blast (diff/line impact), devmap_suspects (regression commits), \
devmap_dead_symbols, devmap_clones, devmap_diagnostics, devmap_bloat, devmap_intel, \
devmap_semantic_conflicts (branch/worktree overlap), devmap_doc_drift, devmap_cypher.\n\
- Routes: devmap_routes, devmap_api_impact.\n\
- Workspace: devmap_workspace_search, devmap_workspace_links, devmap_federate_impact.\n\
Check truncated and walk_incomplete before reading empty results as absence; if empty or \
missing, inspect devmap_status and read source files directly.";

/// Return the production MCP server instructions for `tool_set`.
pub fn instructions_for(tool_set: ToolSet) -> &'static str {
    match tool_set {
        ToolSet::All => INSTRUCTIONS_ALL,
        ToolSet::Core => INSTRUCTIONS_CORE,
    }
}

/// Uniform Cursor multi-tab warning appended to every tool description.
pub const REPO_PATH_WARNING: &str = "Always pass `repo_path` with the absolute repository path and check `repository.root` in the answer — Cursor shares one process across tabs.";

/// Tool prose that a host may cache independently of `inputSchema`.
///
/// Ensures every tool description carries the full `repo_path`,
/// `repository.root`, and Cursor multi-tab warning uniformly.
pub fn with_repo_path_guidance(description: &str) -> String {
    if description.contains("repository.root")
        && description.contains("repo_path")
        && description.contains("Cursor")
    {
        description.to_string()
    } else {
        format!("{description} {REPO_PATH_WARNING}")
    }
}

/// Raw canonical JSON input schemas keyed by MCP tool name.
pub const SCHEMAS_JSON: &str = include_str!("schemas.json");

fn parsed_schemas() -> &'static Map<String, Value> {
    static SCHEMAS: OnceLock<Map<String, Value>> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        serde_json::from_str::<Value>(SCHEMAS_JSON)
            .expect("embedded schemas.json must be valid JSON")
            .as_object()
            .expect("embedded schemas.json must be a JSON object")
            .clone()
    })
}

/// Map an IPC command tag (e.g. `"deps"`) to its MCP tool name (`"devmap_dependencies"`).
pub fn tool_name_for_command(cmd: &str) -> Option<&'static str> {
    TOOLS
        .iter()
        .find(|(_, tag)| *tag == cmd)
        .map(|(name, _)| *name)
}

/// Map an MCP tool name (e.g. `"devmap_dependencies"`) to its IPC command tag (`"deps"`).
pub fn command_for_tool_name(name: &str) -> Option<&'static str> {
    TOOLS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, tag)| *tag)
}

/// Raw (pre-warning) disambiguated description for one IPC command tag.
pub fn raw_description_for_command(cmd: &str) -> &'static str {
    match cmd {
        "status" => {
            "Index health for this repository: generation id, node and edge counts, how \
many files are pending, any degraded reason, and the build-time resolution_rate (per-language \
attribution coverage). Call this first when another tool returns an empty or surprising answer — \
a zero node_count means the index is not built, which is a different fact from 'the symbol does \
not exist'. When resolution_rate is null the rate was not recorded; that is not a rate of zero."
        }
        "search" => {
            "Find symbols by name. This does not find string literals; use devmap_literals \
for a value such as an event action, IPC command or config key. Pass path, language and kind \
(or paths, languages and kinds) to narrow a common name such as record or run. The answer's \
scope echoes the filters that were applied, and total counts only matches that pass them."
        }
        "ask" => {
            "Plain-language find over the call graph returning ranked symbol pointers without \
source bodies. Seeds with TF-IDF over symbol names plus docstrings when present, then re-ranks \
with personalized PageRank over stored call edges. Use `devmap_ask` when you only want lightweight \
ranked locations; use `devmap_ask_evidence` instead when you want verbatim source excerpts and \
related tests packed in one call, and `devmap_search` (optionally with `semantic`) for a known \
name. A query that shares no terms with any name or docstring returns nothing — not the whole \
corpus at zero. Pass `paths` / `languages` to answer from one subtree or language only. Default \
`min_confidence` is the deterministic rung; lower it to include weaker edges. When every edge \
among the seeds sits below the floor, the answer is empty with a line that says the matches were \
withheld for confidence rather than absent."
        }
        "ask_evidence" => {
            "Plain-language behaviour query packed with verbatim source excerpts and related \
tests, so the first reads are already done. Prefer `devmap_ask_evidence` over `devmap_ask` when \
exploring unfamiliar behaviour and you want code + tests in one round trip; use `devmap_ask` when \
you only need lightweight ranked symbol pointers without source bodies, and `devmap_search` for a \
known name. Three quarters of `budget` go to the hits, in `devmap_ask`'s order; a hit whose lines \
an earlier hit already prints costs only its lead, so the pack holds every hit `devmap_ask` would \
at that budget and sometimes more. A quarter goes to `related_tests`: test files that reach the \
implementation hits over inbound call edges (depth 3), nearest first. The hits are grouped into \
`files` in rank order. Each unit has a `role`: `test` when its file is a test path or a test \
runner invokes it (`#[test]`, pytest `test_*`, JUnit `@Test`), else `implementation`; a file is \
`test` when its path is or all its units are. Each file lists its `units` in line order: the hit \
with its verbatim source, `qualified_name`, `calls` / `called_by` naming other hits joined by \
admitted call edges at the same `min_confidence`, and `contained_in` when its lines are already \
shown by an enclosing hit. Pass `path`/`paths` or `language`/`languages` to rank within one subtree or language; \
`related_tests` is then restricted to it too, and `scope.related_tests_outside_scope` counts what \
that left out."
        }
        "deps" => {
            "Direct outbound edges (imports, calls, references) from one file path or symbol \
name. Use `devmap_dependencies` for immediate outbound dependencies; use `devmap_trace` instead \
for multi-hop forward call paths or paths between two symbols (`from` -> `to`), and \
`devmap_neighbors` for both callers and callees across multiple targets. An empty list is \
complete: read `note` for the inbound edges it left out."
        }
        "impact" => {
            "Reverse inbound blast radius for one known symbol or file, walked to a depth cap. \
Use before deleting or changing a known symbol. Use `devmap_blast` instead for a git diff \
(`since`) or file line range (`at`), `devmap_neighbors` for batch callers+callees across up to 16 \
targets, and `devmap_explore` when searching by name and you also want source definitions and \
callees. `items` mixes every hop; pass layers=true to get `blast_radius` banded by distance, \
where depth 1 is the direct callers. `unresolved_namesakes` lists call sites that name the target \
but were not bound to it (untyped receiver, module loaded by file path) — candidates to verify, \
not callers. A result carrying walk_incomplete is a partial blast radius, not a complete one. \
`layers` is refused together with `min_rung` or `access_modes`: the distance bands are walked \
without those filters, so honouring both would return two halves that describe different graphs."
        }
        "trace" => {
            "Multi-hop forward call paths from a symbol, or connecting call paths between two \
symbols when `to` is supplied. Use `devmap_dependencies` instead for direct outbound edges \
(including imports and references) of a file or symbol, and `devmap_impact` for reverse (inbound) \
callers."
        }
        "neighbors" => {
            "Batch callers and callees for up to 16 known symbols or files in one exchange. \
Prefer this over separate `devmap_dependencies` + `devmap_impact` calls: it is one round trip and \
it detects when the index moved underneath the answer. Use `devmap_impact` instead for a layered \
reverse blast radius of one target, `devmap_blast` for a git diff or line range, and \
`devmap_explore` when searching by name and you also want source definitions."
        }
        "dead" => {
            "Dead-symbol candidates with per-row confidence — not one flat delete list. \
0.9 means no inbound evidence after the call walk *and* a language that has earned the confident \
tier against its labelled fixture and corpus record; any other language's would-be 0.9 row is \
published at 0.4 with a reason starting `confident_tier_unproven`. `only_ambiguous_callers`, \
unresolved-namesake, `external_supertype` / `object_literal_member` (something outside the graph \
may call it by name) and `exported_unreferenced` (an export the manifest or the language proves \
module-private) rows sit at 0.4 \
(unconfirmed); each 0.4 row's `evidence` counts the unbound sites naming it and gives the first \
`first_path`/`first_line` to check. `excluded` counts, per language, the uncalled symbols never \
examined — spared by visibility (`not_examined`) or by a recorded reason (`exempt`, `by_reason`) — \
so a short list over a mostly-exported corpus is not read as no dead code. \
`NoNamesake` sites are explained gaps in the unresolved ledger, not dead findings. \
Read `walk_incomplete` before treating an empty or short list as complete; a partial \
corpus caps findings below the confident tier. `items` comes from a one-hop inbound join, which \
cannot see a subsystem whose functions only call each other; `dead_clusters` is the component \
pass that can — groups of symbols reached by nothing outside the group. An empty \
`dead_clusters` is a finding (the pass ran and found none); an absent one means it was not \
measured, and `dead_clusters_incomplete` says why when the pass refused. \
`dead_clusters_truncated` counts clusters the producer's cap left out. `unreachable_files` lists \
files wholly inside abandoned cycles (present alongside `dead_clusters`, absent when refused or \
not measured). `unwired_candidates` lists production code files with no inbound production wiring, \
with `unwired_excluded` reporting how many files each gate excluded and `unwired_incomplete` \
explaining when the unwired scan is absent or dropped on a dirty stacked worktree. Pass `path`, \
`language`, `kind` (or `paths`, `languages`, `kinds`) and `min_confidence` to filter results."
        }
        "skeleton" => {
            "Definitions in one file as signature plus span — never the body. When a \
signature was not extracted the span is still returned and the row says so. An empty file \
and a path the index does not contain are different envelopes (`presence`: `indexed`, \
`empty`, `not_in_index`)."
        }
        "clones" => {
            "Duplicate, structurally similar, and near-duplicate code groups across symbols and sub-function AST blocks."
        }
        "architecture" => {
            "Architectural layers, subsystem boundaries, entry points, and cross-subsystem \
dependency edges from normalized store tables (merged with live worktree delta overlays). \
Filter by subsystem prefix, layer name, hierarchy depth, and token budget."
        }
        "bloat" => {
            "Oversized symbols and god files measured from persisted symbol spans and AST body_nodes."
        }
        "intel" => {
            "Structural graph intelligence: deduplicated god nodes with symbol size context, confidence-filtered circular imports excluding barrel files, and churn x coupling hotspots."
        }
        "diagnostics" => {
            "Unified structural health facade: dead symbols (with dead clusters and exclusions), \
filtered clones, or `code_graph.json` health panels (`god_nodes`, `circular_imports`, `hotspots`, \
and provenance flags). Select one check via `check`. Clone-only parameters (`kind`, `min_nodes`, \
`path`) are accepted only when `check` is `clones` and rejected otherwise. Always pass `repo_path`."
        }
        "preview" => {
            "Speculative edit preview: given replacement content for a file, report which \
callers the edit would break before it is written. Reads the index and the supplied content; \
writes nothing."
        }
        "explore" => {
            "Definitions matching a name, each with its source, its callers, its callees and a \
layered blast radius — the whole neighbourhood in one call. Pass path, language and kind (or \
paths, languages and kinds) to narrow a common name. scope echoes the filters, and \
definitions.total counts only matches that pass them. Name search does not find string literals; \
use devmap_literals for those. Prefer `devmap_explore` over `devmap_search` followed by \
`devmap_dependencies` and `devmap_impact` when starting from a symbol name: it is one round trip, \
and the budget division across the four parts is reported in `budget`. Use `devmap_impact` \
instead for deeper inbound-only blast radius of a known target, `devmap_neighbors` for batch \
callers+callees across multiple known targets without source, and `devmap_blast` for a git diff \
or line range."
        }
        "affected" => {
            "Test files reachable through the inbound blast radius of some symbols — which tests to run for a change. Ranked nearest-first, so a budget-trimmed list keeps the tests closest to the change. Targets that match nothing are named in the response rather than dropped, because a target that resolved to nothing and a target with no tests are different facts."
        }
        "suspects" => {
            "Which commits since a known-good revision could have caused a symptom. Runs the graph first and git second: the symptom names a symbol, the graph names everything that symbol transitively *depends on*, and only the byte spans of those symbols are blamed — a file's other lines cannot have caused this failure. The direction is deliberate and is the opposite of `devmap_blast`: a symptom is caused by its own body or by what it calls, never by its callers. An empty `suspects` with `complete: true` is a finding; with `complete: false` it is not, and `unavailable` says what could not be examined."
        }
        "blast" => {
            "Diff or line-range blast radius: the symbols, files, modules and test files \
downstream of a git diff (`since`) or explicit file location (`at`). The mirror of \
`devmap_suspects` — this walks **inbound** call edges, because a change breaks what calls it, \
never what it calls. Use `devmap_impact` instead for one known symbol or file, `devmap_neighbors` \
for batch callers+callees, `devmap_explore` for name search + source + neighborhood, and \
`devmap_preview` for an uncommitted buffer. The post-image is always the revision the index was \
built at, since that is the only content the graph's byte offsets describe. Changed lines that \
land in no symbol — imports, top-level constants, attributes, macro invocations — are reported in \
`unattributed` and make `complete` false: a change to a module's central constant must never read \
as a change that affects nothing."
        }
        "routes" => {
            "HTTP routes the index holds, each with its handlers, its middleware, and the client call sites that reach it. Routes come from route nodes (Express, Go routers, Flask/FastAPI, Django, Axum); client call sites from a bounded pattern scan of the files the graph names, so read `scan.complete` before treating an empty `consumers` list as 'nothing calls this route'. `middleware` is null where no producer ran for the route's framework (Flask, FastAPI, Django, Axum) — unknown, never none — and a list in run order where one did (Express, Go), each entry's `symbol.resolution` saying whether it bound to a repository symbol. `capabilities` carries the counts behind every null. `count` is every route the graph holds; `total` is what the filter kept and `shown` what fit the budget."
        }
        "api_impact" => {
            "What changing one HTTP route reaches: the client call sites that hit it, the response keys they read that its handler does not return, its middleware, and a risk band with its reason. `found: false` means no route matched the name — a different fact from a route nothing calls, which is `found: true` with no consumers. The risk band is `unknown`, never `none`, whenever the handler source or the scan could not be read in full."
        }
        "cypher" => {
            "A small openCypher subset over the call graph, for questions by edge kind that the other tools do not ask: `MATCH (a)-[r:calls|imports|routes_to|registers|…]->(b) WHERE … RETURN a, b LIMIT n`, with `contains(a.name, '…')` and `starts with(b.path, '…')` joined by `AND`. Anything outside the subset — another clause, an unknown relationship type, a WHERE term it cannot evaluate — is refused as an error, never answered with every row. The answer carries `shown` and `total`, and `limit_capped` when a LIMIT above the ceiling was cut."
        }
        "workspace_search" => {
            "Search every repository this repository's own workspace registry declares (`devmap workspace add` writes it), ranked across all of them. The one family of tools that reads outside the calling repository: only the repositories its registry names, each store opened read-only and guarded, roots confined to this repository's directory when Git tracks the registry. `registry_root` names whose registry was read; every item carries `repository.root`. Read `unavailable` before treating a missing repository's silence as 'no match' — a refused store, an unreadable one, or one the call's time budget did not reach is listed there with the reason, and `complete` is false. `stale` names repositories whose index is behind their tree. No registry is an error, never an empty answer."
        }
        "workspace_links" => {
            "Candidate links between the repositories this repository's own workspace registry declares: an import in one that another declares the module for (a go.mod module path, a Python package, a package.json name) or reaches through a Cargo `path` dependency, and strings naming another repository's Metal entry point. Candidates with evidence, not resolved edges — `evidence_tiers` says what each kind proves. Every link carries `from_repository` and `to_repository` with their roots. `total` is every candidate and `shown` what `limit` kept. `unavailable` names each repository whose imports were not examined, and why."
        }
        "federate_impact" => {
            "Where the repositories in this repository's own workspace registry use a symbol: which declare it, and the imports, calls and references to it elsewhere, each with a confidence and the evidence for it. A call is proven (0.85-0.90) only when its file imports the package or module that holds a definition; an import of the defining repository that misses the defining module is the lower `defining_repo_*` tier (0.6), and a bare name match is a namesake (0.45-0.5) — `evidence_tiers` spells them out. Every hit carries `repository.root`. Read `unavailable` and `walk_incomplete_reasons` before treating an empty `hits` as unused."
        }
        "semantic_conflicts" => {
            "Compare two git branches/revisions or worktree directory paths for semantic conflicts against the shared base CSR graph. Intersects `--unified=0` diff hunks with innermost indexed symbol spans (falling back to file-wide marking only for deleted files or hunks outside indexed symbol spans) and checks direct symbol overlaps plus 1-hop caller/callee adjacency. Returns symbol-level diagnostics (`direct_symbols` and `caller_callee_links`) aligned with GitPulse's semantic radar, or a degraded report with `csr_graph_available: false` when the CSR sidecar is absent."
        }
        "workspace_clones" => {
            "Find exact and structural duplicate code across every healthy repository this repository's own workspace registry declares, joining persisted 64-bit hashes without re-parsing source files. Every member carries `repo` and `repository.root`. Filter by `kind` (`exact` or `structural`), `min_nodes`, or `cross_repo_only` (groups spanning 2+ repositories). Read `unavailable` and `walk_incomplete_reasons` before treating an empty `groups` list as clean; `signed_symbols` and `unsigned_symbols` give the denominator across queried stores."
        }
        "workspace_dead" => {
            "Evaluate exported symbols that single-repo liveness exempted (`EXPORTED_NOT_EXAMINED_REASON`) across every repository this repository's own workspace registry declares, checking direct cross-repo imports and bounded transitive re-export chains. Separates `unused_exports` from `active_exports` (with consumer evidence). Never marks an exported symbol `confirmed_dead` when any repository is degraded, unexamined, or has unresolved dynamic imports or depth-capped/cyclic re-export chains — read `coverage_complete`, `unavailable`, and `walk_incomplete_reasons`."
        }
        "literals" => {
            "Where a string constant is written. Matches the literal text, not a symbol name. \
By default the value contains the query anywhere, so sky-time matches --sky-time and session. \
matches session.spawn; pass exact for equality. Comparison is \
case-sensitive. Each site is the file, the 1-based line, the value, and the enclosing \
qualified symbol. A Rust module-level const's value is also reported at each use of that \
const. Budgeted: read shown, hidden and total. walk_incomplete means the page cap cut the \
read before the budget did."
        }
        "doc_drift" => {
            "Markdown documentation that references code which no longer exists or has moved. \
Deterministic, no model: links, backticked paths (with :N line suffixes) and symbol-shaped names \
in the indexed Markdown files are resolved against the latest generation and the working tree. \
Findings are missing_file, line_out_of_range, missing_anchor, symbol_moved and missing_symbol, \
each with the doc, the 1-based line and the reference. Ambiguous spans (plain words, ALL_CAPS, \
flags) are counted under skipped and never checked. Read walk_incomplete before treating an \
empty findings list as clean, and available before anything else: false means no generation \
exists and nothing was checked."
        }
        "arch_check" => {
            "Subsystem-level cycle detection, declarative layer boundary enforcement, and \
generation-over-generation structural diffs. Groups production files into subsystems (automatically \
from crates, Go packages, JS/TS packages, or parent directories, or from .devcouncil/boundaries.toml), \
excludes test paths and module barrel roots (__init__.py, lib.rs, mod.rs, JS/TS index.*), resolves Go \
package:* import targets, and checks high-confidence Imports, Calls, Implements, and Extends edges."
        }
        other => unreachable!("command tag {other} has no description"),
    }
}

/// Return the canonical input schema for an MCP tool name (e.g. `"devmap_trace"`).
pub fn tool_input_schema(name: &str) -> Option<Value> {
    parsed_schemas().get(name).cloned()
}

/// Return the full disambiguated description (with uniform Cursor multi-tab
/// `repo_path` + `repository.root` warning) for an MCP tool name.
pub fn tool_description(name: &str) -> Option<String> {
    let cmd = command_for_tool_name(name)?;
    Some(with_repo_path_guidance(raw_description_for_command(cmd)))
}

/// Return `(full_description, input_schema)` for an MCP tool name.
pub fn describe_tool(name: &str) -> Option<(String, Value)> {
    let description = tool_description(name)?;
    let schema = tool_input_schema(name)?;
    Some((description, schema))
}

/// Return `(raw_description, input_schema)` for an IPC command tag.
pub fn describe_command(cmd: &str) -> (&'static str, Value) {
    let name = tool_name_for_command(cmd)
        .unwrap_or_else(|| unreachable!("command tag {cmd} has no MCP tool name"));
    let schema = tool_input_schema(name)
        .unwrap_or_else(|| unreachable!("tool {name} has no schema in schemas.json"));
    (raw_description_for_command(cmd), schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_schema_required_repo_path_no_root_and_cursor_warning() {
        assert_eq!(TOOLS.len(), 32);
        assert_eq!(TOOL_NAMES.len(), 32);
        assert_eq!(parsed_schemas().len(), 32);
        assert_eq!(CORE_TOOL_NAMES.len(), 11);

        for &(name, cmd) in TOOLS {
            let (desc, schema) = describe_tool(name).expect("tool must exist");
            assert_eq!(tool_name_for_command(cmd), Some(name));
            assert_eq!(command_for_tool_name(name), Some(cmd));
            assert!(
                desc.contains("repo_path")
                    && desc.contains("repository.root")
                    && desc.contains("Cursor"),
                "{name} description must carry the full Cursor multi-tab warning: {desc}"
            );
            assert_eq!(
                schema["additionalProperties"],
                Value::Bool(false),
                "{name} must set additionalProperties: false"
            );
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name} must have properties object"));
            assert!(
                props.contains_key("repo_path"),
                "{name} must declare repo_path property"
            );
            assert!(
                !props.contains_key("root"),
                "{name} must omit root from published schema"
            );
            let required = schema["required"]
                .as_array()
                .unwrap_or_else(|| panic!("{name} must have required array"));
            assert!(
                required.iter().any(|v| v.as_str() == Some("repo_path")),
                "{name} must require repo_path"
            );
        }
    }

    #[test]
    fn core_tools_are_subset_of_all_tools() {
        for &name in CORE_TOOL_NAMES {
            assert!(TOOL_NAMES.contains(&name), "{name} not in TOOL_NAMES");
            assert!(ToolSet::Core.serves(name));
            assert!(ToolSet::All.serves(name));
        }
        assert!(!ToolSet::Core.serves("devmap_cypher"));
        assert!(ToolSet::All.serves("devmap_cypher"));
    }

    #[test]
    fn instructions_contain_routing_and_no_leaked_eval_directive() {
        for tool_set in [ToolSet::All, ToolSet::Core] {
            let text = instructions_for(tool_set);
            assert!(
                !text.contains("record a gap rather than switching tools"),
                "eval directive leaked into {tool_set:?} instructions"
            );
            assert!(text.contains("repo_path"));
            assert!(text.contains("repository.root"));
            assert!(text.contains("devmap_status"));
            assert!(text.contains("devmap_ask_evidence"));
        }
        assert!(instructions_for(ToolSet::All).contains("devmap_blast"));
        assert!(!instructions_for(ToolSet::Core).contains("devmap_cypher"));
    }

    #[test]
    fn trace_to_is_optional_while_from_and_repo_path_are_required() {
        let schema = tool_input_schema("devmap_trace").unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(required.contains(&"repo_path"));
        assert!(required.contains(&"from"));
        assert!(!required.contains(&"to"));
        assert!(schema["properties"]["to"].is_object());
    }
}
