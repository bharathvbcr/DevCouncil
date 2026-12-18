//! The workspace answers behind `devmap_workspace_search`,
//! `devmap_workspace_links` and `devmap_federate_impact`: one owner for the
//! envelope, the bound and the refusals, so every server that publishes the
//! tools — `devmap mcp`, and Waylode's `waylode-mcp` over its vendored copy of
//! this crate — answers them the same way.
//!
//! Every other DevMap answer comes from one repository's store. These read
//! every repository the **calling repository's own** registry declares
//! (`.devmap/workspace.json` or `.devcouncil/workspace.json`, written by
//! `devmap workspace add`), so they are the one deliberate exception to "a
//! call never reads outside its repository". What bounds that:
//!
//! - The registry is found from the owner's root and nowhere else. There is no
//!   manifest-path argument and no allow-external-roots flag: a caller can
//!   widen nothing the CLI's default would not.
//! - Every store is opened by the one guarded loader `devmap federate` uses:
//!   read-only, symlinks refused, the inode re-checked after open. A registry
//!   Git tracks (or one whose tracking Git could not confirm) is read as a
//!   manifest someone else wrote, and its roots are confined to the owning
//!   repository's directory.
//! - The fan-out is bounded: lane-separated concurrency semaphores isolate fast
//!   read-only queries (`Search`, `Links`, `Impact`) from heavy workspace scans
//!   (`Clones`, `Dead`), alongside a deadline after which no further repository
//!   is started, and a row cap. A repository the bound stopped is named in
//!   `unavailable` with the reason; it is never silently left out.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::workspace::workspace_path;
use crate::{
    federate_clones_in_with_options, federate_dead_in_filtered, federate_impact_in,
    link_candidates, parse_clone_granularity, parse_clone_kind, workspace_search, Cancel,
    FederateOptions, FederatedCloneOptions, FederatedDeadFilter, Freshness, HonestyCategory,
    HonestyCaveat, HonestySummary, OpenedWorkspace, WorkspaceBound,
};

/// One workspace question.
#[derive(Debug, Clone)]
pub enum WorkspaceQuestion {
    /// `devmap_workspace_search`.
    Search { query: String, budget: u32 },
    /// `devmap_workspace_links`.
    Links { limit: u32 },
    /// `devmap_federate_impact`.
    Impact {
        symbol: String,
        source_repo: Option<String>,
        limit: u32,
    },
    /// `devmap_workspace_clones`.
    Clones {
        kind: Option<String>,
        min_nodes: u32,
        cross_repo_only: bool,
        granularity: Option<String>,
        min_similarity: Option<f32>,
        include_tests: bool,
        limit: u32,
    },
    /// `devmap_workspace_dead`.
    Dead {
        source_repo: Option<String>,
        limit: u32,
        paths: Vec<String>,
        languages: Vec<String>,
        kinds: Vec<String>,
        min_confidence: f32,
    },
}

/// Concurrency lane for a workspace MCP question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceLane {
    /// Lightweight read-only queries (`Search`, `Links`, `Impact`).
    Fast,
    /// Memory-intensive workspace scans (`Clones`, `Dead`).
    Heavy,
}

impl WorkspaceLane {
    /// Machine-readable lane name reported in workspace answer envelopes.
    pub const fn as_str(self) -> &'static str {
        match self {
            WorkspaceLane::Fast => "fast",
            WorkspaceLane::Heavy => "heavy",
        }
    }
}

impl WorkspaceQuestion {
    /// Which concurrency lane this question runs on.
    pub fn lane(&self) -> WorkspaceLane {
        match self {
            WorkspaceQuestion::Search { .. }
            | WorkspaceQuestion::Links { .. }
            | WorkspaceQuestion::Impact { .. } => WorkspaceLane::Fast,
            WorkspaceQuestion::Clones { .. } | WorkspaceQuestion::Dead { .. } => {
                WorkspaceLane::Heavy
            }
        }
    }
}

/// When a workspace answer stops starting repositories. Under the MCP call
/// timeout (30 s), so a slow workspace returns what it reached and names the
/// rest rather than being cancelled with nothing.
pub const WORKSPACE_CALL_BUDGET: Duration = Duration::from_secs(20);

/// Rows a links or impact answer returns when the caller names no limit.
pub const DEFAULT_WORKSPACE_ROWS: u32 = 100;

