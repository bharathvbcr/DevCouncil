//! Whole-repository token-budgeted PageRank symbol map.
//!
//! Combines [`crate::ask::personalized_pagerank`] over cross-file symbol
//! references/calls with [`crate::StoreQueryEngine::skeleton`]-style signature
//! formatting so an agent can orient on the highest-impact symbols in a
//! repository within an explicit token budget.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use devmap_extract::model::{EdgeKind, Extraction, SymbolKind};
use devmap_store::GenerationEdges;
use serde::{Deserialize, Serialize};

use crate::ask::personalized_pagerank;
use crate::cancel::Cancel;
use crate::engine::{is_test_path, BYTES_PER_TOKEN, MAX_TOKEN_BUDGET};
use crate::model::{IndexState, RecoveryAction, ResolutionAvailability, SourceFreshness};

/// Default token budget for repository maps.
pub const DEFAULT_REPO_MAP_BUDGET: u32 = 2000;

/// Personalization boost applied to symbols inside caller-requested focus paths.
const FOCUS_PATH_WEIGHT: f32 = 10.0;

/// Base personalization weight for non-focus symbols when `focus_paths` is non-empty.
const NON_FOCUS_WEIGHT: f32 = 0.25;

/// Input options for [`crate::StoreQueryEngine::repo_map`].
#[derive(Debug, Clone, PartialEq)]
pub struct RepoMapQuery {
    /// Optional repository-relative file paths or directory prefixes to boost
    /// in the personalized PageRank teleport vector.
    pub focus_paths: Vec<String>,
    /// Optional language filter (e.g. `["rust", "typescript"]`).
    pub languages: Vec<String>,
    /// Include test files (excluded by default).
    pub include_tests: bool,
    /// Minimum edge confidence in `[0.0, 1.0]` for graph ranking edges.
    pub min_confidence: f32,
    /// Maximum token budget for the returned symbol map.
    pub budget: u32,
}

impl Default for RepoMapQuery {
    fn default() -> Self {
        Self {
            focus_paths: Vec::new(),
            languages: Vec::new(),
            include_tests: false,
            min_confidence: 0.0,
            budget: DEFAULT_REPO_MAP_BUDGET,
        }
    }
}

/// One ranked symbol signature in a [`RepoMapReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoMapSymbol {
    pub file_path: String,
    pub qualified_name: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lines_from_bytes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld: Option<String>,
    /// Personalized PageRank score for this symbol.
    pub rank: f32,
}

/// Ranked repository symbol skeletons strictly fitted to a token budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoMapReport {
    #[serde(default)]
    pub index_state: IndexState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_action: Option<RecoveryAction>,
    pub focus_paths: Vec<String>,
    pub budget: u32,
    pub estimated_tokens: u32,
    pub items: Vec<RepoMapSymbol>,
    pub shown: u32,
    #[serde(default)]
    pub hidden: u32,
    pub total: u32,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub walk_incomplete: Option<String>,
    pub source_freshness: SourceFreshness,
    pub resolution: ResolutionAvailability,
}

/// Token cost estimator for one repository-map symbol row.
pub fn repo_map_symbol_tokens(item: &RepoMapSymbol) -> u32 {
    let body = item
        .signature
        .as_deref()
        .or(item.signature_note.as_deref())
        .unwrap_or("");
    let bytes =
        item.file_path.len() + item.qualified_name.len() + item.kind.len() + body.len() + 42;
    u32::try_from(bytes / BYTES_PER_TOKEN as usize)
        .unwrap_or(u32::MAX)
        .saturating_add(8)
}

fn is_ranking_edge_kind(kind: EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::Calls
            | EdgeKind::References
            | EdgeKind::Imports
            | EdgeKind::Extends
            | EdgeKind::Implements
            | EdgeKind::Instantiates
    )
}

fn normalize_focus_path(raw: &str, repo_root: Option<&str>) -> String {
    let norm = crate::path_norm::normalize_repo_relative(raw, repo_root);
    norm.trim_end_matches('/').to_string()
}

