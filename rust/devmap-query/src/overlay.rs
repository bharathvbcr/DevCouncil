//! Ephemeral Worktree Delta Overlays.
//!
//! Provides support for ephemeral, dirty working tree state overlaid on top of immutable base
//! graph and CAS AST storage. Implements `CAS_TOMBSTONE` marking and Roaring Bitmap chunked
//! bitsets for fast dirty node invalidation fulfilling Milestone 3 (F38).

use devmap_extract::model::Extraction;
use devmap_store::{CsrGraphReader, IncrementalDigestEngine, StoredSymbol};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const CAS_TOMBSTONE: &str = "CAS_TOMBSTONE";

/// Default maximum symbol diagnostics returned per category in [`SemanticConflictsReport`].
pub const DEFAULT_SEMANTIC_CONFLICTS_LIMIT: usize = 16;
/// Hard ceiling on symbol diagnostics returned per category in [`SemanticConflictsReport`].
pub const MAX_SEMANTIC_CONFLICTS_LIMIT: usize = 128;

/// Default maximum outgoing edges inspected per node during 2-hop CSR expansion.
pub const DEFAULT_CONFLICT_PER_NODE_FANOUT_CAP: usize = 64;
/// Default maximum total 2-hop CSR edge visits before stopping traversal.
pub const DEFAULT_CONFLICT_MAX_EDGE_VISITS: usize = 16_384;
/// Default maximum ranked conflict candidate pairs accumulated before capping.
pub const DEFAULT_CONFLICT_MAX_CANDIDATES: usize = 2_048;

/// Fixed-point scale matching `dc-regress`'s deterministic integer scoring.
pub const CONFLICT_SCORE_SCALE: u64 = 1_000;

/// Minimum score for [`ConflictSeverityTier::Critical`] (removed symbols at any hop,
/// and signature changes at distance 0 or 1).
pub const TIER_THRESHOLD_CRITICAL: u64 = 6_500;
/// Minimum score for [`ConflictSeverityTier::High`] (signature changes at distance 2,
/// and direct body-change overlaps at distance 0).
pub const TIER_THRESHOLD_HIGH: u64 = 5_000;
/// Minimum score for [`ConflictSeverityTier::Medium`] (1-hop body-change links).
pub const TIER_THRESHOLD_MEDIUM: u64 = 4_500;

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Classification of how a target modified a symbol relative to the base snapshot.
///
/// Ordered from weakest to strongest evidence (`MovedOnly < Unknown < BodyChanged
/// < SignatureChanged < Removed`), mirroring `dc_regress::rank::EvidenceClass`
/// extended with signature and removal classes from `diff_check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictChangeClass {
    /// AST body and declaration are unchanged; the symbol was only moved or reformatted.
    MovedOnly,
    /// Change class could not be determined (e.g. parser disabled or parse error).
    Unknown,
    /// Symbol declaration is unchanged, but its implementation body changed.
    BodyChanged,
    /// Symbol declaration/signature changed, risking caller breakage.
    SignatureChanged,
    /// Symbol or its containing file was deleted.
    Removed,
}

impl ConflictChangeClass {
    /// Non-overlapping class band base so higher change classes always outrank lower
    /// classes regardless of hop distance (0, 1, or 2).
    pub const fn band_base(self) -> u64 {
        match self {
            Self::MovedOnly => 0,
            Self::Unknown => 2_000,
            Self::BodyChanged => 4_000,
            Self::SignatureChanged => 6_000,
            Self::Removed => 8_000,
        }
    }

    /// Bounded secondary-side tie-breaker strictly smaller than the minimum hop-decay
    /// gap (`500 - 333 = 167`), so secondary class never overrides hop distance.
    pub const fn secondary_bonus(self) -> u64 {
        match self {
            Self::MovedOnly => 0,
            Self::Unknown => 20,
            Self::BodyChanged => 50,
            Self::SignatureChanged => 80,
            Self::Removed => 100,
        }
    }
}

/// Explicit severity tier derived monotonically from the integer conflict score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictSeverityTier {
    Low,
    Medium,
    High,
    Critical,
}

impl ConflictSeverityTier {
    pub const fn from_score(score: u64) -> Self {
        if score >= TIER_THRESHOLD_CRITICAL {
            Self::Critical
        } else if score >= TIER_THRESHOLD_HIGH {
            Self::High
        } else if score >= TIER_THRESHOLD_MEDIUM {
            Self::Medium
        } else {
            Self::Low
        }
    }
}

/// Bounded traversal configuration for 2-hop CSR semantic conflict expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictTraversalBudget {
    pub per_node_fanout_cap: usize,
    pub max_edge_visits: usize,
    pub max_candidates: usize,
}

impl Default for ConflictTraversalBudget {
    fn default() -> Self {
        Self {
            per_node_fanout_cap: DEFAULT_CONFLICT_PER_NODE_FANOUT_CAP,
            max_edge_visits: DEFAULT_CONFLICT_MAX_EDGE_VISITS,
            max_candidates: DEFAULT_CONFLICT_MAX_CANDIDATES,
        }
    }
}

/// Deterministic scaled-integer severity score for a conflict pair at `distance` hops.
///
/// Uses saturating integer arithmetic (`CONFLICT_SCORE_SCALE / (1 + distance)`) so
/// rankings are identical across runs and platforms:
/// - `Removed` > `SignatureChanged` > `BodyChanged` > `Unknown` > `MovedOnly`
/// - Within the same primary change class, `distance 0` > `distance 1` > `distance 2`.
pub fn score_conflict_pair(
    class_a: ConflictChangeClass,
    class_b: ConflictChangeClass,
    distance: u8,
) -> (u64, ConflictSeverityTier) {
    let primary = class_a.max(class_b);
    let secondary = class_a.min(class_b);
    let distance_decay = CONFLICT_SCORE_SCALE / (u64::from(distance).saturating_add(1));
    let score = primary
        .band_base()
        .saturating_add(distance_decay)
        .saturating_add(secondary.secondary_bonus());
    (score, ConflictSeverityTier::from_score(score))
}

/// One ranked semantic conflict pair emitted when `DEVMAP_EXP_CONFLICT_SCORING=1`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RankedSemanticConflict {
    pub tier: ConflictSeverityTier,
    pub score: u64,
    pub distance: u8,
    pub primary_change_class: ConflictChangeClass,
    pub change_class_a: ConflictChangeClass,
    pub change_class_b: ConflictChangeClass,
    pub symbol_a: SemanticSymbolRef,
    pub symbol_b: SemanticSymbolRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_symbol: Option<SemanticSymbolRef>,
}

/// Counts of all ranked conflicts by severity tier (prior to diagnostic truncation).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictTierSummary {
    pub critical: usize,
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub total: usize,
}

impl ConflictTierSummary {
    fn record(&mut self, tier: ConflictSeverityTier) {
        match tier {
            ConflictSeverityTier::Critical => self.critical += 1,
            ConflictSeverityTier::High => self.high += 1,
            ConflictSeverityTier::Medium => self.medium += 1,
            ConflictSeverityTier::Low => self.low += 1,
        }
        self.total += 1;
    }
}

/// Symbol reference resolved from a CSR node (schema-aligned with GitPulse `SemanticSymbolRef`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemanticSymbolRef {
    pub file_path: String,
    pub qualified_name: String,
}

/// 1-hop caller/callee symbol pair linking two dirty targets (schema-aligned with GitPulse).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemanticSymbolLink {
    pub caller_file: String,
    pub caller_symbol: String,
    pub callee_file: String,
    pub callee_symbol: String,
}

/// Cross-branch / multi-worktree semantic conflict report aligned with GitPulse's
/// `SemanticLaneConflict` symbol diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SemanticConflictsReport {
    pub target_a: String,
    pub target_b: String,
    pub base_head_sha: Option<String>,
    #[serde(default)]
    pub merge_base_a: Option<String>,
    #[serde(default)]
    pub merge_base_b: Option<String>,
    /// `"clean"`, `"conflicts"`, or `"degraded"`.
    pub status: String,
    /// `true` when the CSR graph and base revision were verified without degradation.
    pub verified: bool,
    pub csr_graph_available: bool,
    pub csr_generation: Option<u64>,
    pub degraded_reason: Option<String>,
    #[serde(default)]
    pub diagnostic_note: Option<String>,
    /// `Some(true)` on conflicts, `Some(false)` when clean, `None` when degraded.
    pub has_conflicts: Option<bool>,
    /// `"same_csr_node"`, `"caller_callee_1hop"`, `"caller_callee_2hop"` (when scoring is enabled), or `None` when clean/degraded.
    pub relation: Option<String>,
    pub direct_dirty_node_overlap: usize,
    pub caller_callee_linked_nodes: usize,
    #[serde(default)]
    pub direct_symbols: Vec<SemanticSymbolRef>,
    #[serde(default)]
    pub caller_callee_links: Vec<SemanticSymbolLink>,
    #[serde(default)]
    pub diagnostics_truncated: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub scoring_enabled: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub caller_callee_2hop_linked_nodes: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranked_conflicts: Vec<RankedSemanticConflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_summary: Option<ConflictTierSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub traversal_budget_exhausted: bool,
}

