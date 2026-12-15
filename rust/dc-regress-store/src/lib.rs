//! The store behind `dc_regress::CodeGraph`.
//!
//! `dc-regress` answers "which commits could have caused this" from a graph it
//! is handed, deliberately knowing nothing about how that graph is stored. This
//! crate is the one place that knows both — it reads the persisted generation
//! and presents it through the trait.
//!
//! # Why this is a crate and not a module
//!
//! It began as a private module inside `devmap-cli`, which is a *binary*: no
//! other host could reach it. GitPulse links the same `devmap-store` and wants
//! the same answer, so it would have had to write a second adapter — and the
//! two would have had to agree, silently, about the cone direction, the walk
//! budget and how a symptom name resolves. The cone direction alone was already
//! wrong once here (see [`CodeGraph::cone`]); getting it wrong in one of two
//! copies is the shape where one host answers `[]` and nobody can say why.
//!
//! It is also not a feature of `dc-regress`. That crate's manifest states the
//! reason: `CodeGraph` is a trait precisely so the analysis has no dependency
//! on a store and no configuration that compiles differently. An optional
//! feature there would have taken that away. An adapter crate depends on both
//! and neither depends on it, which leaves both ends as they were.
//!
//! # Where the basis comes from
//!
//! The analysis is only sound if the byte offsets in the graph and the lines in
//! the blame describe the same content, and the store does not record a git
//! blob id per file. What it does record is the `head_sha` its generation was
//! built at. So this adapter resolves `<head_sha>:<path>` through git to get the
//! blob id of exactly the content that was indexed, and the caller runs the
//! analysis with `until = head_sha`. Both halves then name the same object by
//! construction, and `dc_regress::join::attribute` can check it rather than
//! assume it.
//!
//! When the index was built over a dirty working tree, the committed blob is
//! *not* what was indexed. That is exactly the case the basis check exists to
//! catch, and it surfaces as a `BlobMismatch` rather than as a wrong answer.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use dc_regress::history::HistoryRefusal;
use dc_regress::{
    AffectedTestFile, BlobIdentity, BlobReader, CodeGraph, ConeEntry, GraphSymbol,
    WalkIncompleteReason, WalkStatus,
};
use devmap_query::model::{Request, ResolutionAvailability, Response};
use devmap_query::{StackedStore, StoreQueryEngine};
use devmap_store::Store;

/// Token budget for the cone walk.
///
/// Generous relative to an interactive query: a truncated cone silently
/// narrows the suspect list, which is the failure this whole crate is built to
/// avoid, so the budget is set where the walk is bounded by its depth rather
/// than by its allowance.
const CONE_BUDGET: u32 = 60_000;

/// Token budget for one chunk of the affected-test walk.
///
/// Same reasoning as [`CONE_BUDGET`]: a budget-trimmed test list is a list
/// missing exactly the tests nobody will run, and the report can only say the
/// list is short — not which tests fell off it.
const TESTS_BUDGET: u32 = 60_000;

pub struct StoreGraph<'a> {
    store: &'a Store,
    /// Optional stacked-worktree delta overlay (`base.sqlite` + `delta.sqlite` + tombstones).
    stacked: Option<&'a StackedStore>,
    repo: PathBuf,
    /// The commit the generation (or stacked worktree) is evaluated at. `None`
    /// when none was recorded or resolved, which makes every basis `Unknown`
    /// and every file refuse — loudly, which is the intent.
    head_sha: Option<String>,
    /// The commit the base store's generation was built at. For untouched base
    /// files in a stacked lane, spans describe this commit rather than a newer
    /// worktree `HEAD`, so unsynced commits on the stacked branch surface as a
    /// `BlobMismatch` instead of matching stale base byte offsets.
    base_head_sha: Option<String>,
    /// Symbols by file, read once. The alternative is a full table scan per
    /// file in the cone, and the cone is chosen precisely because it spans
    /// several files.
    ///
    /// **File nodes are not in here.** The store holds one node per file whose
    /// span is the entire file and whose id is the bare path, and presenting
    /// it as a symbol is not a cosmetic wart: every line of every change falls
    /// inside it, so it matches everything and `blast` can never report a line
    /// as landing outside every symbol. A changed import, a changed top-level
    /// constant and a changed license header would all be silently credited to
    /// "the file", and the report would claim to have placed lines it had not
    /// placed. They are kept in [`Self::file_nodes`] for resolution, where
    /// naming a whole file is a legitimate thing to ask for.
    by_file: HashMap<String, Vec<GraphSymbol>>,
    /// Node ids that name a file rather than a symbol in one.
    ///
    /// Retained so `resolve_symptom` still accepts a path — asking about a
    /// whole file is a real question — without letting the file node reach
    /// [`CodeGraph::symbols_in`].
    file_nodes: std::collections::BTreeSet<String>,
    /// Where blob ids come from. One reader for the graph's life, so the
    /// basis of every file costs one `cat-file` process between them, and an
    /// analysis run over this graph reads its blobs through the same one.
    blobs: BlobReader,
}

impl<'a> StoreGraph<'a> {
    pub fn new(store: &'a Store, repo: &Path) -> anyhow::Result<Self> {
        Self::new_with_stacked(store, None, repo)
    }

    /// Presents a [`StackedStore`] (`base.sqlite` + `delta.sqlite` + tombstones)
    /// rooted at the stacked lane's worktree.
    pub fn from_stacked(stacked: &'a StackedStore) -> anyhow::Result<Self> {
        Self::new_with_stacked(stacked.base_store(), Some(stacked), stacked.worktree_root())
    }

    /// Presents `store` overlaid with an optional [`StackedStore`] delta
    /// layer at `repo`. When `stacked` is `None`, behaves identically to
    /// [`Self::new`].
    pub fn new_with_stacked(
        store: &'a Store,
        stacked: Option<&'a StackedStore>,
        repo: &Path,
    ) -> anyhow::Result<Self> {
        let base_head_sha = store.latest_generation_head_sha()?;
        let head_sha = match stacked {
            Some(stacked) => dc_regress::history::commit_oid(
                std::ffi::OsStr::new("git"),
                stacked.worktree_root(),
                "HEAD",
            )
            .ok(),
            None => base_head_sha.clone(),
        };
        let mut by_file: HashMap<String, Vec<GraphSymbol>> = HashMap::new();
        let mut file_nodes: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let symbols = match stacked {
            Some(stacked) => stacked
                .all_merged_symbols()?
                .map(|page| page.rows)
                .unwrap_or_default(),
            None => store.all_symbols()?,
        };
        for symbol in symbols {
            // The node-id shape decides, not the stored `kind`: `file_of` and
            // the cone walk already agree that an id without `::` names a
            // file, and a second rule here could disagree with them about the
            // same node. One convention, checked in one way.
            if file_of(&symbol.qualified_name).is_none() {
                file_nodes.insert(symbol.qualified_name);
                continue;
            }
            by_file
                .entry(symbol.path.clone())
                .or_default()
                .push(GraphSymbol {
                    qualified_name: symbol.qualified_name,
                    file_path: symbol.path,
                    span_start: symbol.span_start,
                    span_end: symbol.span_end,
                    // The store keeps two generations, which is not enough to
                    // compare a symbol's body signature across an arbitrary
                    // commit in the window. Carried as `None` — "not asked" —
                    // rather than invented.
                    body_exact: None,
                });
        }
        if let Some(stacked) = stacked {
            // Delta-overlay extractions store symbol entries without bare file
            // nodes; retain the overlay file paths so whole-file symptom lookup
            // still resolves against newly added or edited files.
            for path in stacked.overlay().added_extractions.keys() {
                if !stacked.overlay().is_file_tombstoned(Path::new(path)) {
                    file_nodes.insert(path.clone());
                }
            }
        }
        Ok(Self {
            store,
            stacked,
            repo: repo.to_path_buf(),
            head_sha,
            base_head_sha,
            by_file,
            file_nodes,
            blobs: BlobReader::new(std::ffi::OsStr::new("git"), repo),
        })
    }

    /// The same graph reading git through `program` — a test's stand-in for
    /// `git`, or an operator's own build. The analysis it is handed to must
    /// be given the same program to share this graph's reader.
    pub fn with_program(mut self, program: &std::ffi::OsStr) -> Self {
        self.blobs = BlobReader::new(program, &self.repo);
        if let Some(stacked) = self.stacked {
            self.head_sha =
                dc_regress::history::commit_oid(program, stacked.worktree_root(), "HEAD").ok();
        }
        self
    }

