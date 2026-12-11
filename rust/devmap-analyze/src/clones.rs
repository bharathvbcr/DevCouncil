//! Duplicate-body detection over the signatures stamped at extraction time.
//!
//! Grouping is a join on a hash, so the cost is one pass over the symbols. The
//! judgement is all in what gets grouped and what gets reported:
//!
//! - **Type-1 (`Exact`)** — identical code, modulo formatting and comments. Any
//!   kind with a comparable body qualifies.
//! - **Type-2 (`Structural`)** — the same shape under renaming. Restricted to
//!   callables, because a type declaration's "shape" is only its field count
//!   and arity. Measured on a 651-file Go repository, `Struct` symbols were 107
//!   of 506 structural group members: a fifth of the report was "these two
//!   structs both have four fields".
//!
//! A structural group whose members are all byte-identical says nothing the
//! exact report has not already said, so it is dropped rather than duplicated.

use devmap_extract::model::{BodySketch, Extraction, SymbolKind, BODY_SKETCH_LEN};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Members listed per group.
///
/// This bounds one *item*, which is the only cap this layer applies. Grouping
/// itself is not truncated: the query layer already has a token budget that
/// reports exactly what it withheld, and a second cap here would mean two
/// numbers describing the same cut — the arrangement where a reader adds them,
/// or trusts the smaller one, and is wrong either way. A tree with thousands of
/// duplications gets thousands of groups, and the budget decides how many of
/// them a given caller sees.
pub const MAX_GROUP_MEMBERS: usize = 32;

/// Default Jaccard similarity threshold for Type-3 (`Near`) clone groups.
pub const DEFAULT_NEAR_SIMILARITY: f32 = 0.75;

/// Lowest allowed similarity threshold for Type-3 (`Near`) clone queries.
pub const MIN_NEAR_SIMILARITY: f32 = 0.70;