impl SemanticConflictsReport {
    pub fn degraded(
        target_a: impl Into<String>,
        target_b: impl Into<String>,
        base_head_sha: Option<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            target_a: target_a.into(),
            target_b: target_b.into(),
            base_head_sha,
            merge_base_a: None,
            merge_base_b: None,
            status: "degraded".to_string(),
            verified: false,
            csr_graph_available: false,
            csr_generation: None,
            degraded_reason: Some(reason.into()),
            diagnostic_note: None,
            has_conflicts: None,
            relation: None,
            direct_dirty_node_overlap: 0,
            caller_callee_linked_nodes: 0,
            direct_symbols: Vec::new(),
            caller_callee_links: Vec::new(),
            diagnostics_truncated: false,
            truncated: false,
            scoring_enabled: false,
            caller_callee_2hop_linked_nodes: 0,
            ranked_conflicts: Vec::new(),
            tier_summary: None,
            traversal_budget_exhausted: false,
        }
    }
}

/// Newly introduced call edge extracted on-demand from a target's added or modified file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConflictDeltaCallEdge {
    pub caller_file: String,
    pub caller_symbol: String,
    pub callee_target: String,
}

/// Target-side overlay delta collected from added and modified files absent from (or
/// updated relative to) the base CSR graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetConflictDelta {
    pub added_files: BTreeSet<String>,
    pub delta_symbols: BTreeSet<SemanticSymbolRef>,
    pub delta_call_edges: Vec<ConflictDeltaCallEdge>,
}

/// Inclusive 1-based line range on the old (base) side of a `--unified=0` diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OldLineRange {
    pub start: u32,
    pub end: u32,
}

/// One hunk of a `--unified=0` diff located on the base side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldSideHunk {
    Modified(OldLineRange),
    Insertion { after: u32 },
    Unparsed,
}

/// Parse every `@@ -old_start[,old_lines] +... @@` header into one [`OldSideHunk`].
pub fn parse_old_side_ranges(diff: &str) -> Vec<OldSideHunk> {
    diff.lines()
        .filter(|line| line.starts_with("@@"))
        .map(|line| parse_hunk_header(line).unwrap_or(OldSideHunk::Unparsed))
        .collect()
}

fn parse_hunk_header(line: &str) -> Option<OldSideHunk> {
    let mut tokens = line.strip_prefix("@@ ")?.split_whitespace();
    let old = tokens.next()?.strip_prefix('-')?;
    tokens.next()?.strip_prefix('+')?;
    let (start, count) = match old.split_once(',') {
        Some((s, c)) => (s.parse::<u32>().ok()?, c.parse::<u32>().ok()?),
        None => (old.parse::<u32>().ok()?, 1),
    };
    match count {
        0 => Some(OldSideHunk::Insertion { after: start }),
        _ if start == 0 => None,
        _ => Some(OldSideHunk::Modified(OldLineRange {
            start,
            end: start.checked_add(count - 1)?,
        })),
    }
}

struct LineSpan<'a> {
    start: u32,
    end: u32,
    symbol: &'a StoredSymbol,
}

impl LineSpan<'_> {
    fn contains_lines(&self, first: u32, last: u32) -> bool {
        self.start <= first && last <= self.end
    }

    fn strictly_inside(&self, outer: &LineSpan<'_>) -> bool {
        outer.start <= self.start
            && self.end <= outer.end
            && (outer.start, outer.end) != (self.start, self.end)
    }
}

fn innermost<'a, 'b>(candidates: &[&'b LineSpan<'a>]) -> Vec<&'b LineSpan<'a>> {
    candidates
        .iter()
        .filter(|s| !candidates.iter().any(|t| t.strictly_inside(s)))
        .copied()
        .collect()
}

/// Intersects `--unified=0` diff hunks with innermost indexed symbol line spans.
/// Returns `None` when any hunk lies outside indexed symbol spans (such as top-level
/// imports or unparsed headers), signalling the caller to fall back to file-wide marking.
pub fn resolve_hunk_touched_symbols<'a>(
    base_source: &str,
    symbols: &'a [StoredSymbol],
    hunks: &[OldSideHunk],
) -> Option<Vec<&'a StoredSymbol>> {
    let spans: Vec<LineSpan<'a>> = symbols
        .iter()
        .filter(|s| !s.kind.eq_ignore_ascii_case("file"))
        .filter_map(|symbol| {
            let span = devmap_extract::model::Span {
                start_byte: symbol.span_start,
                end_byte: symbol.span_end,
            };
            let (start, end) = span.line_range(base_source);
            if start == 0 || end == 0 {
                return None;
            }
            Some(LineSpan {
                start,
                end: end.max(start),
                symbol,
            })
        })
        .collect();

    if spans.is_empty() {
        return None;
    }

    let mut bounds: Vec<u32> = spans
        .iter()
        .flat_map(|s| [s.start, s.end.saturating_add(1)])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    let segments: Vec<(u32, u32, Vec<&LineSpan<'a>>)> = bounds
        .windows(2)
        .map(|w| {
            let (first, last) = (w[0], w[1] - 1);
            let cover: Vec<&LineSpan<'a>> = spans
                .iter()
                .filter(|s| s.contains_lines(first, last))
                .collect();
            (first, last, innermost(&cover))
        })
        .collect();

    let mut touched_indices: BTreeSet<usize> = BTreeSet::new();
    let ptr_to_idx: HashMap<*const StoredSymbol, usize> = symbols
        .iter()
        .enumerate()
        .map(|(i, s)| (s as *const StoredSymbol, i))
        .collect();

    for hunk in hunks {
        match *hunk {
            OldSideHunk::Modified(range) => {
                let mut covered = 0u64;
                let mut touched = Vec::new();
                for (first, last, owners) in &segments {
                    if *last < range.start || range.end < *first || owners.is_empty() {
                        continue;
                    }
                    covered += u64::from(range.end.min(*last) - range.start.max(*first)) + 1;
                    touched.extend(owners.iter().copied());
                }
                if covered != u64::from(range.end - range.start) + 1 {
                    return None;
                }
                for s in touched {
                    if let Some(&idx) = ptr_to_idx.get(&(s.symbol as *const StoredSymbol)) {
                        touched_indices.insert(idx);
                    }
                }
            }
            OldSideHunk::Insertion { after } => {
                let candidates: Vec<&LineSpan<'a>> = spans
                    .iter()
                    .filter(|s| after >= 1 && s.contains_lines(after, after.saturating_add(1)))
                    .collect();
                let owners = innermost(&candidates);
                if owners.is_empty() {
                    return None;
                }
                for s in owners {
                    if let Some(&idx) = ptr_to_idx.get(&(s.symbol as *const StoredSymbol)) {
                        touched_indices.insert(idx);
                    }
                }
            }
            OldSideHunk::Unparsed => return None,
        }
    }

    Some(touched_indices.into_iter().map(|i| &symbols[i]).collect())
}

/// Scoped CSR digest lookup matching resolved symbols by `(file_path_hash, name_hash)`
/// (plus leaf callee nodes with `file_path_hash == 0`), reserving `by_file_hash` strictly
/// for file-wide fallback.
pub struct CsrDigestLookup {
    by_file_and_name: HashMap<(u64, u64), Vec<u32>>,
    by_name_zero_file: HashMap<u64, Vec<u32>>,
    by_file_hash: HashMap<u64, Vec<u32>>,
}

impl CsrDigestLookup {
    pub fn from_reader(reader: &CsrGraphReader) -> Self {
        let mut by_file_and_name: HashMap<(u64, u64), Vec<u32>> = HashMap::new();
        let mut by_name_zero_file: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut by_file_hash: HashMap<u64, Vec<u32>> = HashMap::new();
        for idx in 0..reader.node_count() {
            let node_id = idx as u32;
            if let Some(rec) = reader.node(node_id) {
                if rec.file_path_hash != 0 {
                    by_file_hash
                        .entry(rec.file_path_hash)
                        .or_default()
                        .push(rec.node_id);
                    if rec.name_hash != 0 {
                        by_file_and_name
                            .entry((rec.file_path_hash, rec.name_hash))
                            .or_default()
                            .push(rec.node_id);
                    }
                } else if rec.name_hash != 0 {
                    by_name_zero_file
                        .entry(rec.name_hash)
                        .or_default()
                        .push(rec.node_id);
                }
            }
        }
        Self {
            by_file_and_name,
            by_name_zero_file,
            by_file_hash,
        }
    }

    pub fn matching_nodes(&self, file_path: &str, symbol_names: &[String]) -> BTreeSet<u32> {
        let mut ids = BTreeSet::new();
        if symbol_names.is_empty() {
            return ids;
        }
        let f_hash = IncrementalDigestEngine::hash_bytes(file_path.as_bytes());
        for sym in symbol_names {
            let s_hash = IncrementalDigestEngine::hash_bytes(sym.as_bytes());
            if let Some(list) = self.by_file_and_name.get(&(f_hash, s_hash)) {
                ids.extend(list.iter().copied());
            }
            if let Some(list) = self.by_name_zero_file.get(&s_hash) {
                ids.extend(list.iter().copied());
            }
        }
        ids
    }