    /// A graph rooted at the repository the generation was *built from*,
    /// rather than at one the caller names.
    ///
    /// For hosts that have a store but no root to hand: the daemon dispatches
    /// from a `&Store` alone, so this is the only root available to it.
    ///
    /// **It is the weaker of the two, not the stronger, and the difference
    /// matters when a store has been copied between checkouts** — something
    /// this repository's own guidance tells agents never to do, which is
    /// exactly why it happens. Given a caller-supplied root, a copied store
    /// fails loudly: the blobs under the caller's checkout do not match the
    /// spans, and the basis check refuses by name. Given the *recorded* root,
    /// the analysis reads git from wherever the store was built, finds blobs
    /// that match perfectly, and answers — correctly about a checkout the
    /// caller is not looking at. Prefer [`Self::new`] with a real root
    /// wherever one exists.
    ///
    /// Fails rather than defaulting to the current directory. A wrong root
    /// does not error — it answers, from another repository's history.
    pub fn for_indexed_repo(store: &'a Store) -> anyhow::Result<Self> {
        let root = store.latest_generation_repo_root()?.ok_or_else(|| {
            anyhow::anyhow!(
                "this store recorded no repository root, so there is no checkout its spans \
                 are known to describe — run `devmap build` in a git repository first"
            )
        })?;
        Self::new(store, Path::new(&root))
    }

    /// The commit the analysis must run against for the basis to line up.
    pub fn indexed_head(&self) -> Option<&str> {
        self.head_sha.as_deref()
    }

    /// The checkout this graph reads git from.
    ///
    /// Exposed so a host that built the graph with
    /// [`Self::for_indexed_repo`] can pass the same root to the analysis
    /// rather than resolving one of its own — two roots for one graph is the
    /// disagreement that constructor exists to remove.
    pub fn indexed_repo(&self) -> &Path {
        &self.repo
    }

    /// The blob id of `file` as of the indexed commit.
    fn basis_for(&self, file: &str) -> BlobIdentity {
        if let Some(stacked) = self.stacked {
            let path = Path::new(file);
            if stacked.overlay().is_file_tombstoned(path) {
                return BlobIdentity::Unknown;
            }
            // Delta-overlay spans were extracted from the worktree's file on
            // disk. When those exact bytes match the committed blob at the
            // worktree's `HEAD`, report that `Blob` identity so commits made on
            // the stacked branch after the donor base snapshot attribute
            // cleanly. Otherwise (uncommitted edits or a file missing from
            // `HEAD`), report `Worktree` so mismatched byte offsets are refused
            // by name rather than matched against stale commit lines.
            if let Some(ext) = stacked.overlay().added_extractions.get(file) {
                if let (Some(head), Some(cas_hash)) = (
                    self.head_sha.as_deref(),
                    stacked.overlay().modified_files.get(path),
                ) {
                    if let Ok(blob) = self.blobs.read(head, file) {
                        if devmap_query::blake3_hash(blob.content.as_bytes()) == *cas_hash {
                            return blob.identity;
                        }
                    }
                }
                return BlobIdentity::Worktree {
                    digest: format!("delta:{:016x}", ext.content_hash),
                };
            }
            if stacked.overlay().modified_files.contains_key(path) {
                return BlobIdentity::Unknown;
            }
        }
        // For untouched base files in a stacked lane, spans come from the base
        // generation (`base_head_sha`). If the file is unchanged between the
        // donor base and worktree `HEAD`, git returns the same blob OID; if a
        // stacked commit edited the file without syncing `delta.sqlite`, the
        // blob OIDs disagree and the join refuses it by name.
        let Some(head) = &self.base_head_sha else {
            return BlobIdentity::Unknown;
        };
        match self.blobs.identity(head, file) {
            Ok(identity) => identity,
            // A file the indexed commit does not contain has no blob, and
            // `Unknown` compares equal to nothing — so the join refuses it by
            // name instead of reading its spans against someone else's lines.
            Err(HistoryRefusal::GitRefused { .. }) => BlobIdentity::Unknown,
            // git could not answer (gone, past its deadline, over its cap):
            // that says nothing about the file, so it is a read failure and
            // never a basis that disagrees.
            Err(other) => BlobIdentity::Unreadable {
                reason: other.describe(),
            },
        }
    }
}

/// Split a node id of the form `path::symbol` into its file half.
///
/// On the **first** separator, not the last: a symbol name legitimately
/// contains `.` and a qualified method is `Type.method`, while the path half
/// is everything before the first `::`. Splitting from the right would cut a
/// nested qualified name in the wrong place.
fn file_of(node_id: &str) -> Option<&str> {
    node_id.split_once("::").map(|(file, _)| file)
}

/// Fold one distance band of an inbound walk into the nearest-distance map.
///
/// A free function, not an inlined loop, because it is the only place the
/// file-node rule is applied to the walk's *output* and it needs to be
/// testable without a store. That matters here more than usual: the same rule
/// was applied to [`CodeGraph::symbols_in`] first and missed here, and the
/// end-to-end fixture that was supposed to catch it could not — a small
/// repository's inbound walk reaches its answer along call edges and never
/// routes through a file node, so the test passed either way. It took a run
/// against DevCouncil's own index, where a symbol with no callers is reached
/// through its file, to show 68 file nodes sitting in one `impacted` list.
///
/// A file node has no span, so reporting one as an impacted *symbol* puts a
/// thing that cannot be looked at into a list of things to look at, and
/// `roll_up_files` counts it among its own file's symbols.
fn fold_band(nodes: &[String], distance: u32, nearest: &mut HashMap<String, (String, u32)>) {
    for node in nodes {
        let Some(file) = file_of(node) else {
            continue;
        };
        nearest
            .entry(node.clone())
            .and_modify(|held| {
                if distance < held.1 {
                    held.1 = distance;
                }
            })
            .or_insert((file.to_string(), distance));
    }
}

/// Map `devmap-query`'s `walk_incomplete` text into structured reasons on `status`.
///
/// `TraversalStop::reason` emits:
/// `"the walk did not complete: <parts>; the result is a lower bound, not the full blast radius"`
/// which `combine_reasons` joins with coverage gaps using `"; "`.
/// Any non-empty segment outside that traversal-stop sentence is classified as
/// [`WalkIncompleteReason::CoverageGap`] so no incompleteness signal is ever dropped.
fn classify_walk_incomplete(reason: &str, status: &mut WalkStatus) {
    status.push_detail(reason);
    let mut matched_any = false;
    for raw_segment in reason.split(';') {
        let segment = raw_segment.trim();
        if segment.is_empty() {
            continue;
        }
        if let Some(rest) = segment.strip_prefix("the walk did not complete:") {
            let mut matched_stop = false;
            for part in rest.split(',') {
                let part = part.trim();
                if part.starts_with("stopped at depth ") {
                    status.push_reason(WalkIncompleteReason::DepthCapped);
                    matched_stop = true;
                } else if (part.starts_with("stopped at ") && part.ends_with(" nodes"))
                    || part.contains("start nodes dropped")
                    || part.contains("traversed edges unrecorded")
                {
                    status.push_reason(WalkIncompleteReason::NodeCapped);
                    matched_stop = true;
                }
            }
            if !matched_stop {
                status.push_reason(WalkIncompleteReason::CoverageGap);
            }
            matched_any = true;
        } else if segment == "the result is a lower bound, not the full blast radius" {
            // Boilerplate tail of `TraversalStop::reason`; the stop cause itself
            // was classified in the preceding segment.
        } else {
            status.push_reason(WalkIncompleteReason::CoverageGap);
            matched_any = true;
        }
    }
    if !matched_any {
        status.push_reason(WalkIncompleteReason::CoverageGap);
    }
}

fn collect_response_status<T>(response: &Response<T>, status: &mut WalkStatus) {
    if let ResolutionAvailability::Unavailable { reason } = &response.resolution {
        status.push_reason(WalkIncompleteReason::ResolutionUnavailable);
        status.push_detail(reason.clone());
    }
    if response.truncated {
        status.push_reason(WalkIncompleteReason::TokenBudget);
    }
    if let Some(reason) = &response.walk_incomplete {
        classify_walk_incomplete(reason, status);
    }
}

/// Format a deterministic, bounded summary of unmatched targets for a walk.
fn format_unmatched_targets(scope: &str, unmatched: &BTreeSet<String>) -> Option<String> {
    if unmatched.is_empty() {
        return None;
    }
    const SAMPLE_CAP: usize = 3;
    let sample: Vec<&str> = unmatched
        .iter()
        .take(SAMPLE_CAP)
        .map(String::as_str)
        .collect();
    let label = if unmatched.len() == 1 {
        "unmatched target"
    } else {
        "unmatched targets"
    };
    let overflow = unmatched.len().saturating_sub(SAMPLE_CAP);
    if overflow > 0 {
        Some(format!(
            "{label} in {scope}: {} (+{overflow} more)",
            sample.join(", ")
        ))
    } else {
        Some(format!("{label} in {scope}: {}", sample.join(", ")))
    }
}