/// The most rows a links or impact answer may be asked for.
pub const MAX_WORKSPACE_ROWS: u32 = 1000;

/// Maximum simultaneous lightweight read-only workspace queries (`Search`,
/// `Links`, `Impact`) in this process.
pub const FAST_LANE_CONCURRENCY: usize = 4;

/// Maximum simultaneous heavy workspace scans (`Clones`, `Dead`) in this
/// process, protecting host memory under concurrent agent traffic.
pub const HEAVY_LANE_CONCURRENCY: usize = 1;

struct LaneSemaphore {
    in_flight: Mutex<usize>,
    notify: Condvar,
    max: usize,
    lane: WorkspaceLane,
}

struct LanePermit {
    sem: &'static LaneSemaphore,
}

impl Drop for LanePermit {
    fn drop(&mut self) {
        let mut guard = self
            .sem
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = guard.saturating_sub(1);
        self.sem.notify.notify_one();
    }
}

impl LaneSemaphore {
    const fn new(max: usize, lane: WorkspaceLane) -> Self {
        Self {
            in_flight: Mutex::new(0),
            notify: Condvar::new(),
            max,
            lane,
        }
    }

    fn acquire(&'static self, cancel: &Cancel, deadline: Instant) -> anyhow::Result<LanePermit> {
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if *guard < self.max {
                *guard += 1;
                return Ok(LanePermit { sem: self });
            }
            let cancelled = cancel.is_cancelled();
            let now = Instant::now();
            if cancelled || now >= deadline {
                match self.lane {
                    WorkspaceLane::Fast => {
                        if cancelled {
                            anyhow::bail!(
                                "cancelled while waiting for the workspace fast query lane \
                                 (limit {}); retry when ready",
                                self.max
                            );
                        }
                        anyhow::bail!(
                            "the workspace fast query lane is full ({} concurrent calls running); \
                             retry when one finishes",
                            self.max
                        );
                    }
                    WorkspaceLane::Heavy => {
                        if cancelled {
                            anyhow::bail!(
                                "cancelled while waiting for the workspace heavy scan lane \
                                 (limit {}); retry when ready",
                                self.max
                            );
                        }
                        anyhow::bail!(
                            "another heavy workspace scan is still running on the heavy scan lane \
                             (limit {}); retry when it finishes",
                            self.max
                        );
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait = remaining.min(Duration::from_millis(25));
            let (next_guard, _) = self
                .notify
                .wait_timeout(guard, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
        }
    }
}

/// Fast read-only query lane (`Search`, `Links`, `Impact`), isolated from heavy
/// scans so lightweight MCP queries never queue behind `Dead` or `Clones`.
static FAST_LANE: LaneSemaphore = LaneSemaphore::new(FAST_LANE_CONCURRENCY, WorkspaceLane::Fast);

/// Heavy scan lane (`Clones`, `Dead`), capped at one simultaneous scan to
/// protect host memory.
static HEAVY_LANE: LaneSemaphore = LaneSemaphore::new(HEAVY_LANE_CONCURRENCY, WorkspaceLane::Heavy);

/// Answer `question` for the repository rooted at `owner`, under
/// [`WORKSPACE_CALL_BUDGET`].
pub fn answer(owner: &Path, question: WorkspaceQuestion, cancel: &Cancel) -> anyhow::Result<Value> {
    answer_within(owner, question, cancel, WORKSPACE_CALL_BUDGET)
}

/// [`answer`] under a budget the caller names — for a host whose own call
/// timeout differs from MCP's 30 s.
pub fn answer_within(
    owner: &Path,
    question: WorkspaceQuestion,
    cancel: &Cancel,
    budget: Duration,
) -> anyhow::Result<Value> {
    let entered = Instant::now();
    let deadline = entered + budget;
    let lane = question.lane();
    let _turn = take_turn(lane, cancel, deadline)?;
    // Part of the budget: the call timeout runs from the request, so time spent
    // waiting on this lane is time this call does not have. Reported alongside
    // `queue_lane` so callers know whether a call waited on the fast lane or
    // the heavy scan lane.
    let queued_ms = entered.elapsed().as_millis() as u64;

    let registry = workspace_path(owner);
    // A repository with no registry is told so. An empty answer here would
    // read as "these repositories share nothing" when nothing was asked.
    if matches!(std::fs::symlink_metadata(&registry), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        anyhow::bail!(
            "no workspace registry at {}: register the repositories to search together with \
             `devmap workspace add <path>` run in {}",
            registry.display(),
            owner.display()
        );
    }
    let workspace = OpenedWorkspace::from_manifest(
        &registry,
        &FederateOptions {
            allow_external_roots: false,
            registry_owner: Some(owner.to_path_buf()),
        },
        // The tree walk is the slowest part of a store's status and the
        // answer names staleness from the generation and pending queue.
        Freshness::GenerationOnly,
    )?
    .with_bound(WorkspaceBound {
        deadline: Some(deadline),
        cancel: Some(cancel.clone()),
    });
    let roots: BTreeMap<String, String> = workspace
        .repo_roots()
        .into_iter()
        .map(|(name, root)| (name.to_string(), root.display().to_string()))
        .collect();

    let WorkspaceAnswerParts {
        mut body,
        unavailable,
        truncated,
        honesty,
    } = match question {
        WorkspaceQuestion::Search { query, budget } => search(&workspace, &query, budget, &roots)?,
        WorkspaceQuestion::Links { limit } => links(&workspace, limit, &roots)?,
        WorkspaceQuestion::Impact {
            symbol,
            source_repo,
            limit,
        } => impact(&workspace, &symbol, source_repo.as_deref(), limit, &roots)?,
        WorkspaceQuestion::Clones {
            kind,
            min_nodes,
            cross_repo_only,
            granularity,
            min_similarity,
            include_tests,
            limit,
        } => clones(
            &workspace,
            kind.as_deref(),
            min_nodes,
            cross_repo_only,
            granularity.as_deref(),
            min_similarity,
            include_tests,
            limit,
            &roots,
        )?,
        WorkspaceQuestion::Dead {
            source_repo,
            limit,
            paths,
            languages,
            kinds,
            min_confidence,
        } => {
            let filter = FederatedDeadFilter {
                paths,
                languages,
                kinds,
                min_confidence,
            };
            dead(&workspace, source_repo.as_deref(), limit, &filter, &roots)?
        }
    };
    let all_repos_examined = unavailable.is_empty();
    let complete = all_repos_examined && !truncated && !honesty.has_warnings();
    body.insert("registry_root".into(), json!(owner.display().to_string()));
    body.insert("registry".into(), json!(registry.display().to_string()));
    body.insert(
        "root_confinement".into(),
        serde_json::to_value(&workspace.root_confinement)?,
    );
    body.insert("repos_total".into(), json!(workspace.repos_total()));
    body.insert("unavailable".into(), Value::Array(unavailable));
    body.insert("all_repos_examined".into(), json!(all_repos_examined));
    body.insert("complete".into(), json!(complete));
    if honesty.is_empty() {
        body.remove("honesty");
    } else {
        body.insert("honesty".into(), serde_json::to_value(&honesty)?);
    }
    body.insert("queued_ms".into(), json!(queued_ms));
    body.insert("queue_lane".into(), json!(lane.as_str()));
    // What `stale` rests on, said as `devmap_search` says it: each store's
    // generation and pending queue, not a walk of the working tree. A tree
    // edited since its last build with no watcher running reads as fresh here.
    body.insert(
        "source_freshness".into(),
        json!({
            "fresh": null,
            "reason": "the working trees were not walked: `stale` names stores with pending \
                unindexed changes, read from each store's generation and pending queue; run \
                `devmap workspace list` for a verdict that walks each tree"
        }),
    );
    Ok(Value::Object(body))
}

/// Wait for a permit on `lane`, giving up at the deadline or on cancel.
fn take_turn(
    lane: WorkspaceLane,
    cancel: &Cancel,
    deadline: Instant,
) -> anyhow::Result<LanePermit> {
    match lane {
        WorkspaceLane::Fast => FAST_LANE.acquire(cancel, deadline),
        WorkspaceLane::Heavy => HEAVY_LANE.acquire(cancel, deadline),
    }
}

/// `{name, root}` for a declared repository.
fn repository(name: &str, roots: &BTreeMap<String, String>) -> Value {
    json!({"name": name, "root": roots.get(name).cloned().unwrap_or_default()})
}

/// An `unavailable` row: which repository, where, and why.
fn unavailable_row(repo: &str, reason: &str, roots: &BTreeMap<String, String>) -> Value {
    json!({"repo": repo, "root": roots.get(repo).cloned().unwrap_or_default(), "reason": reason})
}

struct WorkspaceAnswerParts {
    body: Map<String, Value>,
    unavailable: Vec<Value>,
    truncated: bool,
    honesty: HonestySummary,
}

fn object(value: Value) -> anyhow::Result<Map<String, Value>> {
    match value {
        Value::Object(map) => Ok(map),
        other => anyhow::bail!("a workspace answer serialised as {other}, not an object"),
    }
}

fn search(
    workspace: &OpenedWorkspace,
    query: &str,
    budget: u32,
    roots: &BTreeMap<String, String>,
) -> anyhow::Result<WorkspaceAnswerParts> {
    let found = workspace_search(workspace, query, budget, false)?;
    let unavailable = found
        .unavailable
        .iter()
        .map(|row| unavailable_row(&row.repo, &row.reason, roots))
        .collect();
    let mut honesty = HonestySummary::default();
    if !found.unavailable.is_empty() {
        honesty.push_coverage_gap(
            HonestyCategory::UnexaminedRepo,
            Some(found.unavailable.len()),
            format!(
                "{} declared repository store(s) were not examined",
                found.unavailable.len()
            ),
        );
    }
    if !found.stale.is_empty() {
        honesty.push_coverage_gap(
            HonestyCategory::StaleStore,
            Some(found.stale.len()),
            format!(
                "{} examined repository store(s) had pending unindexed changes",
                found.stale.len()
            ),
        );
    }
    if found.truncated {
        honesty.push(HonestyCaveat::WalkCap {
            category: HonestyCategory::NodeLimit,
            count: Some(found.shown as usize),
            message: format!(
                "result set truncated to {} of {} hits",
                found.shown, found.total
            ),
        });
    }
    let truncated = found.truncated;
    let mut body = object(serde_json::to_value(&found)?)?;
    body.remove("unavailable");
    if let Some(Value::Array(items)) = body.get_mut("items") {
        for item in items.iter_mut() {
            let name = item["repo"].as_str().unwrap_or_default().to_string();
            item["repository"] = repository(&name, roots);
        }
    }
    Ok(WorkspaceAnswerParts {
        body,
        unavailable,
        truncated,
        honesty,
    })
}

fn links(
    workspace: &OpenedWorkspace,
    limit: u32,
    roots: &BTreeMap<String, String>,
) -> anyhow::Result<WorkspaceAnswerParts> {
    let found = link_candidates(workspace)?;
    let unavailable = found
        .coverage_gaps
        .iter()
        .map(|row| unavailable_row(&row.repo, &row.reason, roots))
        .collect();
    let total = found.links.len();
    let mut rows = Vec::with_capacity(total.min(limit as usize));
    for link in found.links.iter().take(limit as usize) {
        let mut row = serde_json::to_value(link)?;
        row["from_repository"] = repository(&link.from_repo, roots);
        row["to_repository"] = repository(&link.to_repo, roots);
        rows.push(row);
    }
    let shown = rows.len();
    let truncated = shown < total;
    let mut honesty = HonestySummary::default();
    if !found.coverage_gaps.is_empty() {
        honesty.push_coverage_gap(
            HonestyCategory::UnexaminedRepo,
            Some(found.coverage_gaps.len()),
            format!(
                "{} workspace coverage gap(s) prevented full link discovery",
                found.coverage_gaps.len()
            ),
        );
    }
    if !found.stale.is_empty() {
        honesty.push_coverage_gap(
            HonestyCategory::StaleStore,
            Some(found.stale.len()),
            format!(
                "{} examined repository store(s) had pending unindexed changes",
                found.stale.len()
            ),
        );
    }
    if truncated {
        honesty.push(HonestyCaveat::WalkCap {
            category: HonestyCategory::NodeLimit,
            count: Some(limit as usize),
            message: format!("result set truncated to {shown} of {total} links (limit={limit})"),
        });
    }
    let mut body = Map::new();
    body.insert("links".into(), Value::Array(rows));
    body.insert("shown".into(), json!(shown));
    body.insert("total".into(), json!(total));
    body.insert("truncated".into(), json!(truncated));
    body.insert("stale".into(), serde_json::to_value(&found.stale)?);
    body.insert(
        "evidence_tiers".into(),
        json!({
            "import": "an import another registered repository declares the module for — a go.mod \
                module path, a Python package directory, a package.json name — or reaches through a \
                Cargo `path` dependency. A candidate with evidence, not a resolved edge.",
            "entry_name": "a string naming another registered repository's Metal entry point."
        }),
    );
    Ok(WorkspaceAnswerParts {
        body,
        unavailable,
        truncated,
        honesty,
    })
}

fn impact(
    workspace: &OpenedWorkspace,
    symbol: &str,
    source_repo: Option<&str>,
    limit: u32,
    roots: &BTreeMap<String, String>,
) -> anyhow::Result<WorkspaceAnswerParts> {
    let report = federate_impact_in(workspace, symbol, source_repo, limit as usize)?;
    let unavailable = report
        .repos_degraded
        .iter()
        .filter(|row| report.repos_unexamined.contains(&row.repo))
        .map(|row| unavailable_row(&row.repo, &row.degraded_reason, roots))
        .collect();
    let truncated = report.truncated;
    let honesty = report.honesty.clone();
    let mut body = object(serde_json::to_value(&report)?)?;
    // Normalize `walk_incomplete` to `string | null` (omitted when null),
    // derived from `HonestySummary` to match `Response<T>` across all tools.
    if let Some(reason) = honesty.legacy_walk_incomplete() {
        body.insert("walk_incomplete".into(), json!(reason));
    } else if report.walk_incomplete {
        let reason = if report.walk_incomplete_reasons.is_empty() {
            "federated walk incomplete".to_string()
        } else {
            report.walk_incomplete_reasons.join("; ")
        };
        body.insert("walk_incomplete".into(), json!(reason));
    } else {
        body.remove("walk_incomplete");
    }
    if let Some(Value::Array(hits)) = body.get_mut("hits") {
        for hit in hits.iter_mut() {
            let name = hit["repo"].as_str().unwrap_or_default().to_string();
            hit["repository"] = repository(&name, roots);
        }
    }
    body.insert(
        "evidence_tiers".into(),
        json!({
            "import_and_call": "0.85-0.90: calls the name in a file whose import reaches the package \
                or module holding a definition (0.90 when the import names the symbol).",
            "import_and_reference": "0.85: the same, for a non-call reference.",
            "transitive_caller": "0.55-0.77: downstream intra-repo caller of a proven cross-repo \
                call or reference site (bounded multi-hop traversal).",
            "cross_repo_import": "the import itself: 0.85 when it names the symbol and reaches a \
                definition, 0.75 when it reaches the defining module, 0.6/0.5 when it reaches only the \
                defining repository, 0.5 for the name imported from a module no registered \
                repository is shown to provide.",
            "defining_repo_import_and_call": "0.6: the file imports the defining repository, but not \
                a module that holds a definition. The call's own qualifier is not checked, so a call \
                to a same-named local or standard-library function lands here.",
            "defining_repo_import_and_reference": "0.6: the same, for a non-call reference.",
            "namesake_call": "0.45-0.5: the name matches and no import proves where it comes from.",
            "namesake_reference": "0.45-0.5: the same, for a non-call reference."
        }),
    );
    Ok(WorkspaceAnswerParts {
        body,
        unavailable,
        truncated,
        honesty,
    })
}

/// The honesty a federated report's own `walk_incomplete_reasons` already
/// names, so `complete` stays false for every question whose walk stopped
/// short, not only the three that build a typed summary of their own.
fn honesty_of_reasons(reasons: &[String]) -> HonestySummary {
    let mut honesty = HonestySummary::default();
    for reason in reasons {
        honesty.push_coverage_gap(HonestyCategory::CoverageGap, None, reason.clone());
    }
    honesty
}

#[allow(clippy::too_many_arguments)]
fn clones(
    workspace: &OpenedWorkspace,
    kind: Option<&str>,
    min_nodes: u32,
    cross_repo_only: bool,
    granularity: Option<&str>,
    min_similarity: Option<f32>,
    include_tests: bool,
    limit: u32,
    roots: &BTreeMap<String, String>,
) -> anyhow::Result<WorkspaceAnswerParts> {
    let parsed_kind = match kind {
        Some(raw) => Some(parse_clone_kind(raw).ok_or_else(|| {
            anyhow::anyhow!("unknown clone kind {raw:?}: expected `exact`, `structural`, or `near`")
        })?),
        None => None,
    };
    let parsed_granularity = match granularity {
        Some(raw) => parse_clone_granularity(raw).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown clone granularity {raw:?}: expected `symbols`, `blocks`, or `all`"
            )
        })?,
        None => devmap_analyze::CloneGranularity::Symbols,
    };
    let report = federate_clones_in_with_options(
        workspace,
        FederatedCloneOptions {
            kind: parsed_kind,
            min_nodes,
            cross_repo_only,
            granularity: parsed_granularity,
            min_similarity: min_similarity.unwrap_or(devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY),
            include_tests,
            limit: limit as usize,
        },
    )?;
    let unavailable = report
        .repos_degraded
        .iter()
        .filter(|row| report.repos_unexamined.contains(&row.repo))
        .map(|row| unavailable_row(&row.repo, &row.degraded_reason, roots))
        .collect();
    let mut body = object(serde_json::to_value(&report)?)?;
    if let Some(Value::Array(groups)) = body.get_mut("groups") {
        for group in groups.iter_mut() {
            if let Some(Value::Array(members)) = group.get_mut("members") {
                for member in members.iter_mut() {
                    let name = member["repo"].as_str().unwrap_or_default().to_string();
                    member["repository"] = repository(&name, roots);
                }
            }
        }
    }
    Ok(WorkspaceAnswerParts {
        body,
        unavailable,
        truncated: report.truncated,
        honesty: honesty_of_reasons(&report.walk_incomplete_reasons),
    })
}