    pub fn matching_nodes_file_wide(
        &self,
        file_path: &str,
        symbol_names: &[String],
    ) -> BTreeSet<u32> {
        let mut ids = self.matching_nodes(file_path, symbol_names);
        let f_hash = IncrementalDigestEngine::hash_bytes(file_path.as_bytes());
        if let Some(list) = self.by_file_hash.get(&f_hash) {
            ids.extend(list.iter().copied());
        }
        ids
    }
}

fn symbol_leaf_name(name: &str) -> &str {
    name.rsplit(['.', ':']).next().unwrap_or(name)
}

fn delta_target_matches_symbol(callee_target: &str, sym: &SemanticSymbolRef) -> bool {
    if sym.qualified_name.is_empty() || sym.qualified_name == sym.file_path {
        return false;
    }
    if sym.qualified_name == callee_target {
        return true;
    }
    let target_leaf = symbol_leaf_name(callee_target);
    let sym_leaf = symbol_leaf_name(&sym.qualified_name);
    !target_leaf.is_empty() && sym_leaf == target_leaf
}

/// Compares two dirty-node bitmaps against a shared [`CsrGraphReader`] for direct
/// overlaps and 1-hop caller/callee adjacency.
#[allow(clippy::too_many_arguments)]
pub fn compare_dirty_bitmaps_with_csr(
    target_a: &str,
    target_b: &str,
    base_head_sha: Option<String>,
    bits_a: &RoaringBitmap,
    syms_a: &HashMap<u32, SemanticSymbolRef>,
    bits_b: &RoaringBitmap,
    syms_b: &HashMap<u32, SemanticSymbolRef>,
    csr: &CsrGraphReader,
    limit: usize,
    truncated: bool,
) -> SemanticConflictsReport {
    let empty_delta = TargetConflictDelta::default();
    compare_dirty_bitmaps_with_csr_and_deltas(
        target_a,
        target_b,
        base_head_sha,
        None,
        None,
        bits_a,
        syms_a,
        &empty_delta,
        bits_b,
        syms_b,
        &empty_delta,
        csr,
        limit,
        truncated,
        None,
    )
}

/// Compares two dirty-node bitmaps and overlay delta symbol/edge sets against a shared
/// [`CsrGraphReader`] for direct overlaps, path-level add/add collisions, and 1-hop
/// caller/callee adjacency (including newly added files and newly added call edges).
#[allow(clippy::too_many_arguments)]
pub fn compare_dirty_bitmaps_with_csr_and_deltas(
    target_a: &str,
    target_b: &str,
    base_head_sha: Option<String>,
    merge_base_a: Option<String>,
    merge_base_b: Option<String>,
    bits_a: &RoaringBitmap,
    syms_a: &HashMap<u32, SemanticSymbolRef>,
    delta_a: &TargetConflictDelta,
    bits_b: &RoaringBitmap,
    syms_b: &HashMap<u32, SemanticSymbolRef>,
    delta_b: &TargetConflictDelta,
    csr: &CsrGraphReader,
    limit: usize,
    truncated: bool,
    diagnostic_note: Option<String>,
) -> SemanticConflictsReport {
    let cap = limit.clamp(1, MAX_SEMANTIC_CONFLICTS_LIMIT);
    let resolve_sym = |nid: u32,
                       primary: &HashMap<u32, SemanticSymbolRef>,
                       secondary: &HashMap<u32, SemanticSymbolRef>| {
        primary
            .get(&nid)
            .or_else(|| secondary.get(&nid))
            .cloned()
            .unwrap_or_else(|| SemanticSymbolRef {
                file_path: String::new(),
                qualified_name: format!("node#{nid}"),
            })
    };

    let mut direct_overlap = 0usize;
    let mut linked_1hop = 0usize;
    let mut direct_set: BTreeSet<SemanticSymbolRef> = BTreeSet::new();
    let mut link_set: BTreeSet<SemanticSymbolLink> = BTreeSet::new();

    if !bits_a.is_empty() && !bits_b.is_empty() {
        let vec_a = bits_a.to_vec();
        let vec_b = bits_b.to_vec();

        for &u in &vec_a {
            if bits_b.contains(u) {
                direct_overlap += 1;
                direct_set.insert(resolve_sym(u, syms_a, syms_b));
            }
            for &target in csr.outgoing_edges(u) {
                if target != u && bits_b.contains(target) {
                    linked_1hop += 1;
                    let caller = resolve_sym(u, syms_a, syms_b);
                    let callee = resolve_sym(target, syms_b, syms_a);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                }
            }
        }
        for &v in &vec_b {
            for &target in csr.outgoing_edges(v) {
                if target != v && bits_a.contains(target) {
                    linked_1hop += 1;
                    let caller = resolve_sym(v, syms_b, syms_a);
                    let callee = resolve_sym(target, syms_a, syms_b);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                }
            }
        }
    }

    // Path-level add/add collisions between targets.
    for path in delta_a.added_files.intersection(&delta_b.added_files) {
        if direct_set.insert(SemanticSymbolRef {
            file_path: path.clone(),
            qualified_name: path.clone(),
        }) {
            direct_overlap += 1;
        }
    }

    // Direct overlaps on delta-extracted symbols (e.g. concurrent new definitions).
    for sym in delta_a.delta_symbols.intersection(&delta_b.delta_symbols) {
        if direct_set.insert(sym.clone()) {
            direct_overlap += 1;
        }
    }

    // Merge delta call edges against base CSR dirty symbols and delta symbols of the
    // opposite target.
    if !delta_a.delta_call_edges.is_empty() {
        let mut dirty_syms_b: Vec<&SemanticSymbolRef> = syms_b.values().collect();
        dirty_syms_b.extend(delta_b.delta_symbols.iter());
        for edge in &delta_a.delta_call_edges {
            for callee in &dirty_syms_b {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee)
                    && link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    })
                {
                    linked_1hop += 1;
                }
            }
        }
    }
    if !delta_b.delta_call_edges.is_empty() {
        let mut dirty_syms_a: Vec<&SemanticSymbolRef> = syms_a.values().collect();
        dirty_syms_a.extend(delta_a.delta_symbols.iter());
        for edge in &delta_b.delta_call_edges {
            for callee in &dirty_syms_a {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee)
                    && link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    })
                {
                    linked_1hop += 1;
                }
            }
        }
    }

    let has_conflicts = direct_overlap > 0 || linked_1hop > 0;
    let status = if has_conflicts { "conflicts" } else { "clean" };
    let relation = if direct_overlap > 0 {
        Some("same_csr_node".to_string())
    } else if linked_1hop > 0 {
        Some("caller_callee_1hop".to_string())
    } else {
        None
    };

    let direct_truncated = direct_set.len() > cap;
    let links_truncated = link_set.len() > cap;
    let direct_symbols: Vec<SemanticSymbolRef> = direct_set.into_iter().take(cap).collect();
    let caller_callee_links: Vec<SemanticSymbolLink> = link_set.into_iter().take(cap).collect();

    SemanticConflictsReport {
        target_a: target_a.to_string(),
        target_b: target_b.to_string(),
        base_head_sha,
        merge_base_a,
        merge_base_b,
        status: status.to_string(),
        verified: true,
        csr_graph_available: true,
        csr_generation: Some(csr.generation()),
        degraded_reason: None,
        diagnostic_note,
        has_conflicts: Some(has_conflicts),
        relation,
        direct_dirty_node_overlap: direct_overlap,
        caller_callee_linked_nodes: linked_1hop,
        direct_symbols,
        caller_callee_links,
        diagnostics_truncated: direct_truncated || links_truncated,
        truncated,
        scoring_enabled: false,
        caller_callee_2hop_linked_nodes: 0,
        ranked_conflicts: Vec::new(),
        tier_summary: None,
        traversal_budget_exhausted: false,
    }
}