impl CodeGraph for StoreGraph<'_> {
    fn blob_reader(&self) -> Option<&BlobReader> {
        Some(&self.blobs)
    }

    fn symbols_in(&self, file: &str) -> (Vec<GraphSymbol>, BlobIdentity) {
        let symbols = self.by_file.get(file).cloned().unwrap_or_default();
        (symbols, self.basis_for(file))
    }

    fn cone(&self, symbol: &str, depth: u32) -> (Vec<ConeEntry>, WalkStatus) {
        // **Forward**, not inbound. This walked `impact_layered` first, which
        // is the wrong direction and produced a cone holding nothing but the
        // seed: impact answers "what breaks if I change this", and the
        // question here is the opposite one — "what could have broken this".
        //
        // A symptom is caused by the symptom's own body or by something it
        // calls, transitively. Its *callers* cannot have caused it; they are
        // downstream of the failure, not upstream of it. So the cone is the
        // transitive callee closure, which `trace` walks.
        let engine = StoreQueryEngine::new(self.store).with_stacked(self.stacked);
        let request = Request {
            query: symbol.to_string(),
            token_budget: CONE_BUDGET,
            min_confidence: 0.0,
            max_depth: depth as usize,
        };
        let traced = match engine.trace(request) {
            Ok(traced) => traced,
            Err(err) => {
                return (
                    Vec::new(),
                    WalkStatus::incomplete(WalkIncompleteReason::ResolutionUnavailable)
                        .with_detail(format!("cone trace query failed: {err}")),
                );
            }
        };
        let mut status = WalkStatus::complete();
        collect_response_status(&traced, &mut status);
        if traced.truncated {
            status.push_detail(format!(
                "cone edge list truncated by token budget ({} of {} edges shown)",
                traced.shown, traced.total
            ));
        }

        // `trace` hands back an edge set, not bands, so the distances are
        // assigned here by breadth-first search from the seed. BFS rather than
        // any cheaper pass because the first time a symbol is reached is its
        // shortest route, and the ranking reads that distance directly.
        let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
        for edge in &traced.items {
            adjacency
                .entry(edge.source_symbol.as_str())
                .or_default()
                .push(edge.target_symbol.as_str());
        }

        let mut entries = Vec::new();
        let mut seen: HashMap<&str, u32> = HashMap::new();
        let mut queue: std::collections::VecDeque<(&str, u32)> = std::collections::VecDeque::new();
        seen.insert(symbol, 0);
        queue.push_back((symbol, 0));
        while let Some((node, distance)) = queue.pop_front() {
            if let Some(file) = file_of(node) {
                entries.push(ConeEntry {
                    qualified_name: node.to_string(),
                    file_path: file.to_string(),
                    distance,
                });
            }
            // A node id with no `::` names a file rather than a symbol in one.
            // It has no span to blame, so it is not a cone entry — but it is
            // still walked through, because an edge may route onward from it.
            if distance >= depth {
                if adjacency
                    .get(node)
                    .into_iter()
                    .flatten()
                    .any(|next| !seen.contains_key(*next))
                {
                    status.push_reason(WalkIncompleteReason::DepthCapped);
                }
                continue;
            }
            for next in adjacency.get(node).into_iter().flatten() {
                if seen.contains_key(*next) {
                    continue;
                }
                seen.insert(next, distance + 1);
                queue.push_back((next, distance + 1));
            }
        }

        (entries, status)
    }

    fn impacted(&self, seeds: &[String], depth: u32) -> (Vec<ConeEntry>, WalkStatus) {
        // **Inbound**, the opposite of `cone` above. A change breaks what
        // calls it; what it calls is unaffected by it. `impact_layered` is the
        // inbound walk and — unlike `trace` — it already bands by distance, so
        // no BFS is re-derived here. Re-deriving it would be a second place
        // for the banding to drift from the one `explore` and `affected`
        // publish.
        if seeds.is_empty() {
            return (Vec::new(), WalkStatus::complete());
        }
        let engine = StoreQueryEngine::new(self.store).with_stacked(self.stacked);
        let mut nearest: HashMap<String, (String, u32)> = HashMap::new();
        let mut status = WalkStatus::complete();
        let mut unmatched: BTreeSet<String> = BTreeSet::new();
        let mut omitted_nodes: usize = 0;

        // One multi-seed walk. A seed set of hundreds is the normal case for a
        // change, so `impact_layered_many` walks every seed at once and bands
        // each symbol by its shortest distance from any seed, rather than one
        // request per seed unioned here. Note the budget is shared across the
        // whole seed set, so a large change reports a truncated walk sooner.
        match engine.impact_layered_many(seeds, CONE_BUDGET, 0.0, depth as usize) {
            Err(err) => {
                status.push_reason(WalkIncompleteReason::ResolutionUnavailable);
                status.push_detail(format!("inbound impact query failed: {err}"));
            }
            Ok(layered) => {
                collect_response_status(&layered.edges, &mut status);
                collect_response_status(&layered.blast_radius.layers, &mut status);
                // A target the walk could not resolve contributes nothing, and a
                // silent nothing is the failure this whole crate is built around.
                unmatched.extend(layered.blast_radius.unmatched_targets.iter().cloned());
                if layered.blast_radius.layers.truncated {
                    status.push_detail("inbound impact layers truncated by token budget");
                }
                if layered.edges.truncated {
                    status.push_detail("inbound impact edges truncated by token budget");
                }
                for layer in &layered.blast_radius.layers.items {
                    // A band that was trimmed by the per-layer cap is a band
                    // missing symbols, and nothing downstream could tell. The
                    // count is right there, so read it rather than trusting the
                    // list's length.
                    omitted_nodes = omitted_nodes.saturating_add(layer.nodes_omitted as usize);
                    fold_band(&layer.nodes, layer.depth as u32, &mut nearest);
                }
            }
        }
        if let Some(note) = format_unmatched_targets("inbound walk", &unmatched) {
            status.push_reason(WalkIncompleteReason::UnmatchedTargets);
            status.push_detail(note);
        }
        if omitted_nodes > 0 {
            status.push_reason(WalkIncompleteReason::NodeCapped);
            status.push_detail(format!(
                "{omitted_nodes} impacted symbol(s) omitted by per-layer sample cap"
            ));
        }

        let mut entries: Vec<ConeEntry> = nearest
            .into_iter()
            .map(|(qualified_name, (file_path, distance))| ConeEntry {
                qualified_name,
                file_path,
                distance,
            })
            .collect();
        // A total order, so two runs over one index produce one report.
        entries.sort_by(|a, b| {
            a.distance
                .cmp(&b.distance)
                .then(a.file_path.cmp(&b.file_path))
                .then(a.qualified_name.cmp(&b.qualified_name))
        });
        (entries, status)
    }

    fn affected_tests(&self, seeds: &[String], depth: u32) -> (Vec<AffectedTestFile>, WalkStatus) {
        if seeds.is_empty() {
            return (Vec::new(), WalkStatus::complete());
        }
        // `affected_tests` refuses more than `MAX_NEIGHBOR_TARGETS` targets
        // outright rather than trimming, so a change touching more symbols
        // than that is asked in chunks and the answers unioned. Chunking
        // keeps the answer complete: each chunk is a full walk from its own
        // seeds, and a test's distance is the shortest any chunk reported.
        // Trimming to the cap instead would drop tests reachable only from the
        // seeds that did not fit, with nothing in the report to say so.
        let engine = StoreQueryEngine::new(self.store).with_stacked(self.stacked);
        let mut nearest: HashMap<String, u32> = HashMap::new();
        let mut status = WalkStatus::complete();
        let mut unmatched: BTreeSet<String> = BTreeSet::new();

        let preloaded_test_symbols = match engine.latest_test_entry_symbols() {
            Ok(symbols) => Some(symbols),
            Err(err) => {
                status.push_reason(WalkIncompleteReason::ResolutionUnavailable);
                status.push_detail(format!("test entry symbol lookup failed: {err}"));
                None
            }
        };

        for chunk in seeds.chunks(devmap_query::MAX_NEIGHBOR_TARGETS) {
            let report = match preloaded_test_symbols.as_ref() {
                Some(symbols) => engine.affected_tests_with_symbols(
                    chunk,
                    TESTS_BUDGET,
                    0.0,
                    depth as usize,
                    symbols,
                ),
                None => engine.affected_tests(chunk, TESTS_BUDGET, 0.0, depth as usize),
            };
            let report = match report {
                Ok(report) => report,
                Err(err) => {
                    status.push_reason(WalkIncompleteReason::ResolutionUnavailable);
                    status.push_detail(format!("affected-tests query failed: {err}"));
                    continue;
                }
            };
            collect_response_status(&report.tests, &mut status);
            collect_response_status(&report.blast_radius.layers, &mut status);
            unmatched.extend(report.blast_radius.unmatched_targets.iter().cloned());
            if report.tests.truncated {
                status.push_detail("affected-tests list truncated by token budget");
            }
            if report.blast_radius.layers.truncated {
                status.push_detail("affected-tests blast layers truncated by token budget");
            }
            for test in &report.tests.items {
                let distance = test.depth as u32;
                nearest
                    .entry(test.path.clone())
                    .and_modify(|held| *held = (*held).min(distance))
                    .or_insert(distance);
            }
        }
        if let Some(note) = format_unmatched_targets("affected-tests walk", &unmatched) {
            status.push_reason(WalkIncompleteReason::UnmatchedTargets);
            status.push_detail(note);
        }

        let mut tests: Vec<AffectedTestFile> = nearest
            .into_iter()
            .map(|(path, distance)| AffectedTestFile { path, distance })
            .collect();
        tests.sort_by(|a, b| a.distance.cmp(&b.distance).then(a.path.cmp(&b.path)));
        (tests, status)
    }

    fn resolve_symptom(&self, symptom: &str) -> Vec<String> {
        // An exact node id wins outright: a caller who pasted one from another
        // devmap answer means that symbol and not everything sharing its name.
        // A bare path is checked too — naming a whole file is a legitimate
        // question, and the file node is the only node that answers it.
        if self.file_nodes.contains(symptom)
            || self
                .by_file
                .values()
                .flatten()
                .any(|s| s.qualified_name == symptom)
        {
            return vec![symptom.to_string()];
        }
        // Otherwise match by name against the symbol table directly rather
        // than through `search`. `SymbolHit` carries a *bare* `symbol_name`
        // and a `file_path` but no qualified name, and rebuilding the node id
        // from those two is wrong for anything a type owns — `Thing.method`
        // would be reconstructed as `file::method`, which names nothing. The
        // table already holds the qualified name, so this reads it.
        let mut matches: Vec<String> = self
            .by_file
            .values()
            .flatten()
            .filter(|symbol| {
                let Some((_, name)) = symbol.qualified_name.split_once("::") else {
                    return false;
                };
                // Either the whole symbol half (`Thing.method`) or its last
                // dotted segment (`method`), so both spellings a caller might
                // reach for resolve.
                name == symptom || name.rsplit('.').next() == Some(symptom)
            })
            .map(|symbol| symbol.qualified_name.clone())
            .collect();
        // A total order, so two runs over one index seed the cone identically.
        matches.sort();
        matches.dedup();
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::{file_of, fold_band};
    use std::collections::HashMap;

    fn band(nodes: &[&str], distance: u32) -> HashMap<String, (String, u32)> {
        let mut nearest = HashMap::new();
        let owned: Vec<String> = nodes.iter().map(|n| n.to_string()).collect();
        fold_band(&owned, distance, &mut nearest);
        nearest
    }

    /// The defect an end-to-end fixture could not reach. A walk's own results
    /// include the file nodes it routed through, and each of those has no span
    /// to look at — so none of them is an impacted symbol.
    #[test]
    fn a_file_node_in_a_band_is_not_an_impacted_symbol() {
        let folded = band(
            &[
                "src/lib.rs::caller",
                "src/lib.rs",
                "src/other.rs",
                "src/other.rs::thing",
            ],
            1,
        );
        let mut kept: Vec<&String> = folded.keys().collect();
        kept.sort();
        assert_eq!(
            kept,
            vec!["src/lib.rs::caller", "src/other.rs::thing"],
            "only nodes naming a symbol survive; a bare path has no span and \
             would be counted among its own file's symbols"
        );
    }

    #[test]
    fn a_symbol_reached_twice_keeps_its_shortest_distance() {
        let mut nearest = HashMap::new();
        fold_band(&["a.rs::x".to_string()], 3, &mut nearest);
        fold_band(&["a.rs::x".to_string()], 1, &mut nearest);
        assert_eq!(nearest["a.rs::x"].1, 1);
        // And a later, longer route must not push it back out.
        fold_band(&["a.rs::x".to_string()], 5, &mut nearest);
        assert_eq!(nearest["a.rs::x"].1, 1);
    }

    #[test]
    fn a_folded_symbol_carries_the_file_its_id_names() {
        let folded = band(&["src/deep/mod.rs::Thing.method"], 2);
        assert_eq!(folded["src/deep/mod.rs::Thing.method"].0, "src/deep/mod.rs");
    }

    #[test]
    fn a_node_id_splits_on_its_first_separator() {
        assert_eq!(
            file_of("src/lib.rs::Thing.method"),
            Some("src/lib.rs"),
            "the symbol half may itself be qualified; the path is what precedes \
             the first separator"
        );
    }

    #[test]
    fn a_bare_file_node_has_no_symbol_half() {
        assert_eq!(file_of("src/lib.rs"), None);
    }

    #[test]
    fn a_path_containing_a_colon_still_splits_at_the_separator() {
        assert_eq!(file_of("src/od:d/name.rs::f"), Some("src/od:d/name.rs"));
    }

    mod stacked_tests {
        use crate::StoreGraph;
        use dc_regress::{BlobIdentity, CodeGraph, Unavailable};
        use devmap_query::{provision_stacked_worktree, StackedStore};
        use devmap_store::{GenerationWriteOpts, Store};
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(1);

        fn temp_dir(tag: &str) -> PathBuf {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dc-regress-store-stacked-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = remove_readonly_tree(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[cfg(unix)]
        fn remove_readonly_tree(path: &Path) -> std::io::Result<()> {
            use std::os::unix::fs::PermissionsExt;
            if !path.exists() {
                return Ok(());
            }
            if let Ok(meta) = fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                if meta.is_dir() {
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(path, perms);
                    if let Ok(entries) = fs::read_dir(path) {
                        for entry in entries.flatten() {
                            let _ = remove_readonly_tree(&entry.path());
                        }
                    }
                    fs::remove_dir(path)
                } else {
                    perms.set_mode(0o644);
                    let _ = fs::set_permissions(path, perms);
                    fs::remove_file(path)
                }
            } else {
                Ok(())
            }
        }

        #[cfg(not(unix))]
        fn remove_readonly_tree(path: &Path) -> std::io::Result<()> {
            if path.exists() {
                fs::remove_dir_all(path)
            } else {
                Ok(())
            }
        }

        fn git(cwd: &Path, args: &[&str]) -> String {
            let out = Command::new("git")
                .current_dir(cwd)
                .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn index_repo(anchor: &Path, rels: &[&str]) -> Store {
            let db_path = anchor.join(".devmap/codeintel/devmap.sqlite");
            fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let store = Store::open(&db_path).unwrap();
            let canon = anchor.canonicalize().unwrap();
            store.bind_repo_root(&canon).unwrap();
            let exts: Vec<_> = rels
                .iter()
                .map(|rel| {
                    devmap_extract::extract_file(
                        rel,
                        &fs::read_to_string(anchor.join(rel)).unwrap(),
                    )
                })
                .collect();
            let mut resolver = devmap_resolve::Resolver::new();
            resolver.index_extractions(&exts);
            let res = resolver.resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            let head = git(anchor, &["rev-parse", "HEAD"]);
            store
                .save_generation_with_metadata(
                    &exts,
                    &res,
                    &analysis,
                    GenerationWriteOpts::default(),
                    &head,
                )
                .unwrap();
            let _ = store.write_latest_csr_sidecar().unwrap();
            store
        }

        fn setup_stacked_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, String, String, Store) {
            let root = temp_dir(tag);
            let anchor = root.join("anchor");
            fs::create_dir_all(anchor.join("src")).unwrap();
            fs::create_dir_all(anchor.join("tests")).unwrap();
            fs::write(
                anchor.join("src/lib.rs"),
                "pub fn target_fn(x: i32) -> i32 {\n    x + 1\n}\n",
            )
            .unwrap();
            fs::write(
                anchor.join("src/base_caller.rs"),
                "use crate::lib::target_fn;\npub fn base_caller() -> i32 {\n    target_fn(1)\n}\n",
            )
            .unwrap();
            fs::write(
                anchor.join("tests/base_test.rs"),
                "use crate::base_caller::base_caller;\n#[test]\nfn base_smoke() {\n    assert_eq!(base_caller(), 2);\n}\n",
            )
            .unwrap();

            git(&anchor, &["init", "-b", "main"]);
            git(&anchor, &["add", "."]);
            git(&anchor, &["commit", "-m", "initial"]);
            let c1 = git(&anchor, &["rev-parse", "HEAD"]);

            // Commit c2 changes `target_fn` so blast/suspects have a real commit diff.
            fs::write(
                anchor.join("src/lib.rs"),
                "pub fn target_fn(x: i32) -> i32 {\n    x + 42\n}\n",
            )
            .unwrap();
            git(&anchor, &["add", "src/lib.rs"]);
            git(&anchor, &["commit", "-m", "change target_fn"]);
            let c2 = git(&anchor, &["rev-parse", "HEAD"]);

            let store = index_repo(
                &anchor,
                &["src/lib.rs", "src/base_caller.rs", "tests/base_test.rs"],
            );

            let lane = root.join("lane");
            git(
                &anchor,
                &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
            );
            provision_stacked_worktree(&anchor, &lane).unwrap();
            (root, anchor, lane, c1, c2, store)
        }

        #[test]
        fn stacked_store_reflects_delta_additions_in_blast_suspects_and_affected_tests() {
            let (root, anchor, lane, c1, c2, base_store) = setup_stacked_fixture("additions");

            // Add a new caller and a new test in the stacked worktree and sync delta.sqlite.
            fs::write(
                lane.join("src/delta_caller.rs"),
                "use crate::lib::target_fn;\npub fn delta_symptom() -> i32 {\n    target_fn(7)\n}\n",
            )
            .unwrap();
            fs::write(
                lane.join("tests/delta_test.rs"),
                "use crate::lib::target_fn;\n#[test]\nfn test_delta_target() {\n    assert_eq!(target_fn(1), 43);\n}\n",
            )
            .unwrap();

            let mut stacked = StackedStore::open(&lane).unwrap();
            stacked.sync_worktree().unwrap();
            assert!(stacked.has_delta_changes());

            // Single-store graph does NOT see lane delta edits (backward compatibility preserved).
            let single = StoreGraph::new(&base_store, &anchor).unwrap();
            assert!(single.resolve_symptom("delta_symptom").is_empty());
            let single_blast = dc_regress::blast(&anchor, &single, &c1, &c2, 3);
            assert!(
                !single_blast
                    .impacted
                    .iter()
                    .any(|s| s.qualified_name == "src/delta_caller.rs::delta_symptom"),
                "single-store blast should not see delta symbols"
            );

            // Stacked graph sees delta symbols, delta edges, and delta tests.
            let graph = StoreGraph::from_stacked(&stacked).unwrap();
            assert_eq!(
                graph.resolve_symptom("delta_symptom"),
                vec!["src/delta_caller.rs::delta_symptom".to_string()]
            );
            assert_eq!(
                graph.resolve_symptom("src/delta_caller.rs"),
                vec!["src/delta_caller.rs".to_string()]
            );

            // Untouched base file keeps git Blob basis; delta-edited file carries Worktree basis.
            let (_, base_basis) = graph.symbols_in("src/lib.rs");
            assert!(matches!(base_basis, BlobIdentity::Blob(_)));
            let (delta_syms, delta_basis) = graph.symbols_in("src/delta_caller.rs");
            assert!(!delta_syms.is_empty());
            assert!(matches!(delta_basis, BlobIdentity::Worktree { .. }));

            // Cone from delta symptom reaches committed target_fn.
            let (cone, status) = graph.cone("src/delta_caller.rs::delta_symptom", 3);
            assert!(
                status.is_complete(),
                "cone from delta symptom should be complete: {status:?}"
            );
            assert!(
                cone.iter()
                    .any(|e| e.qualified_name == "src/lib.rs::target_fn"),
                "cone from delta symptom should reach src/lib.rs::target_fn: {cone:?}"
            );

            // Suspects for delta symptom blames commit c2 (which edited target_fn).
            let until = graph.indexed_head().unwrap().to_string();
            let suspect_report =
                dc_regress::suspects(&lane, &graph, "delta_symptom", &c1, &until, 3);
            assert!(
                suspect_report.suspects.iter().any(|s| s.commit == c2),
                "suspects should find c2 via delta edge: {:?}",
                suspect_report
            );

            // Blast from c1..c2 includes delta_symptom in impacted and delta_test.rs in affected_tests.
            let blast_report = dc_regress::blast(&lane, &graph, &c1, &until, 3);
            assert!(
                blast_report
                    .impacted
                    .iter()
                    .any(|s| s.qualified_name == "src/delta_caller.rs::delta_symptom"),
                "blast impacted missing delta_symptom: {:?}",
                blast_report.impacted
            );
            assert!(
                blast_report
                    .tests
                    .iter()
                    .any(|t| t.path == "tests/delta_test.rs"),
                "blast tests missing tests/delta_test.rs: {:?}",
                blast_report.tests
            );

            drop(graph);
            drop(stacked);
            drop(base_store);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn stacked_store_reflects_delta_tombstones_in_blast_suspects_and_affected_tests() {
            let (root, _anchor, lane, c1, _c2, _base_store) = setup_stacked_fixture("tombstones");

            // Delete base_caller.rs and rewrite base_test.rs so neither depends on target_fn anymore.
            fs::remove_file(lane.join("src/base_caller.rs")).unwrap();
            fs::write(
                lane.join("tests/base_test.rs"),
                "#[test]\nfn base_smoke() {\n    assert_eq!(1 + 1, 2);\n}\n",
            )
            .unwrap();

            let mut stacked = StackedStore::open(&lane).unwrap();
            stacked.sync_worktree().unwrap();
            assert!(stacked.has_delta_changes());

            let graph =
                StoreGraph::new_with_stacked(stacked.base_store(), Some(&stacked), &lane).unwrap();

            // Tombstoned base_caller is gone from symptom resolution and blast/affected_tests.
            assert!(graph.resolve_symptom("base_caller").is_empty());
            assert!(graph.resolve_symptom("src/base_caller.rs").is_empty());

            let until = graph.indexed_head().unwrap().to_string();
            let suspect_report = dc_regress::suspects(&lane, &graph, "base_caller", &c1, &until, 3);
            assert!(
                suspect_report
                    .unavailable
                    .iter()
                    .any(|u| matches!(u, Unavailable::SymptomNotFound { .. })),
                "tombstoned symptom should report SymptomNotFound: {:?}",
                suspect_report.unavailable
            );

            let blast_report = dc_regress::blast(&lane, &graph, &c1, &until, 3);
            assert!(
                !blast_report
                    .impacted
                    .iter()
                    .any(|s| s.qualified_name == "src/base_caller.rs::base_caller"),
                "tombstoned base_caller should not appear in blast impacted: {:?}",
                blast_report.impacted
            );
            assert!(
                !blast_report
                    .tests
                    .iter()
                    .any(|t| t.path == "tests/base_test.rs"),
                "rewritten base_test.rs without target_fn call should not appear in tests: {:?}",
                blast_report.tests
            );

            drop(graph);
            drop(stacked);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn store_graph_reports_depth_cap_across_cone_impacted_and_affected_tests() {
            let root = temp_dir("depth-cap");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::create_dir_all(root.join("tests")).unwrap();
            fs::write(
                root.join("src/chain.rs"),
                "\
pub fn f0(x: i32) -> i32 { x + 1 }
pub fn f1(x: i32) -> i32 { f0(x) }
pub fn f2(x: i32) -> i32 { f1(x) }
pub fn f3(x: i32) -> i32 { f2(x) }
pub fn f4(x: i32) -> i32 { f3(x) }
#[test]
fn reaches_end_of_chain() {
    let _ = f4(1);
}
",
            )
            .unwrap();

            git(&root, &["init", "-b", "main"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-m", "initial"]);
            let c1 = git(&root, &["rev-parse", "HEAD"]);

            fs::write(
                root.join("src/chain.rs"),
                "\
pub fn f0(x: i32) -> i32 { x + 2 }
pub fn f1(x: i32) -> i32 { f0(x) }
pub fn f2(x: i32) -> i32 { f1(x) }
pub fn f3(x: i32) -> i32 { f2(x) }
pub fn f4(x: i32) -> i32 { f3(x) }
#[test]
fn reaches_end_of_chain() {
    let _ = f4(1);
}
",
            )
            .unwrap();
            git(&root, &["add", "src/chain.rs"]);
            git(&root, &["commit", "-m", "edit f0"]);
            let c2 = git(&root, &["rev-parse", "HEAD"]);

            let store = index_repo(&root, &["src/chain.rs"]);
            let graph = StoreGraph::new(&store, &root).unwrap();

            // Depth 2 stops before reaching the end of the 4-hop chain in all three walks.
            let (_cone, cone_status) = graph.cone("src/chain.rs::f4", 2);
            assert!(
                cone_status
                    .reasons
                    .contains(&dc_regress::WalkIncompleteReason::DepthCapped),
                "cone at depth 2 should report depth_capped: {cone_status:?}"
            );

            let (_impacted, impact_status) = graph.impacted(&["src/chain.rs::f0".to_string()], 2);
            assert!(
                impact_status
                    .reasons
                    .contains(&dc_regress::WalkIncompleteReason::DepthCapped),
                "impacted at depth 2 should report depth_capped: {impact_status:?}"
            );

            let (_tests, tests_status) = graph.affected_tests(&["src/chain.rs::f0".to_string()], 2);
            assert!(
                tests_status
                    .reasons
                    .contains(&dc_regress::WalkIncompleteReason::DepthCapped),
                "affected_tests at depth 2 should report depth_capped: {tests_status:?}"
            );

            // BlastReport carries complete: false + ImpactIncomplete and AffectedTestsIncomplete with depth_capped.
            let capped_report = dc_regress::blast(&root, &graph, &c1, &c2, 2);
            assert!(!capped_report.complete);
            assert!(
                capped_report.unavailable.iter().any(|u| matches!(
                    u,
                    Unavailable::ImpactIncomplete { reasons, .. }
                        if reasons == &[dc_regress::WalkIncompleteReason::DepthCapped]
                )),
                "BlastReport should record impact_incomplete with depth_capped: {:?}",
                capped_report.unavailable
            );
            assert!(
                capped_report.unavailable.iter().any(|u| matches!(
                    u,
                    Unavailable::AffectedTestsIncomplete { reasons, .. }
                        if reasons == &[dc_regress::WalkIncompleteReason::DepthCapped]
                )),
                "BlastReport should record affected_tests_incomplete with depth_capped: {:?}",
                capped_report.unavailable
            );

            // Raising depth to 6 completes all three walks cleanly.
            let (_cone_full, cone_full_status) = graph.cone("src/chain.rs::f4", 6);
            assert!(
                cone_full_status.is_complete(),
                "cone at depth 6 should be complete: {cone_full_status:?}"
            );
            let (_imp_full, imp_full_status) = graph.impacted(&["src/chain.rs::f0".to_string()], 6);
            assert!(
                imp_full_status.is_complete(),
                "impacted at depth 6 should be complete: {imp_full_status:?}"
            );
            let (tests_full, tests_full_status) =
                graph.affected_tests(&["src/chain.rs::f0".to_string()], 6);
            assert!(
                tests_full_status.is_complete(),
                "affected_tests at depth 6 should be complete: {tests_full_status:?}"
            );
            assert!(
                tests_full.iter().any(|t| t.path == "src/chain.rs"),
                "affected_tests at depth 6 should find src/chain.rs: {tests_full:?}"
            );

            let full_report = dc_regress::blast(&root, &graph, &c1, &c2, 6);
            assert!(
                full_report.complete,
                "blast at depth 6 should be complete: {:?}",
                full_report.unavailable
            );

            drop(graph);
            drop(store);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn depth_limited_suspects_and_blast_propagate_devmap_query_reason() {
            let root = temp_dir("depth-limit");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(
                root.join("src/leaf.rs"),
                "pub fn leaf(x: i32) -> i32 {\n    x + 1\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/mid.rs"),
                "use crate::leaf::leaf;\npub fn mid(x: i32) -> i32 {\n    leaf(x)\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/entry.rs"),
                "use crate::mid::mid;\npub fn entry(x: i32) -> i32 {\n    mid(x)\n}\n",
            )
            .unwrap();

            git(&root, &["init", "-b", "main"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-m", "initial"]);
            let c1 = git(&root, &["rev-parse", "HEAD"]);

            fs::write(
                root.join("src/leaf.rs"),
                "pub fn leaf(x: i32) -> i32 {\n    x + 2\n}\n",
            )
            .unwrap();
            git(&root, &["add", "src/leaf.rs"]);
            git(&root, &["commit", "-m", "edit leaf"]);
            let c2 = git(&root, &["rev-parse", "HEAD"]);

            let store = index_repo(&root, &["src/leaf.rs", "src/mid.rs", "src/entry.rs"]);
            let graph = StoreGraph::new(&store, &root).unwrap();

            // Depth 1 from entry stops before leaf: suspects must report complete=false with the
            // depth-limit reason from devmap-query inside ConeIncomplete.
            let suspect_report = dc_regress::suspects(&root, &graph, "entry", &c1, &c2, 1);
            assert!(
                !suspect_report.complete,
                "depth-1 cone over 2-hop chain must be incomplete: {suspect_report:#?}"
            );
            let cone_gap = suspect_report
                .unavailable
                .iter()
                .find_map(|u| match u {
                    Unavailable::ConeIncomplete { reason, .. } => {
                        Some((reason.clone(), u.describe()))
                    }
                    _ => None,
                })
                .expect("expected ConeIncomplete in suspects report");
            assert!(
                cone_gap.0.as_deref().is_some_and(|r| r.contains("depth")),
                "ConeIncomplete should carry depth-limit reason from devmap-query: {cone_gap:?}"
            );

            // Depth 1 inbound blast from leaf stops before entry: blast must report complete=false
            // with the depth-limit reason from devmap-query inside ImpactIncomplete.
            let blast_report = dc_regress::blast(&root, &graph, &c1, &c2, 1);
            assert!(
                !blast_report.complete,
                "depth-1 blast over 2-hop chain must be incomplete: {blast_report:#?}"
            );
            let impact_gap = blast_report
                .unavailable
                .iter()
                .find_map(|u| match u {
                    Unavailable::ImpactIncomplete { reason, .. } => {
                        Some((reason.clone(), u.describe()))
                    }
                    _ => None,
                })
                .expect("expected ImpactIncomplete in blast report");
            assert!(
                impact_gap
                    .0
                    .as_deref()
                    .is_some_and(|r| r.contains("depth")),
                "ImpactIncomplete should carry depth-limit reason from devmap-query: {impact_gap:?}"
            );

            drop(graph);
            drop(store);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn store_graph_reports_node_cap_unmatched_targets_coverage_gap_and_unavailable_resolution()
        {
            use dc_regress::WalkIncompleteReason;

            // 1. Unavailable resolution: empty store with no persisted generation.
            let empty_root = temp_dir("empty-gen");
            let empty_db = empty_root.join(".devmap/codeintel/devmap.sqlite");
            fs::create_dir_all(empty_db.parent().unwrap()).unwrap();
            let empty_store = Store::open(&empty_db).unwrap();
            let empty_graph = StoreGraph::new(&empty_store, &empty_root).unwrap();

            let (_, cone_unavail) = empty_graph.cone("src/lib.rs::f", 3);
            assert!(
                cone_unavail
                    .reasons
                    .contains(&WalkIncompleteReason::ResolutionUnavailable),
                "empty store cone should report resolution_unavailable: {cone_unavail:?}"
            );
            let (_, imp_unavail) = empty_graph.impacted(&["src/lib.rs::f".to_string()], 3);
            assert!(
                imp_unavail
                    .reasons
                    .contains(&WalkIncompleteReason::ResolutionUnavailable),
                "empty store impacted should report resolution_unavailable: {imp_unavail:?}"
            );
            let (_, tests_unavail) = empty_graph.affected_tests(&["src/lib.rs::f".to_string()], 3);
            assert!(
                tests_unavail
                    .reasons
                    .contains(&WalkIncompleteReason::ResolutionUnavailable),
                "empty store affected_tests should report resolution_unavailable: {tests_unavail:?}"
            );

            drop(empty_graph);
            drop(empty_store);
            let _ = remove_readonly_tree(&empty_root);

            // 2. Node cap (per-layer sample omission > 50 callers) and unmatched targets.
            let wide_root = temp_dir("wide-and-unmatched");
            fs::create_dir_all(wide_root.join("src")).unwrap();
            let mut body = String::from("pub fn hub(x: i32) -> i32 { x + 1 }\n");
            for i in 0..60 {
                body.push_str(&format!("pub fn caller_{i}(x: i32) -> i32 {{ hub(x) }}\n"));
            }
            fs::write(wide_root.join("src/wide.rs"), body).unwrap();
            git(&wide_root, &["init", "-b", "main"]);
            git(&wide_root, &["add", "."]);
            git(&wide_root, &["commit", "-m", "wide"]);

            let wide_store = index_repo(&wide_root, &["src/wide.rs"]);
            let wide_graph = StoreGraph::new(&wide_store, &wide_root).unwrap();

            let (_, node_cap_status) = wide_graph.impacted(&["src/wide.rs::hub".to_string()], 3);
            assert!(
                node_cap_status
                    .reasons
                    .contains(&WalkIncompleteReason::NodeCapped),
                "impacted with >50 callers in one band should report node_capped: {node_cap_status:?}"
            );

            let (_, unmatched_imp) = wide_graph.impacted(
                &[
                    "src/wide.rs::caller_0".to_string(),
                    "src/wide.rs::does_not_exist".to_string(),
                ],
                3,
            );
            assert!(
                unmatched_imp
                    .reasons
                    .contains(&WalkIncompleteReason::UnmatchedTargets),
                "impacted with missing target should report unmatched_targets: {unmatched_imp:?}"
            );

            let (_, unmatched_tests) = wide_graph.affected_tests(
                &[
                    "src/wide.rs::caller_0".to_string(),
                    "src/wide.rs::does_not_exist".to_string(),
                ],
                3,
            );
            assert!(
                unmatched_tests
                    .reasons
                    .contains(&WalkIncompleteReason::UnmatchedTargets),
                "affected_tests with missing target should report unmatched_targets: {unmatched_tests:?}"
            );

            drop(wide_graph);
            drop(wide_store);
            let _ = remove_readonly_tree(&wide_root);

            // 3. Coverage gap: a file with a syntax error / failed parse in the index.
            let gap_root = temp_dir("coverage-gap");
            fs::create_dir_all(gap_root.join("src")).unwrap();
            fs::write(
                gap_root.join("src/good.rs"),
                "pub fn leaf(x: i32) -> i32 { x + 1 }\npub fn mid(x: i32) -> i32 { leaf(x) }\n",
            )
            .unwrap();
            fs::write(
                gap_root.join("src/broken.rs"),
                "pub fn broken( { {{{{ invalid syntax !!!\n",
            )
            .unwrap();
            git(&gap_root, &["init", "-b", "main"]);
            git(&gap_root, &["add", "."]);
            git(&gap_root, &["commit", "-m", "with broken file"]);

            let gap_store = index_repo(&gap_root, &["src/good.rs", "src/broken.rs"]);
            let gap_graph = StoreGraph::new(&gap_store, &gap_root).unwrap();

            let (_, gap_imp) = gap_graph.impacted(&["src/good.rs::leaf".to_string()], 3);
            assert!(
                gap_imp.reasons.contains(&WalkIncompleteReason::CoverageGap),
                "impacted over index with parse failure should report coverage_gap: {gap_imp:?}"
            );

            drop(gap_graph);
            drop(gap_store);
            let _ = remove_readonly_tree(&gap_root);
        }

        #[test]
        fn parse_gap_and_multi_seed_blast_deduplicate_reason_without_claiming_depth_cap() {
            let root = temp_dir("parse-gap");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(
                root.join("src/lib.rs"),
                "pub fn alpha(x: i32) -> i32 {\n    x + 1\n}\n\npub fn beta(x: i32) -> i32 {\n    x + 2\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/broken.rs"),
                "pub fn broken( {\n    let = ;\n",
            )
            .unwrap();

            git(&root, &["init", "-b", "main"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-m", "initial"]);
            let c1 = git(&root, &["rev-parse", "HEAD"]);

            // Modify both alpha and beta so blast seeds two symbols and runs impact_layered twice.
            fs::write(
                root.join("src/lib.rs"),
                "pub fn alpha(x: i32) -> i32 {\n    x + 10\n}\n\npub fn beta(x: i32) -> i32 {\n    x + 20\n}\n",
            )
            .unwrap();
            git(&root, &["add", "src/lib.rs"]);
            git(&root, &["commit", "-m", "edit both symbols"]);
            let c2 = git(&root, &["rev-parse", "HEAD"]);

            let store = index_repo(&root, &["src/lib.rs", "src/broken.rs"]);
            let graph = StoreGraph::new(&store, &root).unwrap();

            let report1 = dc_regress::blast(&root, &graph, &c1, &c2, 3);
            let report2 = dc_regress::blast(&root, &graph, &c1, &c2, 3);
            assert_eq!(
                report1, report2,
                "repeated blast runs over the same index must produce identical reports"
            );
            assert_eq!(report1.seeds.len(), 2);
            assert!(!report1.complete);

            let (reason, described) = report1
                .unavailable
                .iter()
                .find_map(|u| match u {
                    Unavailable::ImpactIncomplete { reason, .. } => {
                        Some((reason.clone(), u.describe()))
                    }
                    _ => None,
                })
                .expect("expected ImpactIncomplete for parse gap");
            let reason = reason.expect("expected parse-gap reason");
            assert!(
                reason.to_ascii_lowercase().contains("parse"),
                "expected parse failure reason, got: {reason}"
            );
            assert_eq!(
                reason.matches("partial_parse").count(),
                1,
                "repeated per-seed parse-gap reasons must be deduplicated: {reason}"
            );
            assert!(
                !described.contains("stopped at depth"),
                "parse-gap refusal must not claim the walk stopped at a depth cap: {described}"
            );

            drop(graph);
            drop(store);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn unmatched_target_in_affected_tests_and_impacted_reports_structured_reason() {
            let (root, anchor, _lane, _c1, _c2, store) = setup_stacked_fixture("unmatched");
            let graph = StoreGraph::new(&store, &anchor).unwrap();

            let (_, impact_status) = graph.impacted(&["src/lib.rs::does_not_exist".to_string()], 3);
            assert!(impact_status.is_incomplete());
            let impact_reason = impact_status
                .bounded_reason()
                .expect("unmatched impact target should carry a reason");
            assert!(
                impact_reason.contains("unmatched target")
                    && impact_reason.contains("src/lib.rs::does_not_exist"),
                "unexpected impact reason: {impact_reason}"
            );

            let (_, tests_status) =
                graph.affected_tests(&["src/lib.rs::does_not_exist".to_string()], 3);
            assert!(tests_status.is_incomplete());
            let tests_reason = tests_status
                .bounded_reason()
                .expect("unmatched affected_tests target should carry a reason");
            assert!(
                tests_reason.contains("unmatched target")
                    && tests_reason.contains("src/lib.rs::does_not_exist"),
                "unexpected affected_tests reason: {tests_reason}"
            );

            drop(graph);
            drop(store);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn multi_seed_impacted_and_hoisted_affected_tests_preserve_parity() {
            let root = temp_dir("multi-seed-parity");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::create_dir_all(root.join("tests")).unwrap();

            // Create > MAX_NEIGHBOR_TARGETS seeds so affected_tests spans
            // multiple chunks while reusing one hoisted latest_test_entry_symbols.
            let seed_count = devmap_query::MAX_NEIGHBOR_TARGETS + 4;
            let mut lib_src = String::new();
            let mut caller_src = String::new();
            let mut test_src = String::new();
            let mut seeds = Vec::with_capacity(seed_count);
            for i in 0..seed_count {
                lib_src.push_str(&format!("pub fn leaf_{i}() -> i32 {{ {i} }}\n"));
                caller_src.push_str(&format!(
                    "pub fn caller_{i}() -> i32 {{ crate::leaf_{i}() }}\n"
                ));
                test_src.push_str(&format!(
                    "#[test]\nfn test_leaf_{i}() {{ assert_eq!(caller_{i}(), {i}); }}\n"
                ));
                seeds.push(format!("src/lib.rs::leaf_{i}"));
            }
            fs::write(root.join("src/lib.rs"), lib_src).unwrap();
            fs::write(root.join("src/callers.rs"), caller_src).unwrap();
            fs::write(root.join("tests/all_test.rs"), test_src).unwrap();

            let db_path = root.join("index.sqlite");
            let store = Store::open(&db_path).unwrap();
            let extractions = vec![
                devmap_extract::extract_file(
                    "src/lib.rs",
                    &fs::read_to_string(root.join("src/lib.rs")).unwrap(),
                ),
                devmap_extract::extract_file(
                    "src/callers.rs",
                    &fs::read_to_string(root.join("src/callers.rs")).unwrap(),
                ),
                devmap_extract::extract_file(
                    "tests/all_test.rs",
                    &fs::read_to_string(root.join("tests/all_test.rs")).unwrap(),
                ),
            ];
            let mut resolver = devmap_resolve::Resolver::new();
            resolver.index_extractions(&extractions);
            let resolution = resolver.resolve_all(&extractions).unwrap();
            let analysis = devmap_analyze::analyze(&extractions, &resolution);
            store
                .save_generation(&extractions, &resolution, &analysis)
                .unwrap();

            // Depth 3, not 2: the inbound walk follows containment, so the
            // test functions at depth 2 still have one inbound edge (their
            // file node, `tests/all_test.rs`) and a depth-2 walk is honestly
            // reported as "stopped at depth 2" since #103 carries
            // `walk_incomplete` into `WalkStatus`. At depth 3 the walk
            // runs out of graph, so a depth-cap reason here would be a defect.
            //
            // What remains is the namesake cap: more than
            // `MAX_NEIGHBOR_TARGETS` seeds is necessarily more than
            // `MAX_NAMESAKE_NAMES` names, and devmap-query reports the names it
            // did not look up rather than letting a capped ledger check read
            // as a clean one. That reason is expected; any other (unmatched
            // target, truncation, omitted band members, depth cap, a failed
            // query) would mean the multi-seed walk lost something.
            // `affected_tests` reads no namesake ledger, so it must be fully
            // complete.
            let depth = 3;
            let only_namesake_cap = |status: &dc_regress::WalkStatus, what: &str| {
                let reason = status.bounded_reason().unwrap_or_else(|| {
                    panic!("{what}: expected the namesake-cap reason, got {status:?}")
                });
                assert!(
                    reason.contains("unresolved_namesakes.names_not_checked"),
                    "{what}: expected the namesake-cap reason: {reason}"
                );
                for clause in reason.split(';').map(str::trim).filter(|c| !c.is_empty()) {
                    assert!(
                        clause.starts_with("the unresolved ledger was checked for")
                            || clause.contains("unresolved_namesakes.names_not_checked"),
                        "{what}: unexpected incompleteness clause {clause:?} in {reason}"
                    );
                }
            };

            let graph = StoreGraph::new(&store, &root).unwrap();
            let (impacted, impact_status) = graph.impacted(&seeds, depth);
            only_namesake_cap(&impact_status, "multi-seed impacted");
            for i in 0..seed_count {
                let expected = format!("src/callers.rs::caller_{i}");
                assert!(
                    impacted.iter().any(|e| e.qualified_name == expected),
                    "missing {expected} from multi-seed impacted: {impacted:?}"
                );
            }

            // An unmatched seed must still be reported, by name.
            let mut with_missing = seeds.clone();
            with_missing.push("src/lib.rs::does_not_exist".to_string());
            let (_, missing_status) = graph.impacted(&with_missing, depth);
            let missing_reason = missing_status
                .bounded_reason()
                .expect("unmatched seed must mark impacted as incomplete with a reason");
            assert!(
                missing_reason.contains("unmatched target")
                    && missing_reason.contains("src/lib.rs::does_not_exist"),
                "unmatched seed must be named in the impacted reason: {missing_reason}"
            );

            // Multi-chunk affected_tests with hoisted test symbols.
            let (tests, tests_status) = graph.affected_tests(&seeds, depth);
            // affected_tests reads no namesake ledger, so at a depth the
            // walk exhausts it must come back complete across both chunks.
            assert!(
                !tests_status.is_incomplete(),
                "expected complete affected_tests: {tests_status:?}"
            );
            assert!(
                tests.iter().any(|t| t.path == "tests/all_test.rs"),
                "expected tests/all_test.rs in hoisted affected_tests: {tests:?}"
            );

            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn stacked_store_resolves_worktree_head_and_attributes_stacked_branch_commits() {
            let (root, _anchor, lane, _c1, c2, _base_store) = setup_stacked_fixture("branch-head");

            // Make a new commit `c3` on the stacked branch modifying `src/lib.rs`.
            fs::write(
                lane.join("src/lib.rs"),
                "pub fn target_fn(x: i32) -> i32 {\n    x + 100\n}\n",
            )
            .unwrap();
            git(&lane, &["add", "src/lib.rs"]);
            git(&lane, &["commit", "-m", "stacked branch edit"]);
            let c3 = git(&lane, &["rev-parse", "HEAD"]);
            assert_ne!(c3, c2);

            // Also add an uncommitted delta caller in the stacked worktree.
            fs::write(
                lane.join("src/branch_caller.rs"),
                "use crate::lib::target_fn;\npub fn branch_caller() -> i32 {\n    target_fn(9)\n}\n",
            )
            .unwrap();

            // Before syncing delta.sqlite: indexed_head() already reflects the
            // worktree HEAD (c3), and `src/lib.rs` (whose spans are still from c2)
            // refuses by BlobMismatch rather than matching stale base spans.
            let unsynced = StackedStore::open(&lane).unwrap();
            let unsynced_graph = StoreGraph::from_stacked(&unsynced).unwrap();
            assert_eq!(unsynced_graph.indexed_head(), Some(c3.as_str()));
            let unsynced_blast = dc_regress::blast(&lane, &unsynced_graph, &c2, &c3, 3);
            assert!(
                !unsynced_blast.complete,
                "unsynced stacked commit must refuse stale base spans: {unsynced_blast:?}"
            );
            drop(unsynced_graph);
            drop(unsynced);

            // After syncing delta.sqlite: `src/lib.rs` matches c3's blob, so
            // blast and suspects cleanly attribute commit `c3`.
            let mut stacked = StackedStore::open(&lane).unwrap();
            stacked.sync_worktree().unwrap();
            let graph = StoreGraph::from_stacked(&stacked).unwrap();
            assert_eq!(graph.indexed_head(), Some(c3.as_str()));
            let (_, lib_basis) = graph.symbols_in("src/lib.rs");
            assert!(
                matches!(lib_basis, BlobIdentity::Blob(_)),
                "committed + synced delta file should match HEAD blob: {lib_basis:?}"
            );

            let suspect_report = dc_regress::suspects(&lane, &graph, "base_caller", &c2, &c3, 3);
            assert!(
                suspect_report.suspects.iter().any(|s| s.commit == c3),
                "suspects should blame stacked branch commit c3: {suspect_report:?}"
            );

            let blast_report = dc_regress::blast(&lane, &graph, &c2, &c3, 3);
            assert!(
                blast_report
                    .seeds
                    .iter()
                    .any(|s| s.qualified_name == "src/lib.rs::target_fn"),
                "blast should attribute c3 edit to target_fn: {blast_report:?}"
            );
            assert!(
                blast_report
                    .impacted
                    .iter()
                    .any(|s| s.qualified_name == "src/base_caller.rs::base_caller")
                    && blast_report
                        .impacted
                        .iter()
                        .any(|s| s.qualified_name == "src/branch_caller.rs::branch_caller"),
                "blast should include both base and branch callers: {:?}",
                blast_report.impacted
            );
            drop(graph);

            // An uncommitted edit on top of c3 (synced into delta) must report
            // BlobIdentity::Worktree rather than Blob so edited spans are never
            // matched against c3's stale commit lines.
            fs::write(
                lane.join("src/lib.rs"),
                "// extra line\npub fn target_fn(x: i32) -> i32 {\n    x + 200\n}\n",
            )
            .unwrap();
            stacked.sync_worktree().unwrap();
            let dirty_graph = StoreGraph::from_stacked(&stacked).unwrap();
            let (_, dirty_basis) = dirty_graph.symbols_in("src/lib.rs");
            assert!(
                matches!(dirty_basis, BlobIdentity::Worktree { .. }),
                "uncommitted delta edit must keep Worktree basis: {dirty_basis:?}"
            );

            drop(dirty_graph);
            drop(stacked);
            let _ = remove_readonly_tree(&root);
        }

        #[test]
        fn stacked_store_resolves_worktree_head_not_donor_base_head() {
            let (root, _anchor, lane, c1, c2, _base_store) = setup_stacked_fixture("worktree-head");

            // Advance the stacked worktree's HEAD with a new commit beyond the donor base c2.
            fs::write(
                lane.join("src/lane_caller.rs"),
                "use crate::lib::target_fn;\npub fn lane_caller() -> i32 {\n    target_fn(9)\n}\n",
            )
            .unwrap();
            git(&lane, &["add", "src/lane_caller.rs"]);
            git(&lane, &["commit", "-m", "add lane caller"]);
            let c3 = git(&lane, &["rev-parse", "HEAD"]);
            assert_ne!(c3, c2, "worktree HEAD must advance past donor base head");

            let mut stacked = StackedStore::open(&lane).unwrap();
            stacked.sync_worktree().unwrap();

            let graph = StoreGraph::from_stacked(&stacked).unwrap();
            assert_eq!(
                graph.indexed_head(),
                Some(c3.as_str()),
                "StoreGraph::from_stacked must resolve worktree HEAD, not donor base head"
            );

            let until = graph.indexed_head().unwrap().to_string();
            let suspect_report = dc_regress::suspects(&lane, &graph, "lane_caller", &c1, &until, 3);
            assert!(
                suspect_report.suspects.iter().any(|s| s.commit == c2),
                "suspects at worktree HEAD should find c2 via delta edge: {:?}",
                suspect_report
            );

            // `lane_caller` is added by c3, inside `c1..c3`, and its synced delta
            // bytes match the blob at the worktree HEAD, so blast places it as a
            // seed. Seeds are reported in `seeds` and left out of `impacted`.
            let blast_report = dc_regress::blast(&lane, &graph, &c1, &until, 3);
            assert!(
                blast_report
                    .seeds
                    .iter()
                    .any(|s| s.qualified_name == "src/lane_caller.rs::lane_caller"),
                "blast at worktree HEAD should seed lane_caller: {blast_report:?}"
            );

            drop(graph);
            drop(stacked);
            let _ = remove_readonly_tree(&root);
        }
    }

    #[test]
    fn response_status_classifier_maps_every_signal_without_dropping_any() {
        use super::{classify_walk_incomplete, collect_response_status};
        use dc_regress::{WalkIncompleteReason, WalkStatus};
        use devmap_query::model::{ResolutionAvailability, Response, SourceFreshness};

        let mut status = WalkStatus::complete();
        classify_walk_incomplete(
            "the walk did not complete: stopped at depth 3, stopped at 5000 nodes; \
             the result is a lower bound, not the full blast radius; \
             1 file(s) failed to parse",
            &mut status,
        );
        assert_eq!(
            status.reasons,
            vec![
                WalkIncompleteReason::DepthCapped,
                WalkIncompleteReason::NodeCapped,
                WalkIncompleteReason::CoverageGap,
            ]
        );

        let mut token_status = WalkStatus::complete();
        let truncated_resp: Response<()> = Response {
            index_state: Default::default(),
            recovery_action: None,
            source_freshness: SourceFreshness::unverified("test"),
            items: Vec::new(),
            shown: 0,
            hidden: 5,
            total: 5,
            truncated: true,
            tokens_used: 60_000,
            resolution: ResolutionAvailability::Available,
            walk_incomplete: None,
            honesty: Default::default(),
            note: None,
            rungs: None,
            dead_clusters: None,
            dead_clusters_truncated: 0,
            dead_clusters_incomplete: None,
            unreachable_files: None,
            unwired_candidates: None,
            unwired_excluded: None,
            unwired_incomplete: None,
            excluded: None,
            unresolved_namesakes: None,
            scope: None,
            recovery: None,
            access_accounting: None,
        };
        collect_response_status(&truncated_resp, &mut token_status);
        assert_eq!(
            token_status.reasons,
            vec![WalkIncompleteReason::TokenBudget]
        );

        let mut unavail_status = WalkStatus::complete();
        let unavail_resp: Response<()> = Response {
            resolution: ResolutionAvailability::Unavailable {
                reason: "no persisted generation is available".into(),
            },
            truncated: false,
            ..truncated_resp
        };
        collect_response_status(&unavail_resp, &mut unavail_status);
        assert_eq!(
            unavail_status.reasons,
            vec![WalkIncompleteReason::ResolutionUnavailable]
        );
        assert!(unavail_status
            .details
            .iter()
            .any(|d| d.contains("no persisted generation")));
    }
}