fn dead(
    workspace: &OpenedWorkspace,
    source_repo: Option<&str>,
    limit: u32,
    filter: &FederatedDeadFilter,
    roots: &BTreeMap<String, String>,
) -> anyhow::Result<WorkspaceAnswerParts> {
    let active_filter = (!filter.is_empty()).then_some(filter);
    let report = federate_dead_in_filtered(workspace, source_repo, limit as usize, active_filter)?;
    let unavailable = report
        .repos_degraded
        .iter()
        .filter(|row| report.repos_unexamined.contains(&row.repo))
        .map(|row| unavailable_row(&row.repo, &row.degraded_reason, roots))
        .collect();
    let mut body = object(serde_json::to_value(&report)?)?;
    for key in ["unused_exports", "active_exports", "internal_dead_symbols"] {
        if let Some(Value::Array(items)) = body.get_mut(key) {
            for item in items.iter_mut() {
                let name = item["repo"].as_str().unwrap_or_default().to_string();
                item["repository"] = repository(&name, roots);
                if let Some(Value::Array(consumers)) = item.get_mut("consumers") {
                    for consumer in consumers.iter_mut() {
                        let cname = consumer["repo"].as_str().unwrap_or_default().to_string();
                        consumer["repository"] = repository(&cname, roots);
                    }
                }
            }
        }
    }
    if let Some(Value::Array(clusters)) = body.get_mut("dead_clusters") {
        for cluster in clusters.iter_mut() {
            let mut repos = BTreeSet::new();
            if let Some(members) = cluster["members"].as_array() {
                for member in members {
                    if let Some((repo, _)) = member.as_str().and_then(|s| s.split_once("::")) {
                        if !repo.is_empty() {
                            repos.insert(repo.to_string());
                        }
                    }
                }
            }
            cluster["repositories"] = Value::Array(
                repos
                    .into_iter()
                    .map(|name| repository(&name, roots))
                    .collect(),
            );
        }
    }
    Ok(WorkspaceAnswerParts {
        body,
        unavailable,
        truncated: report.truncated,
        honesty: honesty_of_reasons(&report.walk_incomplete_reasons),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second heavy scan waits for the heavy lane and, when its budget runs
    /// out first, reports the heavy scan lane refusal — never runs beside it.
    #[test]
    fn heavy_lane_refuses_when_budget_expires_and_names_heavy_lane() {
        let held = take_turn(
            WorkspaceLane::Heavy,
            &Cancel::new(),
            Instant::now() + Duration::from_secs(1),
        )
        .expect("initial heavy permit");
        let started = Instant::now();
        let refused = match take_turn(
            WorkspaceLane::Heavy,
            &Cancel::new(),
            started + Duration::from_millis(60),
        ) {
            Ok(_) => panic!("the heavy lane is held, so the second heavy scan must be refused"),
            Err(refused) => refused,
        };
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(refused.to_string().contains("heavy scan lane"), "{refused}");
        drop(held);
        assert!(take_turn(
            WorkspaceLane::Heavy,
            &Cancel::new(),
            Instant::now() + Duration::from_millis(60),
        )
        .is_ok());
    }

    /// Fast read-only queries (`Search`, `Links`, `Impact`) enter the fast lane
    /// immediately even while a heavy scan (`Dead` or `Clones`) holds the heavy
    /// scan lane.
    #[test]
    fn fast_lane_queries_succeed_concurrently_while_heavy_lane_is_held() {
        let _heavy = take_turn(
            WorkspaceLane::Heavy,
            &Cancel::new(),
            Instant::now() + Duration::from_secs(1),
        )
        .expect("hold heavy lane");

        let fast_questions = [
            WorkspaceQuestion::Search {
                query: "foo".to_string(),
                budget: 10,
            },
            WorkspaceQuestion::Links { limit: 10 },
            WorkspaceQuestion::Impact {
                symbol: "foo".to_string(),
                source_repo: None,
                limit: 10,
            },
        ];

        let mut permits = Vec::new();
        for q in &fast_questions {
            assert_eq!(q.lane(), WorkspaceLane::Fast);
            let started = Instant::now();
            let permit = take_turn(
                q.lane(),
                &Cancel::new(),
                started + Duration::from_millis(200),
            )
            .expect("fast query must not queue behind heavy lane");
            assert!(started.elapsed() < Duration::from_millis(100));
            permits.push(permit);
        }
        drop(permits);
    }

    /// The fast lane caps concurrency at `FAST_LANE_CONCURRENCY` and names the
    /// fast query lane when refused.
    #[test]
    fn fast_lane_refuses_when_full_and_names_fast_lane() {
        let mut held = Vec::new();
        for _ in 0..FAST_LANE_CONCURRENCY {
            held.push(
                take_turn(
                    WorkspaceLane::Fast,
                    &Cancel::new(),
                    Instant::now() + Duration::from_secs(1),
                )
                .expect("acquire fast permit"),
            );
        }
        let started = Instant::now();
        let refused = match take_turn(
            WorkspaceLane::Fast,
            &Cancel::new(),
            started + Duration::from_millis(60),
        ) {
            Ok(_) => panic!("fast lane is full, so an extra fast call must be refused"),
            Err(refused) => refused,
        };
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(refused.to_string().contains("fast query lane"), "{refused}");
        drop(held);
        assert!(take_turn(
            WorkspaceLane::Fast,
            &Cancel::new(),
            Instant::now() + Duration::from_millis(60),
        )
        .is_ok());
    }

    /// A cancelled caller stops waiting at once on the heavy lane.
    #[test]
    fn a_cancelled_call_stops_waiting_for_the_slot() {
        let held = take_turn(
            WorkspaceLane::Heavy,
            &Cancel::new(),
            Instant::now() + Duration::from_secs(1),
        )
        .expect("hold heavy lane");
        let cancel = Cancel::new();
        cancel.cancel();
        let started = Instant::now();
        let err = match take_turn(
            WorkspaceLane::Heavy,
            &cancel,
            started + Duration::from_secs(5),
        ) {
            Ok(_) => panic!("cancelled caller must not acquire held heavy lane"),
            Err(err) => err,
        };
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(err.to_string().contains("heavy scan lane"), "{err}");
        drop(held);
    }

    /// Heavy questions map to `Heavy` lane and fast questions map to `Fast` lane.
    #[test]
    fn question_lane_classification_matches_contract() {
        assert_eq!(
            WorkspaceQuestion::Search {
                query: "x".into(),
                budget: 5
            }
            .lane(),
            WorkspaceLane::Fast
        );
        assert_eq!(
            WorkspaceQuestion::Links { limit: 5 }.lane(),
            WorkspaceLane::Fast
        );
        assert_eq!(
            WorkspaceQuestion::Impact {
                symbol: "x".into(),
                source_repo: None,
                limit: 5
            }
            .lane(),
            WorkspaceLane::Fast
        );
        assert_eq!(
            WorkspaceQuestion::Clones {
                kind: None,
                min_nodes: 20,
                cross_repo_only: false,
                granularity: None,
                min_similarity: None,
                include_tests: false,
                limit: 10
            }
            .lane(),
            WorkspaceLane::Heavy
        );
        assert_eq!(
            WorkspaceQuestion::Dead {
                source_repo: None,
                limit: 10,
                paths: vec![],
                languages: vec![],
                kinds: vec![],
                min_confidence: 0.0
            }
            .lane(),
            WorkspaceLane::Heavy
        );
    }
}