/// Returns the sets of dirty node IDs from `bits_a` and `bits_b` that participate in
/// any direct (distance 0), 1-hop (distance 1), or budget-bounded 2-hop (distance 2)
/// CSR conflict. Callers can use this to run AST symbol classification lazily on only
/// the files that actually participate in a conflict.
pub fn collect_conflicting_node_ids(
    bits_a: &RoaringBitmap,
    bits_b: &RoaringBitmap,
    csr: &CsrGraphReader,
    budget: ConflictTraversalBudget,
) -> (HashSet<u32>, HashSet<u32>) {
    let mut nodes_a = HashSet::new();
    let mut nodes_b = HashSet::new();
    if bits_a.is_empty() || bits_b.is_empty() {
        return (nodes_a, nodes_b);
    }

    let fanout_cap = budget.per_node_fanout_cap.max(1);
    let max_edge_visits = budget.max_edge_visits;
    let max_candidates = budget.max_candidates.max(1);
    let mut pairs: HashSet<(u32, u32)> = HashSet::new();
    let mut edge_visits = 0usize;

    let vec_a = bits_a.to_vec();
    let vec_b = bits_b.to_vec();

    for &u in &vec_a {
        if bits_b.contains(u) && (pairs.len() < max_candidates || pairs.contains(&(u, u))) {
            pairs.insert((u, u));
            nodes_a.insert(u);
            nodes_b.insert(u);
        }
        for &target in csr.outgoing_edges(u) {
            if target != u
                && bits_b.contains(target)
                && (pairs.len() < max_candidates || pairs.contains(&(u, target)))
            {
                pairs.insert((u, target));
                nodes_a.insert(u);
                nodes_b.insert(target);
            }
        }
    }
    for &v in &vec_b {
        for &target in csr.outgoing_edges(v) {
            if target != v
                && bits_a.contains(target)
                && (pairs.len() < max_candidates || pairs.contains(&(target, v)))
            {
                pairs.insert((target, v));
                nodes_a.insert(target);
                nodes_b.insert(v);
            }
        }
    }

    'outer_a: for &u in &vec_a {
        let hop1_edges = csr.outgoing_edges(u);
        let hop1_slice = &hop1_edges[..hop1_edges.len().min(fanout_cap)];
        for &mid in hop1_slice {
            if edge_visits >= max_edge_visits {
                break 'outer_a;
            }
            edge_visits += 1;
            if mid == u || bits_b.contains(mid) {
                continue;
            }
            let hop2_edges = csr.outgoing_edges(mid);
            let hop2_slice = &hop2_edges[..hop2_edges.len().min(fanout_cap)];
            for &w in hop2_slice {
                if edge_visits >= max_edge_visits {
                    break 'outer_a;
                }
                edge_visits += 1;
                if w == u || w == mid || !bits_b.contains(w) {
                    continue;
                }
                if pairs.len() >= max_candidates && !pairs.contains(&(u, w)) {
                    break 'outer_a;
                }
                pairs.insert((u, w));
                nodes_a.insert(u);
                nodes_b.insert(w);
            }
        }
    }

    'outer_b: for &v in &vec_b {
        let hop1_edges = csr.outgoing_edges(v);
        let hop1_slice = &hop1_edges[..hop1_edges.len().min(fanout_cap)];
        for &mid in hop1_slice {
            if edge_visits >= max_edge_visits {
                break 'outer_b;
            }
            edge_visits += 1;
            if mid == v || bits_a.contains(mid) {
                continue;
            }
            let hop2_edges = csr.outgoing_edges(mid);
            let hop2_slice = &hop2_edges[..hop2_edges.len().min(fanout_cap)];
            for &w in hop2_slice {
                if edge_visits >= max_edge_visits {
                    break 'outer_b;
                }
                edge_visits += 1;
                if w == v || w == mid || !bits_a.contains(w) {
                    continue;
                }
                if pairs.len() >= max_candidates && !pairs.contains(&(w, v)) {
                    break 'outer_b;
                }
                pairs.insert((w, v));
                nodes_a.insert(w);
                nodes_b.insert(v);
            }
        }
    }

    (nodes_a, nodes_b)
}

/// Compares two dirty-node bitmaps against a shared [`CsrGraphReader`] with tiered
/// semantic conflict severity scoring across direct overlaps (distance 0), 1-hop
/// caller/callee links (distance 1), and fanout-capped 2-hop caller/callee links
/// (distance 2).
#[allow(clippy::too_many_arguments)]
pub fn compare_dirty_bitmaps_with_csr_scored(
    target_a: &str,
    target_b: &str,
    base_head_sha: Option<String>,
    bits_a: &RoaringBitmap,
    syms_a: &HashMap<u32, SemanticSymbolRef>,
    classes_a: &HashMap<u32, ConflictChangeClass>,
    bits_b: &RoaringBitmap,
    syms_b: &HashMap<u32, SemanticSymbolRef>,
    classes_b: &HashMap<u32, ConflictChangeClass>,
    csr: &CsrGraphReader,
    limit: usize,
    truncated: bool,
    budget: ConflictTraversalBudget,
) -> SemanticConflictsReport {
    let empty_delta = TargetConflictDelta::default();
    compare_dirty_bitmaps_with_csr_and_deltas_scored(
        target_a,
        target_b,
        base_head_sha,
        None,
        None,
        bits_a,
        syms_a,
        classes_a,
        &empty_delta,
        bits_b,
        syms_b,
        classes_b,
        &empty_delta,
        csr,
        limit,
        truncated,
        None,
        budget,
    )
}