const NEAR_LSH_BANDS: usize = 8;
const NEAR_LSH_ROWS: usize = BODY_SKETCH_LEN / NEAR_LSH_BANDS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloneKind {
    /// The same code: node kinds and leaf text both match.
    Exact,
    /// The same shape: node kinds match, names and literals differ.
    Structural,
    /// Near-duplicate callable bodies matched by MinHash sketch similarity.
    Near,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneMember {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub span_start: usize,
    pub span_end: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneGroup {
    pub kind: CloneKind,
    /// The hash the members share. Stable across builds for unchanged code, so
    /// a caller can track one duplication over time.
    pub signature: u64,
    /// Smallest body in the group, in non-comment parse nodes. The weight
    /// behind the finding: 500 nodes shared is evidence, 32 is a coincidence.
    pub min_nodes: u32,
    pub members: Vec<CloneMember>,
    /// Members beyond [`MAX_GROUP_MEMBERS`], or 0 when the list is complete.
    #[serde(default)]
    pub members_omitted: usize,
    /// Estimated Jaccard similarity for `Near` groups (`None` for `Exact` and
    /// `Structural`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f32>,
    /// Whether the full (un-truncated) member population spans at least two
    /// distinct files.
    #[serde(skip)]
    pub cross_file: bool,
}

impl CloneGroup {
    /// Whether this group spans at least two distinct files.
    pub fn is_cross_file(&self) -> bool {
        if self.cross_file {
            return true;
        }
        let mut first: Option<&str> = None;
        for member in &self.members {
            match first {
                None => first = Some(member.file_path.as_str()),
                Some(path) if path != member.file_path.as_str() => return true,
                _ => {}
            }
        }
        false
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloneSummary {
    pub groups: Vec<CloneGroup>,
    /// Symbols that carried a body signature — the denominator this report is
    /// over. Without it "no clones" is unreadable: it could mean a clean tree
    /// or a tree nothing was signed in.
    pub signed_symbols: usize,
    /// Symbols with no signature: below the size floor, a kind with no
    /// comparable body, or a file no grammar parsed.
    pub unsigned_symbols: usize,
}

/// What a generation records about duplication: the denominator only.
///
/// The groups themselves are *not* persisted. They are derivable from the three
/// signature columns on the symbol table by the grouping below, so storing them
/// too would put a second copy of the same fact in the database — one that goes
/// stale, and one that had to be truncated to fit. Measured on this workspace a
/// full listing is 496 groups; a persisted copy capped at
/// [`MAX_CLONE_GROUPS`] would have silently dropped 296 of them.
///
/// The coverage counts are kept because they are *not* derivable after the
/// fact: a symbol with no signature leaves no row saying why, and without these
/// two numbers an empty clone report cannot be told from an unexamined tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneCoverage {
    pub signed_symbols: usize,
    pub unsigned_symbols: usize,
}

/// One symbol considered for duplication.
///
/// Owned rather than borrowed because the two producers are a live extraction
/// pass and a SQL row set, and only one of them has anything to borrow from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneCandidate {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub span_start: usize,
    pub span_end: usize,
    pub kind: SymbolKind,
    pub exact: u64,
    pub structural: u64,
    pub nodes: u32,
    pub sketch: Option<BodySketch>,
}

/// Whether a kind's shape or near-similarity means anything under renaming or
/// statement edits.
///
/// Callables only. A struct is its fields; two unrelated structs with the same
/// field count are not "the same shape" in any sense a reader can act on.
fn structurally_comparable(kind: SymbolKind) -> bool {
    matches!(kind, SymbolKind::Function | SymbolKind::Method)
}

/// Estimated Jaccard similarity between two MinHash body sketches.
pub fn sketch_similarity(a: &BodySketch, b: &BodySketch) -> f32 {
    let matches = a.iter().zip(b.iter()).filter(|(x, y)| x == y).count();
    matches as f32 / BODY_SKETCH_LEN as f32
}

/// Count signed and unsigned symbols without grouping anything.
///
/// This is what a build records. It walks the symbols once and allocates
/// nothing: the build path needs the denominator, not the findings, and paying
/// for a full grouping on every build to throw the result away would be a cost
/// with no reader.
pub fn clone_coverage(extractions: &[Extraction]) -> CloneCoverage {
    let mut coverage = CloneCoverage::default();
    for extraction in extractions {
        for symbol in &extraction.symbols {
            if symbol.body_signature.is_some() {
                coverage.signed_symbols += 1;
            } else {
                coverage.unsigned_symbols += 1;
            }
        }
    }
    coverage
}

/// Lift signed symbols out of extractions into grouping candidates.
///
/// The in-process counterpart to reading the signature columns back from the
/// store: both produce the same candidate list, so both reach the same report
/// through [`group_clones`] rather than through two grouping implementations
/// that agree until one of them is changed.
pub fn candidates_from_extractions(extractions: &[Extraction]) -> Vec<CloneCandidate> {
    let mut candidates = Vec::new();
    for extraction in extractions {
        for symbol in &extraction.symbols {
            let Some(signature) = symbol.body_signature else {
                continue;
            };
            candidates.push(CloneCandidate {
                file_path: extraction.file_path.clone(),
                symbol_name: symbol.name.clone(),
                qualified_name: symbol.qualified_name.clone(),
                span_start: symbol.span.start_byte,
                span_end: symbol.span.end_byte,
                kind: symbol.kind,
                exact: signature.exact,
                structural: signature.structural,
                nodes: signature.nodes,
                sketch: signature.sketch,
            });
        }
    }
    candidates
}

/// The single owner of what counts as a clone group.
///
/// `unsigned_symbols` is passed in rather than inferred: a candidate list has
/// no way to know how many symbols were skipped before it was built, and
/// guessing zero would turn a partially-signed tree into a clean bill of health.
pub fn group_clones(candidates: &[CloneCandidate], unsigned_symbols: usize) -> CloneSummary {
    group_clones_with_threshold(candidates, unsigned_symbols, DEFAULT_NEAR_SIMILARITY)
}

/// Like [`group_clones`], with an explicit MinHash similarity threshold for
/// Type-3 (`Near`) clone groups.
pub fn group_clones_with_threshold(
    candidates: &[CloneCandidate],
    unsigned_symbols: usize,
    min_similarity: f32,
) -> CloneSummary {
    let threshold = min_similarity.clamp(MIN_NEAR_SIMILARITY, 1.0);
    let mut by_exact: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut by_structural: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        by_exact.entry(candidate.exact).or_default().push(index);
        if structurally_comparable(candidate.kind) {
            by_structural
                .entry(candidate.structural)
                .or_default()
                .push(index);
        }
    }

    let mut groups: Vec<CloneGroup> = Vec::new();
    for (signature, members) in &by_exact {
        if members.len() < 2 {
            continue;
        }
        groups.push(build_group(
            CloneKind::Exact,
            *signature,
            members,
            candidates,
            None,
        ));
    }
    for (signature, members) in &by_structural {
        if members.len() < 2 {
            continue;
        }
        // Every member byte-identical means the exact report already carries
        // this finding. Reporting it twice inflates the count without adding a
        // fact.
        let distinct_exact = members
            .iter()
            .map(|index| candidates[*index].exact)
            .collect::<HashSet<_>>()
            .len();
        if distinct_exact < 2 {
            continue;
        }
        groups.push(build_group(
            CloneKind::Structural,
            *signature,
            members,
            candidates,
            None,
        ));
    }

    append_near_groups(candidates, threshold, &mut groups);

    // Largest bodies first: a 900-node duplication is worth more of a reader's
    // attention than a 33-node one, whatever the member count. Ties break on
    // full member count then signature. Counting just the displayed sample
    // makes every group of 32 or more tie and lets a smaller group win on its
    // hash instead. The report must rank the population, not its sample (R7).
    groups.sort_by(|a, b| {
        b.min_nodes
            .cmp(&a.min_nodes)
            .then_with(|| {
                (b.members.len() + b.members_omitted).cmp(&(a.members.len() + a.members_omitted))
            })
            .then(a.signature.cmp(&b.signature))
    });

    CloneSummary {
        groups,
        signed_symbols: candidates.len(),
        unsigned_symbols,
    }
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

fn near_group_signature(member_indices: &[usize], candidates: &[CloneCandidate]) -> u64 {
    let mut keys: Vec<(u64, u64)> = member_indices
        .iter()
        .map(|&idx| (candidates[idx].exact, candidates[idx].structural))
        .collect();
    keys.sort_unstable();
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in b"near:" {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    for (exact, structural) in keys {
        for byte in exact.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        for byte in structural.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    hash
}

/// Group near-duplicate callables via banded LSH (`8` bands × `4` rows) over
/// `body_sketch`, suppressing pairs already grouped as `Exact` or `Structural`.
fn append_near_groups(candidates: &[CloneCandidate], threshold: f32, groups: &mut Vec<CloneGroup>) {
    // Group eligible callables by (exact, structural) so identical copies do
    // not expand quadratically inside LSH buckets.
    let mut class_members: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    let mut class_order: Vec<(u64, u64)> = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if !structurally_comparable(cand.kind) || cand.sketch.is_none() {
            continue;
        }
        let key = (cand.exact, cand.structural);
        let entry = class_members.entry(key).or_insert_with(|| {
            class_order.push(key);
            Vec::new()
        });
        entry.push(idx);
    }
    if class_order.len() < 2 {
        return;
    }

    // Representative candidate index per (exact, structural) class.
    let reps: Vec<usize> = class_order
        .iter()
        .map(|key| class_members[key][0])
        .collect();

    // Banded LSH: 8 bands of 4 u32 values each.
    let mut candidate_pairs: HashSet<(usize, usize)> = HashSet::new();
    for band in 0..NEAR_LSH_BANDS {
        let start = band * NEAR_LSH_ROWS;
        let mut buckets: HashMap<[u32; NEAR_LSH_ROWS], Vec<usize>> = HashMap::new();
        for (class_id, &rep_idx) in reps.iter().enumerate() {
            let Some(sketch) = candidates[rep_idx].sketch else {
                continue;
            };
            let mut key = [0u32; NEAR_LSH_ROWS];
            key.copy_from_slice(&sketch[start..start + NEAR_LSH_ROWS]);
            buckets.entry(key).or_default().push(class_id);
        }
        for bucket in buckets.values() {
            if bucket.len() < 2 {
                continue;
            }
            // Bound pathological bucket expansion.
            let limit = bucket.len().min(256);
            for i in 0..limit {
                for j in (i + 1)..limit {
                    let a = bucket[i].min(bucket[j]);
                    let b = bucket[i].max(bucket[j]);
                    candidate_pairs.insert((a, b));
                }
            }
        }
    }

    if candidate_pairs.is_empty() {
        return;
    }

    let mut uf = UnionFind::new(reps.len());
    let mut qualifying_edges: Vec<(usize, usize, f32)> = Vec::new();
    for (ca, cb) in candidate_pairs {
        let a = &candidates[reps[ca]];
        let b = &candidates[reps[cb]];
        // Suppress pairs already grouped as Exact or Structural.
        if a.exact == b.exact || a.structural == b.structural {
            continue;
        }
        let (Some(sa), Some(sb)) = (a.sketch.as_ref(), b.sketch.as_ref()) else {
            continue;
        };
        let sim = sketch_similarity(sa, sb);
        if sim >= threshold {
            uf.union(ca, cb);
            qualifying_edges.push((ca, cb, sim));
        }
    }

    if qualifying_edges.is_empty() {
        return;
    }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut component_sims: HashMap<usize, (f32, usize)> = HashMap::new();
    let mut touched_classes: HashSet<usize> = HashSet::new();
    for (ca, cb, sim) in qualifying_edges {
        let root = uf.find(ca);
        touched_classes.insert(ca);
        touched_classes.insert(cb);
        let entry = component_sims.entry(root).or_insert((0.0, 0));
        entry.0 += sim;
        entry.1 += 1;
    }
    for class_id in touched_classes {
        let root = uf.find(class_id);
        let key = class_order[class_id];
        components
            .entry(root)
            .or_default()
            .extend_from_slice(&class_members[&key]);
    }

    for (root, mut member_indices) in components {
        if member_indices.len() < 2 {
            continue;
        }
        member_indices.sort_unstable();
        member_indices.dedup();
        let (sum_sim, edge_count) = component_sims.get(&root).copied().unwrap_or((threshold, 1));
        let avg_sim = (sum_sim / edge_count.max(1) as f32).clamp(threshold, 1.0);
        let signature = near_group_signature(&member_indices, candidates);
        groups.push(build_group(
            CloneKind::Near,
            signature,
            &member_indices,
            candidates,
            Some(avg_sim),
        ));
    }
}

/// The signatures of every group that would hold a symbol from a file under
/// `under` — a repository-relative file or directory — as `(exact,
/// structural)`.
///
/// Answered from the candidates, not from the grouped report, because a
/// group's member list is capped at [`MAX_GROUP_MEMBERS`]: a group whose copy
/// under the path sorted past the cap would otherwise be filtered out while
/// it is exactly the one asked about. Structural signatures are collected
/// only for kinds [`group_clones`] compares structurally, so a coincident
/// hash on anything else cannot keep a group that holds no member there.
pub fn clone_signatures_under(
    candidates: &[CloneCandidate],
    under: &str,
) -> (
    std::collections::HashSet<u64>,
    std::collections::HashSet<u64>,
) {
    let mut exact = std::collections::HashSet::new();
    let mut structural = std::collections::HashSet::new();
    for candidate in candidates
        .iter()
        .filter(|candidate| path_is_under(&candidate.file_path, under))
    {
        exact.insert(candidate.exact);
        if structurally_comparable(candidate.kind) {
            structural.insert(candidate.structural);
        }
    }
    (exact, structural)
}

/// Whether `file` is `under` itself or inside it, as repository-relative
/// paths: `src/a` holds `src/a/b.rs` and `src/a`, never `src/ab.rs`.
pub fn path_is_under(file: &str, under: &str) -> bool {
    let under = under.trim_start_matches("./").trim_end_matches('/');
    !under.is_empty()
        && (file == under
            || file
                .strip_prefix(under)
                .is_some_and(|rest| rest.starts_with('/')))
}

fn build_group(
    kind: CloneKind,
    signature: u64,
    member_indices: &[usize],
    candidates: &[CloneCandidate],
    similarity: Option<f32>,
) -> CloneGroup {
    let min_nodes = member_indices
        .iter()
        .map(|index| candidates[*index].nodes)
        .min()
        .unwrap_or(0);

    let cross_file = {
        let mut first: Option<&str> = None;
        let mut spans_multiple = false;
        for &index in member_indices {
            let path = candidates[index].file_path.as_str();
            match first {
                None => first = Some(path),
                Some(existing) if existing != path => {
                    spans_multiple = true;
                    break;
                }
                _ => {}
            }
        }
        spans_multiple
    };

    let mut members: Vec<CloneMember> = member_indices
        .iter()
        .map(|index| {
            let candidate = &candidates[*index];
            CloneMember {
                file_path: candidate.file_path.clone(),
                symbol_name: candidate.symbol_name.clone(),
                qualified_name: candidate.qualified_name.clone(),
                span_start: candidate.span_start,
                span_end: candidate.span_end,
            }
        })
        .collect();
    // Sorted by location so the same duplication lists its members in the same
    // order on every build, whatever order the files were walked in.
    members.sort_by(|a, b| {
        (&a.file_path, a.span_start, &a.symbol_name).cmp(&(
            &b.file_path,
            b.span_start,
            &b.symbol_name,
        ))
    });
    let members_omitted = members.len().saturating_sub(MAX_GROUP_MEMBERS);
    members.truncate(MAX_GROUP_MEMBERS);

    CloneGroup {
        kind,
        signature,
        min_nodes,
        members,
        members_omitted,
        similarity,
        cross_file,
    }
}

#[cfg(test)]
mod ranking_regressions {
    use super::{group_clones, CloneCandidate, MAX_GROUP_MEMBERS};
    use devmap_extract::model::SymbolKind;

    // R4/R7: rank the population before applying the member sample cap.
    #[test]
    fn clone_ranking_uses_all_members_before_the_display_cap() {
        let sizes = [2, 31, 32, 33, 65, 1_000];
        let mut candidates = Vec::new();
        for (group, count) in sizes.into_iter().enumerate() {
            let signature = u64::try_from(group).expect("six fixture groups fit in u64");
            for member in 0..count {
                candidates.push(CloneCandidate {
                    file_path: format!("g{group}/m{member:04}.rs"),
                    symbol_name: "Record".into(),
                    qualified_name: "Record".into(),
                    span_start: 0,
                    span_end: 100,
                    kind: SymbolKind::Struct,
                    exact: signature,
                    structural: signature,
                    nodes: 40,
                    sketch: None,
                });
            }
        }
        let report = group_clones(&candidates, 7);
        let counts: Vec<_> = report
            .groups
            .iter()
            .map(|group| group.members.len() + group.members_omitted)
            .collect();
        assert_eq!(counts, sizes.into_iter().rev().collect::<Vec<_>>());
        assert_eq!(report.signed_symbols, candidates.len());
        assert_eq!(report.unsigned_symbols, 7);
        for group in &report.groups {
            assert!(group.members.len() <= MAX_GROUP_MEMBERS);
        }
        candidates.reverse();
        assert_eq!(
            serde_json::to_string(&report).expect("serialize report"),
            serde_json::to_string(&group_clones(&candidates, 7))
                .expect("serialize reversed report")
        );
    }

    // A mutation exposed that the prior structural fixtures all had two
    // members: rejecting every larger group still passed those tests.
    #[test]
    fn structural_clone_groups_include_more_than_two_distinct_bodies() {
        let candidates: Vec<_> = (0..3)
            .map(|member| CloneCandidate {
                file_path: format!("member{member}.py"),
                symbol_name: "compute".into(),
                qualified_name: "compute".into(),
                span_start: 0,
                span_end: 100,
                kind: SymbolKind::Function,
                exact: member,
                structural: 99,
                nodes: 40,
                sketch: None,
            })
            .collect();
        let report = group_clones(&candidates, 0);
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].kind, super::CloneKind::Structural);
        assert_eq!(report.groups[0].members.len(), 3);
        assert_eq!(report.groups[0].members_omitted, 0);
    }

    #[test]
    fn null_sketches_are_skipped_and_never_form_near_groups() {
        let candidates = vec![
            CloneCandidate {
                file_path: "a.py".into(),
                symbol_name: "f1".into(),
                qualified_name: "a.py::f1".into(),
                span_start: 0,
                span_end: 100,
                kind: SymbolKind::Function,
                exact: 1,
                structural: 10,
                nodes: 40,
                sketch: None,
            },
            CloneCandidate {
                file_path: "b.py".into(),
                symbol_name: "f2".into(),
                qualified_name: "b.py::f2".into(),
                span_start: 0,
                span_end: 100,
                kind: SymbolKind::Function,
                exact: 2,
                structural: 20,
                nodes: 40,
                sketch: None,
            },
        ];
        let report = group_clones(&candidates, 0);
        assert!(
            report.groups.is_empty(),
            "null sketches must never match as zero sketches: {:?}",
            report.groups
        );
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use devmap_extract::extract_file;

    const BODY: &str = "\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        else:\n            total -= row.penalty\n    return total\n";

    fn summarize(files: &[(&str, String)]) -> CloneSummary {
        let extractions: Vec<_> = files
            .iter()
            .map(|(path, source)| extract_file(path, source))
            .collect();
        let coverage = clone_coverage(&extractions);
        let candidates = candidates_from_extractions(&extractions);
        assert_eq!(
            candidates.len(),
            coverage.signed_symbols,
            "coverage and candidate extraction disagree on what is signed"
        );
        group_clones(&candidates, coverage.unsigned_symbols)
    }

    #[test]
    fn identical_bodies_in_two_files_are_one_exact_group() {
        let body = format!("def compute(rows, rate):{BODY}");
        let summary = summarize(&[("a.py", body.clone()), ("b.py", body)]);
        let exact: Vec<_> = summary
            .groups
            .iter()
            .filter(|g| g.kind == CloneKind::Exact)
            .collect();
        assert_eq!(
            exact.len(),
            1,
            "expected one exact group: {:?}",
            summary.groups
        );
        assert_eq!(exact[0].members.len(), 2);
        assert_eq!(exact[0].members[0].file_path, "a.py");
        assert_eq!(exact[0].members[1].file_path, "b.py");
    }

    #[test]
    fn a_structural_group_of_identical_bodies_is_not_reported_twice() {
        let body = format!("def compute(rows, rate):{BODY}");
        let summary = summarize(&[("a.py", body.clone()), ("b.py", body)]);
        assert!(
            summary.groups.iter().all(|g| g.kind == CloneKind::Exact),
            "byte-identical bodies were reported as both an exact and a \
             structural finding: {:?}",
            summary.groups
        );
    }

    #[test]
    fn renamed_bodies_are_a_structural_group_and_not_an_exact_one() {
        let original = format!("def compute(rows, rate):{BODY}");
        let renamed = format!("def compute(rows, rate):{}", BODY.replace("total", "sum_"));
        let summary = summarize(&[("a.py", original), ("b.py", renamed)]);
        let kinds: Vec<_> = summary.groups.iter().map(|g| g.kind).collect();
        assert_eq!(
            kinds,
            vec![CloneKind::Structural],
            "renamed copies should be a Type-2 finding only: {:?}",
            summary.groups
        );
        assert_eq!(summary.groups[0].members.len(), 2);
    }

    #[test]
    fn unrelated_bodies_produce_no_groups() {
        let a = "def compute(rows, rate):\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n    return total\n";
        let b = "def render(template, ctx):\n    out = []\n    for key in sorted(ctx):\n        out.append(template.format(key, ctx[key]))\n    return \"\\n\".join(out)\n";
        let summary = summarize(&[("a.py", a.to_string()), ("b.py", b.to_string())]);
        assert!(
            summary.groups.is_empty(),
            "unrelated functions were grouped: {:?}",
            summary.groups
        );
        assert!(
            summary.signed_symbols >= 2,
            "the negative result is vacuous: only {} symbols were signed",
            summary.signed_symbols
        );
    }

    /// "No clones" and "nothing was examined" must not look the same.
    #[test]
    fn an_empty_report_still_carries_its_denominator() {
        let summary = summarize(&[]);
        assert!(summary.groups.is_empty());
        assert_eq!(summary.signed_symbols, 0);
        assert_eq!(summary.unsigned_symbols, 0);

        let trivial = "def name(self):\n    return self._name\n";
        let with_unsigned = summarize(&[("a.py", trivial.to_string())]);
        assert!(with_unsigned.groups.is_empty());
        assert_eq!(
            with_unsigned.signed_symbols, 0,
            "an accessor was signed despite the floor"
        );
        assert!(
            with_unsigned.unsigned_symbols > 0,
            "a file with symbols reported none unsigned; the denominator is wrong"
        );
    }

    /// Two structs with the same field count are not a finding.
    #[test]
    fn type_declarations_are_not_compared_structurally() {
        // Large enough to clear the size floor, so the exclusion under test is
        // the kind rule and not the floor.
        let fields = "\tPath string\n\tLine int\n\tText string\n\tScore float64\n\tKind string\n\tOwner string\n\tDepth int\n\tRatio float64\n\tLabel string\n\tCount int\n\tFlags int\n\tNote string\n";
        let a = format!("package p\n\ntype Match struct {{\n{fields}}}\n");
        let b = format!("package p\n\ntype Skipped struct {{\n{fields}}}\n");
        let summary = summarize(&[("a.go", a), ("b.go", b)]);
        // Non-vacuity: the exclusion must be the kind rule, not the size floor.
        // If these structs were never signed, the assertion below would hold
        // for a reason that has nothing to do with what it claims to test.
        assert_eq!(
            summary.signed_symbols, 2,
            "both structs must carry signatures for this test to mean anything"
        );
        assert!(
            summary
                .groups
                .iter()
                .all(|g| g.kind != CloneKind::Structural),
            "two unrelated structs were reported as the same shape: {:?}",
            summary.groups
        );
        // With body isolation, two renamed Go structs with identical fields DO
        // form an Exact group (Type-1).
        assert_eq!(
            summary
                .groups
                .iter()
                .filter(|g| g.kind == CloneKind::Exact)
                .count(),
            1,
            "renamed structs with identical fields should form one Exact group: {:?}",
            summary.groups
        );
    }

    #[test]
    fn structs_with_different_field_names_produce_no_structural_group() {
        let fields_a = "\tPath string\n\tLine int\n\tText string\n\tScore float64\n\tKind string\n\tOwner string\n\tDepth int\n\tRatio float64\n\tLabel string\n\tCount int\n\tFlags int\n\tNote string\n";
        let fields_b = "\tFile string\n\tRow int\n\tBody string\n\tWeight float64\n\tTag string\n\tAuthor string\n\tLevel int\n\tFactor float64\n\tTitle string\n\tTotal int\n\tBits int\n\tMemo string\n";
        let a = format!("package p\n\ntype Match struct {{\n{fields_a}}}\n");
        let b = format!("package p\n\ntype Skipped struct {{\n{fields_b}}}\n");
        let summary = summarize(&[("a.go", a), ("b.go", b)]);
        assert_eq!(summary.signed_symbols, 2);
        assert!(
            summary.groups.is_empty(),
            "structs with different field names must not form Exact, Structural, or Near groups: {:?}",
            summary.groups
        );
    }

    #[test]
    fn renamed_type_declarations_with_identical_bodies_form_exact_groups() {
        // Rust Struct
        let rs_struct_fields = "    pub path: String,\n    pub line: usize,\n    pub text: String,\n    pub score: f64,\n    pub kind: String,\n    pub owner: String,\n    pub depth: usize,\n    pub ratio: f64,\n";
        let rs_struct = summarize(&[
            (
                "a.rs",
                format!("pub struct Alpha {{\n{rs_struct_fields}}}\n"),
            ),
            ("b.rs", format!("struct Beta {{\n{rs_struct_fields}}}\n")),
        ]);
        assert!(
            rs_struct.groups.iter().any(|g| g.kind == CloneKind::Exact),
            "renamed Rust structs should form an Exact group: {:?}",
            rs_struct.groups
        );

        // Rust Enum
        let rs_enum_variants = "    Alpha { id: u64, label: String },\n    Beta { count: usize, weight: f64 },\n    Gamma { active: bool, tag: String },\n    Delta { code: i32, note: String },\n";
        let rs_enum = summarize(&[
            (
                "a.rs",
                format!("pub enum FirstKind {{\n{rs_enum_variants}}}\n"),
            ),
            (
                "b.rs",
                format!("enum SecondKind {{\n{rs_enum_variants}}}\n"),
            ),
        ]);
        assert!(
            rs_enum.groups.iter().any(|g| g.kind == CloneKind::Exact),
            "renamed Rust enums should form an Exact group: {:?}",
            rs_enum.groups
        );

        // Rust Trait
        let rs_trait_items = "    fn load(&self, path: &str) -> Result<Vec<u8>, String>;\n    fn save(&mut self, path: &str, data: &[u8]) -> Result<(), String>;\n    fn remove(&mut self, path: &str) -> bool;\n";
        let rs_trait = summarize(&[
            (
                "a.rs",
                format!("pub trait StorageA {{\n{rs_trait_items}}}\n"),
            ),
            ("b.rs", format!("trait StorageB {{\n{rs_trait_items}}}\n")),
        ]);
        assert!(
            rs_trait.groups.iter().any(|g| g.kind == CloneKind::Exact),
            "renamed Rust traits should form an Exact group: {:?}",
            rs_trait.groups
        );

        // TypeScript Interface
        let ts_iface_body = "  id: string;\n  name: string;\n  score: number;\n  active: boolean;\n  owner: string;\n  depth: number;\n  ratio: number;\n  label: string;\n  count: number;\n";
        let ts_iface = summarize(&[
            (
                "a.ts",
                format!("export interface RecordA {{\n{ts_iface_body}}}\n"),
            ),
            ("b.ts", format!("interface RecordB {{\n{ts_iface_body}}}\n")),
        ]);
        assert!(
            ts_iface.groups.iter().any(|g| g.kind == CloneKind::Exact),
            "renamed TS interfaces should form an Exact group: {:?}",
            ts_iface.groups
        );

        // Python Class
        let py_class_body = "    def compute(self, rows, rate):\n        total = 0\n        for row in rows:\n            if row.active:\n                total += row.amount * rate\n            else:\n                total -= row.penalty\n        return total\n";
        let py_class = summarize(&[
            ("a.py", format!("class EngineA:\n{py_class_body}")),
            ("b.py", format!("class EngineB:\n{py_class_body}")),
        ]);
        assert!(
            py_class.groups.iter().any(|g| g.kind == CloneKind::Exact
                && g.members.iter().any(|m| m.symbol_name == "EngineA")),
            "renamed Python classes should form an Exact group: {:?}",
            py_class.groups
        );
    }

    #[test]
    fn single_statement_edit_forms_a_near_group_without_duplicating_exact_or_structural() {
        let base = r#"
def process_orders(rows, rate, limit):
    total = 0
    count = 0
    for row in rows:
        if row.active and row.amount > 0:
            total += row.amount * rate
            count += 1
        else:
            total -= row.penalty
    if count > limit:
        total = total * 2
    return total
"#;
        let edited = r#"
def process_orders_v2(rows, rate, limit):
    total = 0
    count = 0
    for row in rows:
        if row.active and row.amount > 0:
            total += row.amount * rate
            count += 1
        else:
            total -= row.penalty
    if count > limit:
        total = total * 2
    audit_log(total, count)
    return total
"#;
        let summary = summarize(&[("a.py", base.to_string()), ("b.py", edited.to_string())]);
        let kinds: Vec<_> = summary.groups.iter().map(|g| g.kind).collect();
        assert_eq!(
            kinds,
            vec![CloneKind::Near],
            "single-statement edit should produce only a Near group: {:?}",
            summary.groups
        );
        let group = &summary.groups[0];
        assert_eq!(group.members.len(), 2);
        assert!(
            group
                .similarity
                .is_some_and(|s| s >= DEFAULT_NEAR_SIMILARITY),
            "near group similarity should meet default threshold: {:?}",
            group.similarity
        );
    }

    #[test]
    fn groups_are_ordered_by_weight_and_are_build_stable() {
        let small = format!("def compute(rows, rate):{BODY}");
        let large = format!(
            "def wide(rows, rate):{}",
            BODY.replace(
                "return total",
                "for extra in rows:\n        total += extra.bonus * rate\n    return total"
            )
        );
        let files = vec![
            ("a.py", small.clone()),
            ("b.py", small.clone()),
            ("c.py", large.clone()),
            ("d.py", large.clone()),
        ];
        let first = summarize(&files);
        let exact_groups: Vec<_> = first
            .groups
            .iter()
            .filter(|g| g.kind == CloneKind::Exact)
            .collect();
        assert_eq!(exact_groups.len(), 2);
        assert!(
            exact_groups[0].min_nodes > exact_groups[1].min_nodes,
            "groups are not ordered by body weight: {:?}",
            exact_groups.iter().map(|g| g.min_nodes).collect::<Vec<_>>()
        );
        for pair in first.groups.windows(2) {
            assert!(
                pair[0].min_nodes >= pair[1].min_nodes,
                "all groups must be ordered by descending min_nodes: {:?}",
                first.groups.iter().map(|g| g.min_nodes).collect::<Vec<_>>()
            );
        }

        // Same tree, files walked in the opposite order: identical report.
        let mut reversed = files.clone();
        reversed.reverse();
        let second = summarize(&reversed);
        assert_eq!(
            serde_json::to_string(&first.groups).unwrap(),
            serde_json::to_string(&second.groups).unwrap(),
            "walk order changed the clone report"
        );
    }
}