fn matches_focus(file_path: &str, focus_paths: &[String]) -> bool {
    focus_paths.iter().any(|fp| {
        if fp.is_empty() {
            return false;
        }
        file_path == fp
            || file_path
                .strip_prefix(fp.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

struct Candidate<'a> {
    file_path: &'a str,
    symbol: &'a devmap_extract::model::ExtractedSymbol,
}

/// Build a ranked, token-budgeted [`RepoMapReport`] from indexed extractions
/// and stored resolution edges.
pub fn build_repo_map(
    extractions: &[Extraction],
    edges: Option<&GenerationEdges>,
    source_root: Option<&str>,
    query: &RepoMapQuery,
    freshness: SourceFreshness,
    cancel: &Cancel,
) -> anyhow::Result<RepoMapReport> {
    cancel.check()?;
    let budget = query.budget.min(MAX_TOKEN_BUDGET);
    let min_confidence = query.min_confidence.clamp(0.0, 1.0);
    let normalized_focus: Vec<String> = query
        .focus_paths
        .iter()
        .map(|p| normalize_focus_path(p, source_root))
        .filter(|p| !p.is_empty())
        .collect();
    let lang_filter: HashSet<String> = query
        .languages
        .iter()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();

    // Collect candidate symbols in deterministic order (file_path, start_byte, qualified_name).
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for (idx, extraction) in extractions.iter().enumerate() {
        cancel.check_every(idx)?;
        if !query.include_tests && is_test_path(&extraction.file_path) {
            continue;
        }
        if !lang_filter.is_empty()
            && !lang_filter.contains(&extraction.language.to_ascii_lowercase())
        {
            continue;
        }
        for symbol in &extraction.symbols {
            if matches!(
                symbol.kind,
                SymbolKind::File
                    | SymbolKind::Dependency
                    | SymbolKind::Subsystem
                    | SymbolKind::Community
            ) {
                continue;
            }
            candidates.push(Candidate {
                file_path: &extraction.file_path,
                symbol,
            });
        }
    }

    candidates.sort_by(|a, b| {
        a.file_path
            .cmp(b.file_path)
            .then(a.symbol.span.start_byte.cmp(&b.symbol.span.start_byte))
            .then(a.symbol.qualified_name.cmp(&b.symbol.qualified_name))
    });

    if candidates.is_empty() {
        return Ok(RepoMapReport {
            index_state: IndexState::Ready,
            recovery_action: None,
            focus_paths: normalized_focus,
            budget,
            estimated_tokens: 0,
            items: Vec::new(),
            shown: 0,
            hidden: 0,
            total: 0,
            truncated: false,
            walk_incomplete: None,
            source_freshness: freshness,
            resolution: ResolutionAvailability::Available,
        });
    }

    // Map qualified_name -> candidate index for PageRank graph construction.
    let mut qname_to_idx: HashMap<&str, usize> = HashMap::with_capacity(candidates.len());
    for (i, cand) in candidates.iter().enumerate() {
        qname_to_idx
            .entry(cand.symbol.qualified_name.as_str())
            .or_insert(i);
    }

    let mut outbound: Vec<Vec<usize>> = vec![Vec::new(); candidates.len()];
    if let Some(edge_index) = edges {
        for id in 0..edge_index.len() as u32 {
            cancel.check_every(id as usize)?;
            if !is_ranking_edge_kind(edge_index.kind(id)) {
                continue;
            }
            if !edge_index.admits(id, min_confidence) {
                continue;
            }
            let Some(&from) = qname_to_idx.get(edge_index.source_symbol(id)) else {
                continue;
            };
            let Some(&to) = qname_to_idx.get(edge_index.target_symbol(id)) else {
                continue;
            };
            if from != to {
                outbound[from].push(to);
            }
        }
        for neighbours in &mut outbound {
            neighbours.sort_unstable();
            neighbours.dedup();
        }
    }

    let personalization: Vec<f32> = if normalized_focus.is_empty() {
        vec![1.0; candidates.len()]
    } else {
        candidates
            .iter()
            .map(|cand| {
                if matches_focus(cand.file_path, &normalized_focus) {
                    FOCUS_PATH_WEIGHT
                } else {
                    NON_FOCUS_WEIGHT
                }
            })
            .collect()
    };

    let ranks = personalized_pagerank(&outbound, &personalization, cancel)?;

    // Sort candidate indices by descending PageRank, then deterministic tie-breakers.
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        let ra = ranks[a];
        let rb = ranks[b];
        rb.total_cmp(&ra)
            .then_with(|| candidates[a].file_path.cmp(candidates[b].file_path))
            .then_with(|| {
                candidates[a]
                    .symbol
                    .span
                    .start_byte
                    .cmp(&candidates[b].symbol.span.start_byte)
            })
            .then_with(|| {
                candidates[a]
                    .symbol
                    .qualified_name
                    .cmp(&candidates[b].symbol.qualified_name)
            })
    });

    // Lazily cache line indices per file only for files that actually fit in the budget.
    let mut line_indices: HashMap<&str, Option<Vec<usize>>> = HashMap::new();
    let mut items: Vec<RepoMapSymbol> = Vec::new();
    let mut used_tokens: u32 = 0;

    for (step, &idx) in order.iter().enumerate() {
        cancel.check_every(step)?;
        let cand = &candidates[idx];
        let path = cand.file_path;
        let sym = cand.symbol;

        let withheld = devmap_extract::secret::is_secret_path(path)
            .then(|| devmap_extract::secret::WITHHELD_SECRET_PATH.to_string());
        let (signature, signature_note) = match &sym.signature {
            _ if withheld.is_some() => (
                None,
                Some(format!(
                    "withheld: {}",
                    devmap_extract::secret::WITHHELD_SECRET_PATH
                )),
            ),
            Some(text) if !text.is_empty() => (Some(text.clone()), None),
            _ => (None, Some("not extracted".to_string())),
        };

        // Compute provisional item to measure token cost before reading disk for line numbers.
        let mut item = RepoMapSymbol {
            file_path: path.to_string(),
            qualified_name: sym.qualified_name.clone(),
            kind: sym.kind.as_str().to_string(),
            start_line: (sym.span.start_byte as u32).saturating_add(1),
            end_line: (sym.span.end_byte as u32).saturating_add(1).max(1),
            start_byte: sym.span.start_byte,
            end_byte: sym.span.end_byte,
            lines_from_bytes: true,
            signature,
            signature_note,
            withheld,
            rank: ranks[idx],
        };

        let cost = repo_map_symbol_tokens(&item);
        if used_tokens.saturating_add(cost) > budget {
            break;
        }

        // Hydrate line numbers from on-disk file when readable.
        let line_starts = line_indices.entry(path).or_insert_with(|| {
            devmap_extract::safe_fs::read_repo_source(
                source_root.map(Path::new),
                path,
                devmap_extract::MAX_SOURCE_BYTES,
            )
            .ok()
            .map(|text| compute_line_starts(&text))
        });
        if let Some(starts) = line_starts.as_deref() {
            let (start_line, end_line) =
                byte_span_to_lines(starts, sym.span.start_byte, sym.span.end_byte);
            item.start_line = start_line;
            item.end_line = end_line;
            item.lines_from_bytes = false;
        }

        used_tokens = used_tokens.saturating_add(cost);
        items.push(item);
    }

    let total = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
    let shown = u32::try_from(items.len()).unwrap_or(u32::MAX);
    let hidden = total.saturating_sub(shown);
    let truncated = hidden > 0;

    Ok(RepoMapReport {
        index_state: IndexState::Ready,
        recovery_action: None,
        focus_paths: normalized_focus,
        budget,
        estimated_tokens: used_tokens,
        items,
        shown,
        hidden,
        total,
        truncated,
        walk_incomplete: None,
        source_freshness: freshness,
        resolution: ResolutionAvailability::Available,
    })
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_for_byte(starts: &[usize], byte: usize) -> u32 {
    let pos = starts.partition_point(|&start| start <= byte);
    u32::try_from(pos.max(1)).unwrap_or(u32::MAX)
}

fn byte_span_to_lines(starts: &[usize], start_byte: usize, end_byte: usize) -> (u32, u32) {
    let start_line = line_for_byte(starts, start_byte);
    let end_anchor = end_byte.saturating_sub(1).max(start_byte);
    let end_line = line_for_byte(starts, end_anchor).max(start_line);
    (start_line, end_line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_extract::model::{ExtractedSymbol, Span};
    use devmap_store::StoredEdge;
    use std::sync::Arc;

    fn make_symbol(file: &str, name: &str, start: usize, end: usize, sig: &str) -> ExtractedSymbol {
        ExtractedSymbol {
            name: name.to_string(),
            qualified_name: format!("{file}::{name}"),
            kind: SymbolKind::Function,
            span: Span {
                start_byte: start,
                end_byte: end,
            },
            is_exported: true,
            docstring: None,
            signature: Some(sig.to_string()),
            parent_symbol: None,
            body_signature: None,
            declaration_hash: None,
            return_type: None,
            php_namespace: None,
            is_test_scoped: false,
        }
    }

    fn make_extraction(file: &str, lang: &str, symbols: Vec<ExtractedSymbol>) -> Extraction {
        let mut ext: Extraction = serde_json::from_value(serde_json::json!({
            "file_path": file,
            "language": lang,
            "content_hash": 0,
            "parse_outcome": devmap_extract::model::ParseOutcome::Clean,
            "symbols": [],
            "imports": [],
            "calls": []
        }))
        .expect("deserialize minimal Extraction");
        ext.symbols = symbols;
        ext
    }

    fn make_edge(src_file: &str, src_sym: &str, dst_file: &str, dst_sym: &str) -> StoredEdge {
        StoredEdge {
            source_file: src_file.to_string(),
            target_file: dst_file.to_string(),
            source_symbol: src_sym.to_string(),
            target_symbol: dst_sym.to_string(),
            edge_kind: "Calls".to_string(),
            confidence: 1.0,
            resolution: None,
        }
    }

    #[test]
    fn pagerank_ranks_most_referenced_symbol_first_and_respects_budget() {
        let exts = vec![
            make_extraction(
                "src/core.rs",
                "rust",
                vec![
                    make_symbol("src/core.rs", "hub", 0, 20, "pub fn hub() -> i32"),
                    make_symbol("src/core.rs", "leaf", 25, 45, "pub fn leaf() -> i32"),
                ],
            ),
            make_extraction(
                "src/a.rs",
                "rust",
                vec![make_symbol(
                    "src/a.rs",
                    "caller_a",
                    0,
                    20,
                    "pub fn caller_a()",
                )],
            ),
            make_extraction(
                "src/b.rs",
                "rust",
                vec![make_symbol(
                    "src/b.rs",
                    "caller_b",
                    0,
                    20,
                    "pub fn caller_b()",
                )],
            ),
        ];
        let stored_edges = vec![
            make_edge(
                "src/a.rs",
                "src/a.rs::caller_a",
                "src/core.rs",
                "src/core.rs::hub",
            ),
            make_edge(
                "src/b.rs",
                "src/b.rs::caller_b",
                "src/core.rs",
                "src/core.rs::hub",
            ),
        ];
        let edges = GenerationEdges::build(Arc::new(stored_edges), None).expect("build edges");

        let full = build_repo_map(
            &exts,
            Some(&edges),
            None,
            &RepoMapQuery {
                budget: 2000,
                ..Default::default()
            },
            SourceFreshness::verified(true, 1),
            &Cancel::new(),
        )
        .expect("repo_map");

        assert_eq!(full.total, 4);
        assert_eq!(full.shown, 4);
        assert!(!full.truncated);
        assert_eq!(full.items[0].qualified_name, "src/core.rs::hub");
        assert!(full.estimated_tokens <= full.budget);

        // Tight budget must strictly cap estimated_tokens <= budget and truncate.
        let one_item_cost = repo_map_symbol_tokens(&full.items[0]);
        let tight = build_repo_map(
            &exts,
            Some(&edges),
            None,
            &RepoMapQuery {
                budget: one_item_cost,
                ..Default::default()
            },
            SourceFreshness::verified(true, 1),
            &Cancel::new(),
        )
        .expect("tight repo_map");
        assert_eq!(tight.shown, 1);
        assert_eq!(tight.hidden, 3);
        assert!(tight.truncated);
        assert!(tight.estimated_tokens <= tight.budget);
        assert_eq!(tight.items[0].qualified_name, "src/core.rs::hub");
    }

    #[test]
    fn focus_paths_boosts_matching_files() {
        let exts = vec![
            make_extraction(
                "src/alpha.rs",
                "rust",
                vec![make_symbol(
                    "src/alpha.rs",
                    "alpha_fn",
                    0,
                    20,
                    "pub fn alpha_fn()",
                )],
            ),
            make_extraction(
                "src/beta.rs",
                "rust",
                vec![make_symbol(
                    "src/beta.rs",
                    "beta_fn",
                    0,
                    20,
                    "pub fn beta_fn()",
                )],
            ),
        ];

        let report = build_repo_map(
            &exts,
            None,
            None,
            &RepoMapQuery {
                focus_paths: vec!["src/beta.rs".to_string()],
                budget: 2000,
                ..Default::default()
            },
            SourceFreshness::verified(true, 1),
            &Cancel::new(),
        )
        .expect("focused repo_map");

        assert_eq!(report.items[0].qualified_name, "src/beta.rs::beta_fn");
        assert!(report.items[0].rank > report.items[1].rank);
    }

    #[test]
    fn secret_paths_withhold_signatures() {
        let exts = vec![make_extraction(
            ".env.local",
            "dotenv",
            vec![make_symbol(
                ".env.local",
                "API_KEY",
                0,
                20,
                "API_KEY=supersecret",
            )],
        )];

        let report = build_repo_map(
            &exts,
            None,
            None,
            &RepoMapQuery::default(),
            SourceFreshness::verified(true, 1),
            &Cancel::new(),
        )
        .expect("secret repo_map");

        assert_eq!(report.items.len(), 1);
        assert!(report.items[0].signature.is_none());
        assert!(report.items[0].withheld.is_some());
    }
}