/// Compares two dirty-node bitmaps and overlay delta symbol/edge sets against a shared
/// [`CsrGraphReader`] with tiered semantic conflict severity scoring across direct
/// overlaps (distance 0), 1-hop caller/callee links (distance 1), and fanout-capped
/// 2-hop caller/callee links (distance 2).
#[allow(clippy::too_many_arguments)]
pub fn compare_dirty_bitmaps_with_csr_and_deltas_scored(
    target_a: &str,
    target_b: &str,
    base_head_sha: Option<String>,
    merge_base_a: Option<String>,
    merge_base_b: Option<String>,
    bits_a: &RoaringBitmap,
    syms_a: &HashMap<u32, SemanticSymbolRef>,
    classes_a: &HashMap<u32, ConflictChangeClass>,
    delta_a: &TargetConflictDelta,
    bits_b: &RoaringBitmap,
    syms_b: &HashMap<u32, SemanticSymbolRef>,
    classes_b: &HashMap<u32, ConflictChangeClass>,
    delta_b: &TargetConflictDelta,
    csr: &CsrGraphReader,
    limit: usize,
    truncated: bool,
    diagnostic_note: Option<String>,
    budget: ConflictTraversalBudget,
) -> SemanticConflictsReport {
    let cap = limit.clamp(1, MAX_SEMANTIC_CONFLICTS_LIMIT);
    let fanout_cap = budget.per_node_fanout_cap.max(1);
    let max_edge_visits = budget.max_edge_visits;
    let max_candidates = budget.max_candidates.max(1);

    let resolve_sym = |nid: u32,
                       primary: &HashMap<u32, SemanticSymbolRef>,
                       secondary: &HashMap<u32, SemanticSymbolRef>| {
        primary
            .get(&nid)
            .or_else(|| secondary.get(&nid))
            .cloned()
            .unwrap_or_else(|| SemanticSymbolRef {
                file_path: String::new(),
                qualified_name: format!("node#{nid}"),
            })
    };

    let mut direct_overlap = 0usize;
    let mut linked_1hop = 0usize;
    let mut linked_2hop = 0usize;
    let mut direct_set: BTreeSet<SemanticSymbolRef> = BTreeSet::new();
    let mut link_set: BTreeSet<SemanticSymbolLink> = BTreeSet::new();
    // Canonical conflict pairs keyed by (node_a, node_b) -> (best_distance, optional via_node).
    let mut best_by_pair: BTreeMap<(u32, u32), (u8, Option<u32>)> = BTreeMap::new();
    let mut budget_exhausted = false;
    let mut edge_visits = 0usize;

    if !bits_a.is_empty() && !bits_b.is_empty() {
        let vec_a = bits_a.to_vec();
        let vec_b = bits_b.to_vec();

        // Distance 0 (direct overlap) and distance 1 (A -> B).
        for &u in &vec_a {
            if bits_b.contains(u) {
                direct_overlap += 1;
                direct_set.insert(resolve_sym(u, syms_a, syms_b));
                if best_by_pair.len() < max_candidates || best_by_pair.contains_key(&(u, u)) {
                    best_by_pair.insert((u, u), (0, None));
                } else {
                    budget_exhausted = true;
                }
            }
            for &target in csr.outgoing_edges(u) {
                if target != u && bits_b.contains(target) {
                    linked_1hop += 1;
                    let caller = resolve_sym(u, syms_a, syms_b);
                    let callee = resolve_sym(target, syms_b, syms_a);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                    if let Some(existing) = best_by_pair.get_mut(&(u, target)) {
                        if 1 < existing.0 {
                            *existing = (1, None);
                        }
                    } else if best_by_pair.len() < max_candidates {
                        best_by_pair.insert((u, target), (1, None));
                    } else {
                        budget_exhausted = true;
                    }
                }
            }
        }

        // Distance 1 (B -> A).
        for &v in &vec_b {
            for &target in csr.outgoing_edges(v) {
                if target != v && bits_a.contains(target) {
                    linked_1hop += 1;
                    let caller = resolve_sym(v, syms_b, syms_a);
                    let callee = resolve_sym(target, syms_a, syms_b);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                    if let Some(existing) = best_by_pair.get_mut(&(target, v)) {
                        if 1 < existing.0 {
                            *existing = (1, None);
                        }
                    } else if best_by_pair.len() < max_candidates {
                        best_by_pair.insert((target, v), (1, None));
                    } else {
                        budget_exhausted = true;
                    }
                }
            }
        }

        // Distance 2 (A -> mid -> B) with strict per-node fanout cap and edge/candidate budgets.
        'outer_a: for &u in &vec_a {
            let hop1_edges = csr.outgoing_edges(u);
            let hop1_slice = if hop1_edges.len() > fanout_cap {
                budget_exhausted = true;
                &hop1_edges[..fanout_cap]
            } else {
                hop1_edges
            };
            for &mid in hop1_slice {
                if edge_visits >= max_edge_visits {
                    budget_exhausted = true;
                    break 'outer_a;
                }
                edge_visits += 1;
                if mid == u || bits_b.contains(mid) {
                    continue;
                }
                let hop2_edges = csr.outgoing_edges(mid);
                let hop2_slice = if hop2_edges.len() > fanout_cap {
                    budget_exhausted = true;
                    &hop2_edges[..fanout_cap]
                } else {
                    hop2_edges
                };
                for &w in hop2_slice {
                    if edge_visits >= max_edge_visits {
                        budget_exhausted = true;
                        break 'outer_a;
                    }
                    edge_visits += 1;
                    if w == u || w == mid || !bits_b.contains(w) {
                        continue;
                    }
                    if let Some(existing) = best_by_pair.get_mut(&(u, w)) {
                        if existing.0 == 2 && existing.1.is_none_or(|prev| mid < prev) {
                            existing.1 = Some(mid);
                        }
                    } else if best_by_pair.len() < max_candidates {
                        best_by_pair.insert((u, w), (2, Some(mid)));
                    } else {
                        budget_exhausted = true;
                        break 'outer_a;
                    }
                }
            }
        }

        // Distance 2 (B -> mid -> A) with strict per-node fanout cap and edge/candidate budgets.
        'outer_b: for &v in &vec_b {
            let hop1_edges = csr.outgoing_edges(v);
            let hop1_slice = if hop1_edges.len() > fanout_cap {
                budget_exhausted = true;
                &hop1_edges[..fanout_cap]
            } else {
                hop1_edges
            };
            for &mid in hop1_slice {
                if edge_visits >= max_edge_visits {
                    budget_exhausted = true;
                    break 'outer_b;
                }
                edge_visits += 1;
                if mid == v || bits_a.contains(mid) {
                    continue;
                }
                let hop2_edges = csr.outgoing_edges(mid);
                let hop2_slice = if hop2_edges.len() > fanout_cap {
                    budget_exhausted = true;
                    &hop2_edges[..fanout_cap]
                } else {
                    hop2_edges
                };
                for &w in hop2_slice {
                    if edge_visits >= max_edge_visits {
                        budget_exhausted = true;
                        break 'outer_b;
                    }
                    edge_visits += 1;
                    if w == v || w == mid || !bits_a.contains(w) {
                        continue;
                    }
                    if let Some(existing) = best_by_pair.get_mut(&(w, v)) {
                        if existing.0 == 2 && existing.1.is_none_or(|prev| mid < prev) {
                            existing.1 = Some(mid);
                        }
                    } else if best_by_pair.len() < max_candidates {
                        best_by_pair.insert((w, v), (2, Some(mid)));
                    } else {
                        budget_exhausted = true;
                        break 'outer_b;
                    }
                }
            }
        }
    }

    let mut summary = ConflictTierSummary::default();
    let mut ranked_all: Vec<RankedSemanticConflict> = Vec::with_capacity(best_by_pair.len());
    for ((node_a, node_b), (distance, via_node)) in best_by_pair {
        if distance == 2 {
            linked_2hop += 1;
        }
        let class_a = classes_a
            .get(&node_a)
            .copied()
            .unwrap_or(ConflictChangeClass::Unknown);
        let class_b = classes_b
            .get(&node_b)
            .copied()
            .unwrap_or(ConflictChangeClass::Unknown);
        let primary_change_class = class_a.max(class_b);
        let (score, tier) = score_conflict_pair(class_a, class_b, distance);
        summary.record(tier);
        let symbol_a = resolve_sym(node_a, syms_a, syms_b);
        let symbol_b = resolve_sym(node_b, syms_b, syms_a);
        let via_symbol = via_node.map(|mid| resolve_sym(mid, syms_a, syms_b));
        ranked_all.push(RankedSemanticConflict {
            tier,
            score,
            distance,
            primary_change_class,
            change_class_a: class_a,
            change_class_b: class_b,
            symbol_a,
            symbol_b,
            via_symbol,
        });
    }

    // Total deterministic ordering: score DESC, primary class DESC, distance ASC,
    // symbol_a ASC, symbol_b ASC, via_symbol ASC.
    ranked_all.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.primary_change_class.cmp(&a.primary_change_class))
            .then_with(|| a.distance.cmp(&b.distance))
            .then_with(|| a.symbol_a.cmp(&b.symbol_a))
            .then_with(|| a.symbol_b.cmp(&b.symbol_b))
            .then_with(|| a.via_symbol.cmp(&b.via_symbol))
    });

    // Path-level add/add collisions between targets.
    for path in delta_a.added_files.intersection(&delta_b.added_files) {
        if direct_set.insert(SemanticSymbolRef {
            file_path: path.clone(),
            qualified_name: path.clone(),
        }) {
            direct_overlap += 1;
        }
    }

    // Direct overlaps on delta-extracted symbols (e.g. concurrent new definitions).
    for sym in delta_a.delta_symbols.intersection(&delta_b.delta_symbols) {
        if direct_set.insert(sym.clone()) {
            direct_overlap += 1;
        }
    }

    // Merge delta call edges against base CSR dirty symbols and delta symbols of the
    // opposite target.
    if !delta_a.delta_call_edges.is_empty() {
        let mut dirty_syms_b: Vec<&SemanticSymbolRef> = syms_b.values().collect();
        dirty_syms_b.extend(delta_b.delta_symbols.iter());
        for edge in &delta_a.delta_call_edges {
            for callee in &dirty_syms_b {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee)
                    && link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    })
                {
                    linked_1hop += 1;
                }
            }
        }
    }
    if !delta_b.delta_call_edges.is_empty() {
        let mut dirty_syms_a: Vec<&SemanticSymbolRef> = syms_a.values().collect();
        dirty_syms_a.extend(delta_a.delta_symbols.iter());
        for edge in &delta_b.delta_call_edges {
            for callee in &dirty_syms_a {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee)
                    && link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    })
                {
                    linked_1hop += 1;
                }
            }
        }
    }

    let has_conflicts = direct_overlap > 0 || linked_1hop > 0 || linked_2hop > 0;
    let status = if has_conflicts { "conflicts" } else { "clean" };
    let relation = if direct_overlap > 0 {
        Some("same_csr_node".to_string())
    } else if linked_1hop > 0 {
        Some("caller_callee_1hop".to_string())
    } else if linked_2hop > 0 {
        Some("caller_callee_2hop".to_string())
    } else {
        None
    };

    let direct_truncated = direct_set.len() > cap;
    let links_truncated = link_set.len() > cap;
    let ranked_truncated = ranked_all.len() > cap;
    let direct_symbols: Vec<SemanticSymbolRef> = direct_set.into_iter().take(cap).collect();
    let caller_callee_links: Vec<SemanticSymbolLink> = link_set.into_iter().take(cap).collect();
    ranked_all.truncate(cap);

    SemanticConflictsReport {
        target_a: target_a.to_string(),
        target_b: target_b.to_string(),
        base_head_sha,
        merge_base_a,
        merge_base_b,
        status: status.to_string(),
        verified: true,
        csr_graph_available: true,
        csr_generation: Some(csr.generation()),
        degraded_reason: None,
        diagnostic_note,
        has_conflicts: Some(has_conflicts),
        relation,
        direct_dirty_node_overlap: direct_overlap,
        caller_callee_linked_nodes: linked_1hop,
        direct_symbols,
        caller_callee_links,
        diagnostics_truncated: direct_truncated || links_truncated || ranked_truncated,
        truncated,
        scoring_enabled: true,
        caller_callee_2hop_linked_nodes: linked_2hop,
        ranked_conflicts: ranked_all,
        tier_summary: Some(summary),
        traversal_budget_exhausted: budget_exhausted,
    }
}

// ---------------------------------------------------------------------------
// Roaring Bitmap Implementation (No external dependency)
// ---------------------------------------------------------------------------

const ARRAY_LIMIT: usize = 4096;
const BITSET_WORDS: usize = 1024; // 1024 * 64 = 65536 bits

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Container {
    Array(Vec<u16>),
    Bitset(Vec<u64>),
}

impl Container {
    fn new_array() -> Self {
        Container::Array(Vec::new())
    }

    fn insert(&mut self, val: u16) -> bool {
        match self {
            Container::Array(arr) => match arr.binary_search(&val) {
                Ok(_) => false,
                Err(idx) => {
                    arr.insert(idx, val);
                    if arr.len() > ARRAY_LIMIT {
                        let mut words = vec![0u64; BITSET_WORDS];
                        for &v in arr.iter() {
                            let w = (v as usize) / 64;
                            let b = (v as usize) % 64;
                            words[w] |= 1u64 << b;
                        }
                        *self = Container::Bitset(words);
                    }
                    true
                }
            },
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                let mask = 1u64 << b;
                if words[w] & mask == 0 {
                    words[w] |= mask;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn remove(&mut self, val: u16) -> bool {
        match self {
            Container::Array(arr) => {
                if let Ok(idx) = arr.binary_search(&val) {
                    arr.remove(idx);
                    true
                } else {
                    false
                }
            }
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                let mask = 1u64 << b;
                if words[w] & mask != 0 {
                    words[w] &= !mask;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn contains(&self, val: u16) -> bool {
        match self {
            Container::Array(arr) => arr.binary_search(&val).is_ok(),
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                (words[w] & (1u64 << b)) != 0
            }
        }
    }

    fn cardinality(&self) -> usize {
        match self {
            Container::Array(arr) => arr.len(),
            Container::Bitset(words) => words.iter().map(|w| w.count_ones() as usize).sum(),
        }
    }

    fn for_each<F>(&self, high: u16, f: &mut F)
    where
        F: FnMut(u32),
    {
        let prefix = (high as u32) << 16;
        match self {
            Container::Array(arr) => {
                for &low in arr {
                    f(prefix | (low as u32));
                }
            }
            Container::Bitset(words) => {
                for (w_idx, &word) in words.iter().enumerate() {
                    if word != 0 {
                        let mut temp = word;
                        let base_low = (w_idx as u32) * 64;
                        while temp != 0 {
                            let tz = temp.trailing_zeros();
                            f(prefix | (base_low + tz));
                            temp &= temp - 1;
                        }
                    }
                }
            }
        }
    }
}

/// Roaring Bitmap for efficient integer set tracking across sparse and dense ID ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoaringBitmap {
    chunks: Vec<(u16, Container)>,
}

impl RoaringBitmap {
    pub fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    pub fn insert(&mut self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        match self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            Ok(idx) => self.chunks[idx].1.insert(low),
            Err(idx) => {
                let mut container = Container::new_array();
                container.insert(low);
                self.chunks.insert(idx, (high, container));
                true
            }
        }
    }

    pub fn remove(&mut self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        if let Ok(idx) = self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            let removed = self.chunks[idx].1.remove(low);
            if self.chunks[idx].1.cardinality() == 0 {
                self.chunks.remove(idx);
            }
            removed
        } else {
            false
        }
    }

    pub fn contains(&self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        if let Ok(idx) = self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            self.chunks[idx].1.contains(low)
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.chunks.iter().map(|(_, c)| c.cardinality()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn to_vec(&self) -> Vec<u32> {
        let mut result = Vec::with_capacity(self.len());
        for (high, container) in &self.chunks {
            container.for_each(*high, &mut |val| result.push(val));
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Worktree Delta Overlay Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayEdge {
    pub source: String,
    pub target: String,
    pub kind: String,
    pub confidence: u8,
}

/// Ephemeral overlay containing uncommitted worktree changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeOverlay {
    pub worktree_id: String,
    pub generation: u64,
    /// Explicitly deleted files.
    pub tombstoned_files: HashSet<PathBuf>,
    /// Explicitly deleted symbols.
    pub tombstoned_symbols: HashSet<String>,
    /// Roaring bitmap of dirty node IDs needing re-indexing/invalidation.
    pub dirty_nodes: RoaringBitmap,
    /// Map of file path to Blake3 CAS hash or CAS_TOMBSTONE.
    pub modified_files: HashMap<PathBuf, String>,
    /// Modified or newly added AST extractions in the worktree.
    pub added_extractions: HashMap<String, Extraction>,
    /// Added or modified dependency edges in the worktree.
    pub delta_edges: Vec<OverlayEdge>,
    /// Per-path tombstoned symbol qualified names so individual paths can be
    /// re-patched or cleared without a full overlay rebuild.
    #[serde(default)]
    tombstoned_symbols_by_path: HashMap<String, Vec<String>>,
    /// Reference counts for path-owned symbol tombstones (handles the edge case
    /// where two paths ever tombstone the same qualified name).
    #[serde(default)]
    tombstoned_symbol_counts: HashMap<String, usize>,
    /// Per-path delta edges tagged with an insertion sequence number matching
    /// SQLite's `delta_edges ORDER BY id` order.
    #[serde(default)]
    delta_edges_by_path: HashMap<String, (u64, Vec<OverlayEdge>)>,
    /// Monotonic sequence counter for `delta_edges_by_path`.
    #[serde(default)]
    delta_edges_seq: u64,
}

impl WorktreeOverlay {
    pub fn new(worktree_id: impl Into<String>, generation: u64) -> Self {
        Self {
            worktree_id: worktree_id.into(),
            generation,
            tombstoned_files: HashSet::new(),
            tombstoned_symbols: HashSet::new(),
            dirty_nodes: RoaringBitmap::new(),
            modified_files: HashMap::new(),
            added_extractions: HashMap::new(),
            delta_edges: Vec::new(),
            tombstoned_symbols_by_path: HashMap::new(),
            tombstoned_symbol_counts: HashMap::new(),
            delta_edges_by_path: HashMap::new(),
            delta_edges_seq: 0,
        }
    }

    /// Mark a file as deleted in the ephemeral worktree.
    pub fn mark_file_tombstone(&mut self, path: impl Into<PathBuf>, dirty_node_id: Option<u32>) {
        let pb = path.into();
        self.tombstoned_files.insert(pb.clone());
        self.modified_files.insert(pb, CAS_TOMBSTONE.to_string());
        if let Some(id) = dirty_node_id {
            self.dirty_nodes.insert(id);
        }
    }

    /// Mark a symbol as deleted in the ephemeral worktree.
    pub fn mark_symbol_tombstone(
        &mut self,
        symbol_id: impl Into<String>,
        dirty_node_id: Option<u32>,
    ) {
        let sym = symbol_id.into();
        self.tombstoned_symbols.insert(sym);
        if let Some(id) = dirty_node_id {
            self.dirty_nodes.insert(id);
        }
    }

    /// Record a modified file with its new Blake3 CAS hash.
    pub fn record_modified_file(
        &mut self,
        path: impl Into<PathBuf>,
        cas_hash: impl Into<String>,
        dirty_node_id: Option<u32>,
    ) {
        let pb = path.into();
        let hash = cas_hash.into();
        self.tombstoned_files.remove(&pb);
        self.modified_files.insert(pb, hash);
        if let Some(id) = dirty_node_id {
            self.dirty_nodes.insert(id);
        }
    }

    /// Add an extracted AST for a new or modified symbol.
    pub fn record_extraction(
        &mut self,
        symbol_id: impl Into<String>,
        extraction: Extraction,
        node_id: u32,
    ) {
        let sym = symbol_id.into();
        self.tombstoned_symbols.remove(&sym);
        self.added_extractions.insert(sym, extraction);
        self.dirty_nodes.insert(node_id);
    }

    /// Add an edge into the delta overlay.
    pub fn add_edge(&mut self, edge: OverlayEdge) {
        self.delta_edges.push(edge);
    }

    fn clear_path_tombstoned_symbols(&mut self, path: &str) {
        let Some(old_syms) = self.tombstoned_symbols_by_path.remove(path) else {
            return;
        };
        for sym in old_syms {
            if let Some(count) = self.tombstoned_symbol_counts.get_mut(&sym) {
                if *count <= 1 {
                    self.tombstoned_symbol_counts.remove(&sym);
                    self.tombstoned_symbols.remove(&sym);
                } else {
                    *count -= 1;
                }
            } else {
                self.tombstoned_symbols.remove(&sym);
            }
        }
    }

    fn set_path_tombstoned_symbols(&mut self, path: &str, symbols: Vec<String>) {
        self.clear_path_tombstoned_symbols(path);
        if symbols.is_empty() {
            return;
        }
        for sym in &symbols {
            *self
                .tombstoned_symbol_counts
                .entry(sym.clone())
                .or_insert(0) += 1;
            self.tombstoned_symbols.insert(sym.clone());
        }
        self.tombstoned_symbols_by_path
            .insert(path.to_string(), symbols);
    }

    /// Replace the tracked delta edges for `path` with `edges`, assigning the
    /// next insertion sequence number so [`Self::rebuild_delta_edges`] matches
    /// SQLite's `delta_edges ORDER BY id` order.
    pub fn set_path_edges(&mut self, path: &str, edges: Vec<OverlayEdge>) {
        if edges.is_empty() {
            self.delta_edges_by_path.remove(path);
        } else {
            self.delta_edges_seq += 1;
            let seq = self.delta_edges_seq;
            self.delta_edges_by_path
                .insert(path.to_string(), (seq, edges));
        }
    }

    /// Append one edge belonging to `path` during initial snapshot loading
    /// (where edges already arrive in `ORDER BY id` order).
    pub fn append_snapshot_edge(&mut self, path: &str, edge: OverlayEdge) {
        if let Some((_, list)) = self.delta_edges_by_path.get_mut(path) {
            list.push(edge.clone());
        } else {
            self.delta_edges_seq += 1;
            let seq = self.delta_edges_seq;
            self.delta_edges_by_path
                .insert(path.to_string(), (seq, vec![edge.clone()]));
        }
        self.delta_edges.push(edge);
    }

    /// Rebuild the flat `delta_edges` vector from per-path edges in sequence
    /// order. Call once after a single-file or batch patch.
    pub fn rebuild_delta_edges(&mut self) {
        let mut entries: Vec<(u64, &Vec<OverlayEdge>)> = self
            .delta_edges_by_path
            .values()
            .map(|(seq, edges)| (*seq, edges))
            .collect();
        entries.sort_unstable_by_key(|(seq, _)| *seq);
        let total: usize = entries.iter().map(|(_, edges)| edges.len()).sum();
        let mut flat = Vec::with_capacity(total);
        for (_, edges) in entries {
            flat.extend(edges.iter().cloned());
        }
        self.delta_edges = flat;
    }

    /// Incrementally patch `path` as an upserted (modified or added) file.
    ///
    /// Call [`Self::rebuild_delta_edges`] after finishing a single-file or
    /// batch update so `self.delta_edges` reflects the updated per-path edges.
    pub fn patch_upserted_file(
        &mut self,
        path: &str,
        cas_hash: String,
        extraction: Extraction,
        base_symbols: Option<&BTreeSet<String>>,
        edges: Vec<OverlayEdge>,
    ) {
        let pb = PathBuf::from(path);
        self.tombstoned_files.remove(&pb);
        self.modified_files.insert(pb, cas_hash);
        let removed_syms: Vec<String> = match base_symbols {
            Some(base_syms) if !base_syms.is_empty() => {
                let current_symbols: HashSet<&str> = extraction
                    .symbols
                    .iter()
                    .map(|s| s.qualified_name.as_str())
                    .collect();
                base_syms
                    .iter()
                    .filter(|sym| !current_symbols.contains(sym.as_str()))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        };
        self.set_path_tombstoned_symbols(path, removed_syms);
        self.added_extractions.insert(path.to_string(), extraction);
        self.set_path_edges(path, edges);
    }

    /// Incrementally patch `path` as a tombstoned (deleted) file.
    ///
    /// Call [`Self::rebuild_delta_edges`] after finishing a single-file or
    /// batch update.
    pub fn patch_tombstoned_file(
        &mut self,
        path: &str,
        tombstone_marker: String,
        base_symbols: Option<&BTreeSet<String>>,
    ) {
        let pb = PathBuf::from(path);
        self.tombstoned_files.insert(pb.clone());
        self.modified_files.insert(pb, tombstone_marker);
        self.added_extractions.remove(path);
        let removed_syms: Vec<String> = base_symbols
            .map(|syms| syms.iter().cloned().collect())
            .unwrap_or_default();
        self.set_path_tombstoned_symbols(path, removed_syms);
        self.delta_edges_by_path.remove(path);
    }

    /// Incrementally remove `path` from the overlay when it has been reverted
    /// to match the base snapshot.
    ///
    /// Call [`Self::rebuild_delta_edges`] after finishing a single-file or
    /// batch update.
    pub fn clear_path(&mut self, path: &str) {
        let pb = PathBuf::from(path);
        self.tombstoned_files.remove(&pb);
        self.modified_files.remove(&pb);
        self.added_extractions.remove(path);
        self.clear_path_tombstoned_symbols(path);
        self.delta_edges_by_path.remove(path);
    }

    /// Query whether a file is deleted in this worktree overlay.
    pub fn is_file_tombstoned(&self, path: &Path) -> bool {
        self.tombstoned_files.contains(path)
            || self
                .modified_files
                .get(path)
                .map(|h| h == CAS_TOMBSTONE)
                .unwrap_or(false)
    }

    /// Query whether a symbol is deleted in this worktree overlay.
    pub fn is_symbol_tombstoned(&self, symbol_id: &str) -> bool {
        self.tombstoned_symbols.contains(symbol_id)
    }

    /// Query whether a node ID is flagged dirty in the Roaring Bitmap.
    pub fn is_node_dirty(&self, node_id: u32) -> bool {
        self.dirty_nodes.contains(node_id)
    }

    /// Resolve a file's effective CAS hash, overlaying worktree changes over base storage.
    pub fn resolve_file<'a>(&'a self, path: &Path, base_hash: Option<&'a str>) -> Option<&'a str> {
        if let Some(overlay_hash) = self.modified_files.get(path) {
            if overlay_hash == CAS_TOMBSTONE {
                None
            } else {
                Some(overlay_hash.as_str())
            }
        } else if self.tombstoned_files.contains(path) {
            None
        } else {
            base_hash
        }
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_roaring_bitmap_sparse_and_dense() {
        let mut bitmap = RoaringBitmap::new();
        assert!(bitmap.is_empty());

        // Insert sparse elements
        assert!(bitmap.insert(10));
        assert!(bitmap.insert(42));
        assert!(bitmap.insert(70_000)); // Second chunk (high=1)
        assert!(!bitmap.insert(10)); // Duplicate

        assert_eq!(bitmap.len(), 3);
        assert!(bitmap.contains(10));
        assert!(bitmap.contains(42));
        assert!(bitmap.contains(70_000));
        assert!(!bitmap.contains(100));

        // Density threshold transition (> 4096 entries in a chunk)
        for i in 1000..6000 {
            bitmap.insert(i);
        }
        assert!(bitmap.len() >= 5000);
        assert!(bitmap.contains(1500));
        assert!(bitmap.contains(5999));
        assert!(!bitmap.contains(6001));

        // Removal
        assert!(bitmap.remove(1500));
        assert!(!bitmap.contains(1500));
        assert!(!bitmap.remove(1500));

        let vec = bitmap.to_vec();
        assert!(vec.contains(&10));
        assert!(vec.contains(&70_000));
        assert!(!vec.contains(&1500));
    }

    #[test]
    fn test_worktree_overlay_tombstone_precedence() {
        let mut overlay = WorktreeOverlay::new("wt-test-1", 1);
        let path = PathBuf::from("src/foo.rs");
        let base_hash = "b3_0123456789abcdef";

        // Baseline: file not in overlay, resolves to base hash
        assert_eq!(
            overlay.resolve_file(&path, Some(base_hash)),
            Some(base_hash)
        );

        // Mark file with tombstone
        overlay.mark_file_tombstone(&path, Some(101));
        assert!(overlay.is_file_tombstoned(&path));
        assert!(overlay.is_node_dirty(101));
        assert_eq!(overlay.resolve_file(&path, Some(base_hash)), None);

        // Modify file with new hash
        let new_hash = "b3_fedcba9876543210";
        overlay.record_modified_file(&path, new_hash, Some(101));
        assert!(!overlay.is_file_tombstoned(&path));
        assert_eq!(overlay.resolve_file(&path, Some(base_hash)), Some(new_hash));
    }

    #[test]
    fn test_worktree_overlay_symbols_and_edges() {
        let mut overlay = WorktreeOverlay::new("wt-test-2", 2);
        overlay.mark_symbol_tombstone("sym_deleted", Some(202));
        assert!(overlay.is_symbol_tombstoned("sym_deleted"));
        assert!(overlay.is_node_dirty(202));

        overlay.add_edge(OverlayEdge {
            source: "sym_a".to_string(),
            target: "sym_b".to_string(),
            kind: "calls".to_string(),
            confidence: 95,
        });
        assert_eq!(overlay.delta_edges.len(), 1);
        assert_eq!(overlay.delta_edges[0].kind, "calls");
    }

    fn build_test_csr(node_count: u32, edges: &[(u32, u32)]) -> CsrGraphReader {
        let mut writer = devmap_store::CsrGraphWriter::new(1);
        for _ in 0..node_count {
            writer.add_node(devmap_store::CsrNodeRecord::default());
        }
        for &(src, dst) in edges {
            writer.add_edge(src, dst, 0);
        }
        let bytes = writer.build();
        CsrGraphReader::from_bytes(bytes).expect("CSR buffer should decode")
    }

    #[test]
    fn test_score_conflict_pair_class_and_hop_ordering() {
        let classes = [
            ConflictChangeClass::MovedOnly,
            ConflictChangeClass::Unknown,
            ConflictChangeClass::BodyChanged,
            ConflictChangeClass::SignatureChanged,
            ConflictChangeClass::Removed,
        ];
        // Stronger change class ALWAYS outranks weaker change class across all hops 0..=2.
        for window in classes.windows(2) {
            let weaker = window[0];
            let stronger = window[1];
            let (stronger_far, _) =
                score_conflict_pair(stronger, ConflictChangeClass::MovedOnly, 2);
            let (weaker_near, _) = score_conflict_pair(weaker, weaker, 0);
            assert!(
                stronger_far > weaker_near,
                "{stronger:?}@d2 ({stronger_far}) must outrank {weaker:?}@d0 ({weaker_near})"
            );
        }

        // Closer hops ALWAYS outrank farther hops within the same primary class.
        for &primary in &classes {
            for &sec_far in &classes {
                if sec_far > primary {
                    continue;
                }
                let (d0, _) = score_conflict_pair(primary, ConflictChangeClass::MovedOnly, 0);
                let (d1_max, _) = score_conflict_pair(primary, sec_far, 1);
                let (d1_min, _) = score_conflict_pair(primary, ConflictChangeClass::MovedOnly, 1);
                let (d2_max, _) = score_conflict_pair(primary, sec_far, 2);
                assert!(
                    d0 > d1_max,
                    "{primary:?}@d0 ({d0}) must outrank {primary:?}+{sec_far:?}@d1 ({d1_max})"
                );
                assert!(
                    d1_min > d2_max,
                    "{primary:?}@d1 ({d1_min}) must outrank {primary:?}+{sec_far:?}@d2 ({d2_max})"
                );
            }
        }

        // Verify expected tier mapping for key scenarios.
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::Removed,
                ConflictChangeClass::MovedOnly,
                2
            )
            .1,
            ConflictSeverityTier::Critical
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::SignatureChanged,
                ConflictChangeClass::BodyChanged,
                0
            )
            .1,
            ConflictSeverityTier::Critical
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::SignatureChanged,
                ConflictChangeClass::BodyChanged,
                1
            )
            .1,
            ConflictSeverityTier::Critical
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::SignatureChanged,
                ConflictChangeClass::BodyChanged,
                2
            )
            .1,
            ConflictSeverityTier::High
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::BodyChanged,
                ConflictChangeClass::BodyChanged,
                0
            )
            .1,
            ConflictSeverityTier::High
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::BodyChanged,
                ConflictChangeClass::BodyChanged,
                1
            )
            .1,
            ConflictSeverityTier::Medium
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::BodyChanged,
                ConflictChangeClass::BodyChanged,
                2
            )
            .1,
            ConflictSeverityTier::Low
        );
        assert_eq!(
            score_conflict_pair(
                ConflictChangeClass::MovedOnly,
                ConflictChangeClass::MovedOnly,
                0
            )
            .1,
            ConflictSeverityTier::Low
        );
    }

    #[test]
    fn test_compare_scored_2hop_and_deterministic_ranking() {
        // Graph:
        //   0 (direct overlap, MovedOnly)
        //   1 -> 2 (1-hop, SignatureChanged vs BodyChanged)
        //   3 -> 4 -> 5 (2-hop, BodyChanged vs BodyChanged)
        //   6 (direct overlap, Removed vs BodyChanged)
        let csr = build_test_csr(7, &[(1, 2), (3, 4), (4, 5)]);
        let mut bits_a = RoaringBitmap::new();
        let mut bits_b = RoaringBitmap::new();
        for n in [0, 1, 3, 6] {
            bits_a.insert(n);
        }
        for n in [0, 2, 5, 6] {
            bits_b.insert(n);
        }

        let sym = |name: &str| SemanticSymbolRef {
            file_path: "src/lib.rs".to_string(),
            qualified_name: name.to_string(),
        };
        let mut syms_a = HashMap::new();
        syms_a.insert(0, sym("moved_fn"));
        syms_a.insert(1, sym("sig_caller"));
        syms_a.insert(3, sym("hop2_caller"));
        syms_a.insert(6, sym("removed_fn"));
        let mut syms_b = HashMap::new();
        syms_b.insert(0, sym("moved_fn"));
        syms_b.insert(2, sym("sig_callee"));
        syms_b.insert(5, sym("hop2_callee"));
        syms_b.insert(6, sym("removed_fn"));

        let mut classes_a = HashMap::new();
        classes_a.insert(0, ConflictChangeClass::MovedOnly);
        classes_a.insert(1, ConflictChangeClass::SignatureChanged);
        classes_a.insert(3, ConflictChangeClass::BodyChanged);
        classes_a.insert(6, ConflictChangeClass::Removed);

        let mut classes_b = HashMap::new();
        classes_b.insert(0, ConflictChangeClass::MovedOnly);
        classes_b.insert(2, ConflictChangeClass::BodyChanged);
        classes_b.insert(5, ConflictChangeClass::BodyChanged);
        classes_b.insert(6, ConflictChangeClass::BodyChanged);

        let r1 = compare_dirty_bitmaps_with_csr_scored(
            "a",
            "b",
            Some("base".to_string()),
            &bits_a,
            &syms_a,
            &classes_a,
            &bits_b,
            &syms_b,
            &classes_b,
            &csr,
            16,
            false,
            ConflictTraversalBudget::default(),
        );
        let r2 = compare_dirty_bitmaps_with_csr_scored(
            "a",
            "b",
            Some("base".to_string()),
            &bits_a,
            &syms_a,
            &classes_a,
            &bits_b,
            &syms_b,
            &classes_b,
            &csr,
            16,
            false,
            ConflictTraversalBudget::default(),
        );
        assert_eq!(r1, r2, "scored conflict reports must be deterministic");
        assert!(r1.scoring_enabled);
        assert_eq!(r1.caller_callee_2hop_linked_nodes, 1);
        assert!(!r1.traversal_budget_exhausted);
        assert_eq!(r1.ranked_conflicts.len(), 4);

        // Expected strict order:
        // 1. removed_fn (Removed @ d=0, Critical)
        // 2. sig_caller -> sig_callee (SignatureChanged @ d=1, Critical)
        // 3. hop2_caller -> hop2_callee (BodyChanged @ d=2, Low)
        // 4. moved_fn (MovedOnly @ d=0, Low)
        assert_eq!(r1.ranked_conflicts[0].symbol_a.qualified_name, "removed_fn");
        assert_eq!(r1.ranked_conflicts[0].tier, ConflictSeverityTier::Critical);
        assert_eq!(r1.ranked_conflicts[1].symbol_a.qualified_name, "sig_caller");
        assert_eq!(r1.ranked_conflicts[1].tier, ConflictSeverityTier::Critical);
        assert_eq!(
            r1.ranked_conflicts[2].symbol_a.qualified_name,
            "hop2_caller"
        );
        assert_eq!(r1.ranked_conflicts[2].distance, 2);
        assert_eq!(r1.ranked_conflicts[2].tier, ConflictSeverityTier::Low);
        assert!(r1.ranked_conflicts[2].via_symbol.is_some());
        assert_eq!(r1.ranked_conflicts[3].symbol_a.qualified_name, "moved_fn");
        assert_eq!(r1.ranked_conflicts[3].tier, ConflictSeverityTier::Low);
        assert!(r1.ranked_conflicts[0].score > r1.ranked_conflicts[1].score);
        assert!(r1.ranked_conflicts[1].score > r1.ranked_conflicts[2].score);
        assert!(r1.ranked_conflicts[2].score > r1.ranked_conflicts[3].score);

        let summary = r1.tier_summary.as_ref().expect("tier_summary present");
        assert_eq!(summary.critical, 2);
        assert_eq!(summary.high, 0);
        assert_eq!(summary.medium, 0);
        assert_eq!(summary.low, 2);
        assert_eq!(summary.total, 4);
    }

    #[test]
    fn test_high_fanout_hub_respects_budget_and_bounded_latency() {
        // Construct a pathological high-fanout hub graph:
        //   node 0 (dirty in A) -> 500 intermediate hub nodes (1..=500)
        //   each hub node -> 20 leaf nodes (501..=520, all dirty in B)
        // Uncapped 2-hop would inspect 500 * 20 = 10,000 second-hop edges;
        // with per_node_fanout_cap=16 and max_edge_visits=256, it must cap cleanly
        // and finish well within a tiny wall-clock bound.
        let mut edges = Vec::with_capacity(500 + 500 * 20);
        for hub in 1..=500u32 {
            edges.push((0, hub));
            for leaf in 501..=520u32 {
                edges.push((hub, leaf));
            }
        }
        let csr = build_test_csr(521, &edges);

        let mut bits_a = RoaringBitmap::new();
        bits_a.insert(0);
        let mut bits_b = RoaringBitmap::new();
        for leaf in 501..=520u32 {
            bits_b.insert(leaf);
        }

        let syms_a = HashMap::new();
        let syms_b = HashMap::new();
        let classes_a = HashMap::new();
        let classes_b = HashMap::new();

        let budget = ConflictTraversalBudget {
            per_node_fanout_cap: 16,
            max_edge_visits: 256,
            max_candidates: 64,
        };
        let started = std::time::Instant::now();
        let report = compare_dirty_bitmaps_with_csr_scored(
            "a",
            "b",
            Some("base".to_string()),
            &bits_a,
            &syms_a,
            &classes_a,
            &bits_b,
            &syms_b,
            &classes_b,
            &csr,
            16,
            false,
            budget,
        );
        let elapsed = started.elapsed();

        assert!(
            report.traversal_budget_exhausted,
            "high-fanout hub must trip traversal_budget_exhausted"
        );
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.relation.as_deref(), Some("caller_callee_2hop"));
        assert!(
            report.caller_callee_2hop_linked_nodes <= budget.max_candidates,
            "2-hop candidates must respect max_candidates"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "bounded 2-hop traversal took unexpectedly long: {elapsed:?}"
        );
    }

    #[test]
    fn test_baseline_report_omits_scoring_fields_in_json() {
        let csr = build_test_csr(2, &[(0, 1)]);
        let mut bits_a = RoaringBitmap::new();
        bits_a.insert(0);
        let mut bits_b = RoaringBitmap::new();
        bits_b.insert(1);
        let report = compare_dirty_bitmaps_with_csr(
            "a",
            "b",
            Some("base".to_string()),
            &bits_a,
            &HashMap::new(),
            &bits_b,
            &HashMap::new(),
            &csr,
            16,
            false,
        );
        let json = serde_json::to_value(&report).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("scoring_enabled"));
        assert!(!obj.contains_key("caller_callee_2hop_linked_nodes"));
        assert!(!obj.contains_key("ranked_conflicts"));
        assert!(!obj.contains_key("tier_summary"));
        assert!(!obj.contains_key("traversal_budget_exhausted"));

        // Existing consumers deserializing baseline JSON without new fields succeed.
        let round_trip: SemanticConflictsReport = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, report);
    }
}
