//! Direct and transitive caller resolution with updated-in-diff classification.
//!
//! Resolves direct callers (`depth = 1`) and transitive callers (`depth = 2..=max_depth`)
//! of at-risk symbols using `devmap-store::Store::callers_page`, then separates
//! callers that were updated within the same pull request diff from un-updated
//! broken callers.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use devmap_query::{Cancel, StackedStore};
use devmap_store::{CallersPage, Store};

use crate::git::ChangedLineMap;
use crate::model::{CallerImpact, MAX_TRANSITIVE_DEPTH};

pub const MAX_TRANSITIVE_CALLERS: usize = 512;

/// Context describing which files and symbols were modified in the same PR diff.
#[derive(Debug, Default)]
pub struct DiffUpdateContext {
    /// Normalized paths of all files modified/added in this PR.
    pub changed_files: BTreeSet<String>,
    /// Post-image changed line ranges per modified file.
    pub changed_lines: ChangedLineMap,
    /// Qualified symbol names that were modified/added in each changed file.
    pub modified_symbols: BTreeSet<String>,
    /// Symbol line spans `(start_line, end_line)` in changed files (post-image).
    /// One name can be declared more than once, as a property and its setter are.
    pub post_symbol_spans: BTreeMap<String, Vec<(u32, u32)>>,
}

impl DiffUpdateContext {
    /// Returns true if `(caller_file, caller_symbol)` was updated in the same PR diff.
    pub fn is_caller_updated(&self, caller_file: &str, caller_symbol: &str) -> bool {
        if !self.changed_files.contains(caller_file) {
            return false;
        }
        // 1. If the caller symbol itself was modified or added in the diff.
        if self.modified_symbols.contains(caller_symbol) {
            return true;
        }
        // 2. If we have both the caller's post-image span and diff hunks for its
        //    file, check whether any diff hunk overlaps the caller symbol's span.
        if let (Some(spans), Some(hunks)) = (
            self.post_symbol_spans.get(caller_symbol),
            self.changed_lines.get(caller_file),
        ) {
            return hunks.iter().any(|&(h_start, h_end)| {
                spans
                    .iter()
                    .any(|&(sym_start, sym_end)| h_start <= sym_end && h_end >= sym_start)
            });
        }
        // 3. Fallback when caller_file was modified in the diff and no finer
        //    span info exists for the caller symbol: treat as updated if the
        //    file has changed lines (or is in buffer mode).
        self.changed_lines
            .get(caller_file)
            .map(|h| !h.is_empty())
            .unwrap_or(true)
    }
}

/// Output of direct + transitive caller resolution for one file's at-risk symbols.
#[derive(Debug, Default)]
pub struct ResolvedCallers {
    pub callers: Vec<CallerImpact>,
    pub ambiguous_callers: usize,
    /// True when the BFS walk stopped because `callers.len()` reached `MAX_TRANSITIVE_CALLERS`.
    pub callers_truncated: bool,
    /// True when callers existed beyond `effective_max_depth` that were not expanded.
    pub depth_capped: bool,
    /// Effective maximum transitive depth used for this walk (`max_depth.clamp(1, MAX_TRANSITIVE_DEPTH)`).
    pub effective_max_depth: usize,
    /// True when `callers_page` returned `Ok(None)` (unindexed / no persisted generation).
    pub store_unindexed: bool,
}

/// Backing graph store for caller resolution: either a standalone [`Store`] or
/// a [`StackedStore`] worktree (base snapshot + delta lane).
#[derive(Clone, Copy)]
pub enum CallerSource<'a> {
    Plain(&'a Store),
    Stacked(&'a StackedStore),
}

impl<'a> CallerSource<'a> {
    fn callers_page(
        self,
        targets: &[String],
        exclude_file: &str,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<CallersPage>> {
        cancel.check()?;
        match self {
            Self::Plain(store) => Ok(store.callers_page(targets, exclude_file, min_confidence)?),
            Self::Stacked(stacked) => {
                stacked.callers_page(targets, exclude_file, min_confidence, cancel)
            }
        }
    }
}

/// Walk direct and transitive callers of `at_risk_symbols` declared in `source_file`.
pub fn resolve_callers_transitive(
    store: &Store,
    at_risk_symbols: &[String],
    source_file: &str,
    min_confidence: f32,
    max_depth: usize,
    ctx: &DiffUpdateContext,
) -> anyhow::Result<ResolvedCallers> {
    resolve_callers_transitive_from(
        CallerSource::Plain(store),
        at_risk_symbols,
        source_file,
        min_confidence,
        max_depth,
        ctx,
        &Cancel::new(),
    )
}

/// Walk direct and transitive callers of `at_risk_symbols` declared in `source_file`
/// over either a standalone [`Store`] or a [`StackedStore`]. An `Err` once
/// `cancel` is tripped: a walk that stopped early is not a caller list.
pub fn resolve_callers_transitive_from(
    source: CallerSource<'_>,
    at_risk_symbols: &[String],
    source_file: &str,
    min_confidence: f32,
    max_depth: usize,
    ctx: &DiffUpdateContext,
    cancel: &Cancel,
) -> anyhow::Result<ResolvedCallers> {
    if at_risk_symbols.is_empty() {
        return Ok(ResolvedCallers::default());
    }

    let capped_depth = max_depth.clamp(1, MAX_TRANSITIVE_DEPTH);
    let page = source.callers_page(at_risk_symbols, source_file, min_confidence, cancel)?;
    let Some(page) = page else {
        return Ok(ResolvedCallers {
            store_unindexed: true,
            effective_max_depth: capped_depth,
            ..ResolvedCallers::default()
        });
    };

    let mut ambiguous_callers = page.total_unfiltered.saturating_sub(page.callers.len());
    let mut callers_truncated = false;
    let mut depth_capped = false;
    let mut store_unindexed = false;
    let mut impacts: Vec<CallerImpact> = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    let mut visited_symbols: HashSet<String> = at_risk_symbols.iter().cloned().collect();

    // Queue entries: (root_target_symbol, current_symbol_to_expand, next_depth).
    let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
    // Frontier symbols discovered at `capped_depth` to probe for deeper callers.
    let mut depth_cap_frontier: Vec<String> = Vec::new();

    for edge in page.callers {
        let key = (
            edge.target_symbol.clone(),
            edge.source_file.clone(),
            edge.source_symbol.clone(),
        );
        if !seen_edges.insert(key) {
            continue;
        }
        if impacts.len() >= MAX_TRANSITIVE_CALLERS {
            callers_truncated = true;
            break;
        }
        let updated_in_diff = ctx.is_caller_updated(&edge.source_file, &edge.source_symbol);
        if visited_symbols.insert(edge.source_symbol.clone()) {
            if capped_depth > 1 {
                queue.push_back((edge.target_symbol.clone(), edge.source_symbol.clone(), 2));
            } else {
                depth_cap_frontier.push(edge.source_symbol.clone());
            }
        }
        impacts.push(CallerImpact {
            target_symbol: edge.target_symbol.clone(),
            caller_file: edge.source_file,
            caller_symbol: edge.source_symbol,
            confidence: edge.confidence,
            depth: 1,
            via_symbol: edge.target_symbol,
            updated_in_diff,
        });
    }

    // BFS for transitive callers (depth 2..=capped_depth).
    while !queue.is_empty() {
        if impacts.len() >= MAX_TRANSITIVE_CALLERS {
            callers_truncated = true;
            break;
        }
        let current_depth = queue.front().map(|e| e.2).unwrap_or(capped_depth + 1);
        if current_depth > capped_depth {
            depth_capped = true;
            break;
        }
        let mut batch: Vec<(String, String)> = Vec::new();
        while let Some(front) = queue.front() {
            if front.2 != current_depth {
                break;
            }
            let (root_target, sym, _) = queue.pop_front().unwrap();
            batch.push((root_target, sym));
        }

        let target_lookup: BTreeMap<String, String> = batch
            .iter()
            .map(|(root_target, sym)| (sym.clone(), root_target.clone()))
            .collect();
        let frontier: Vec<String> = batch.into_iter().map(|(_, sym)| sym).collect();

        let next_page = source.callers_page(&frontier, "", min_confidence, cancel)?;
        let Some(next_page) = next_page else {
            store_unindexed = true;
            break;
        };

        ambiguous_callers = ambiguous_callers.saturating_add(
            next_page
                .total_unfiltered
                .saturating_sub(next_page.callers.len()),
        );

        for edge in next_page.callers {
            let root_target = target_lookup
                .get(&edge.target_symbol)
                .cloned()
                .unwrap_or_else(|| edge.target_symbol.clone());
            let key = (
                root_target.clone(),
                edge.source_file.clone(),
                edge.source_symbol.clone(),
            );
            if !seen_edges.insert(key) {
                continue;
            }
            if impacts.len() >= MAX_TRANSITIVE_CALLERS {
                callers_truncated = true;
                break;
            }
            let updated_in_diff = ctx.is_caller_updated(&edge.source_file, &edge.source_symbol);
            if visited_symbols.insert(edge.source_symbol.clone()) {
                if current_depth < capped_depth {
                    queue.push_back((
                        root_target.clone(),
                        edge.source_symbol.clone(),
                        current_depth + 1,
                    ));
                } else {
                    depth_cap_frontier.push(edge.source_symbol.clone());
                }
            }
            impacts.push(CallerImpact {
                target_symbol: root_target,
                caller_file: edge.source_file,
                caller_symbol: edge.source_symbol,
                confidence: edge.confidence,
                depth: current_depth,
                via_symbol: edge.target_symbol,
                updated_in_diff,
            });
        }
    }

    // Check whether callers exist beyond `capped_depth` without expanding them.
    if !callers_truncated && !store_unindexed && !depth_cap_frontier.is_empty() {
        match source.callers_page(&depth_cap_frontier, "", min_confidence, cancel)? {
            None => store_unindexed = true,
            Some(probe) => {
                if probe
                    .callers
                    .iter()
                    .any(|e| !visited_symbols.contains(&e.source_symbol))
                {
                    depth_capped = true;
                }
            }
        }
    }

    impacts.sort_by(|a, b| {
        (
            a.depth,
            a.updated_in_diff,
            &a.target_symbol,
            &a.caller_file,
            &a.caller_symbol,
        )
            .cmp(&(
                b.depth,
                b.updated_in_diff,
                &b.target_symbol,
                &b.caller_file,
                &b.caller_symbol,
            ))
    });

    Ok(ResolvedCallers {
        callers: impacts,
        ambiguous_callers,
        callers_truncated,
        depth_capped,
        effective_max_depth: capped_depth,
        store_unindexed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_store_path(label: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dc_breaking_callers_{label}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("devmap.sqlite")
    }

    fn seed_edges(db_path: &PathBuf, edges: &[(String, String, String, String, f32)]) -> Store {
        let store = Store::open(db_path).expect("open store");
        drop(store);

        let conn = rusqlite::Connection::open(db_path).expect("raw sqlite open");
        conn.execute(
            "INSERT INTO generations (created_at, head_sha, analysis_json)
             VALUES (1.0, 'deadbeef', '{}')",
            [],
        )
        .unwrap();
        let gen_id: i64 = conn.last_insert_rowid();

        let mut path_ids = std::collections::HashMap::new();
        let mut get_or_insert_path = |p: &str| -> i64 {
            if let Some(&id) = path_ids.get(p) {
                return id;
            }
            conn.execute("INSERT OR IGNORE INTO paths (path) VALUES (?1)", [p])
                .unwrap();
            let id: i64 = conn
                .query_row("SELECT id FROM paths WHERE path = ?1", [p], |r| r.get(0))
                .unwrap();
            path_ids.insert(p.to_string(), id);
            id
        };

        for (src_file, tgt_file, src_sym, tgt_sym, conf) in edges {
            let sf_id = get_or_insert_path(src_file);
            let tf_id = get_or_insert_path(tgt_file);
            conn.execute(
                "INSERT OR IGNORE INTO symbol_texts (text) VALUES (?1)",
                [src_sym],
            )
            .unwrap();
            conn.execute(
                "INSERT OR IGNORE INTO symbol_texts (text) VALUES (?1)",
                [tgt_sym],
            )
            .unwrap();
            let src_id: i64 = conn
                .query_row(
                    "SELECT id FROM symbol_texts WHERE text = ?1",
                    [src_sym],
                    |r| r.get(0),
                )
                .unwrap();
            let tgt_id: i64 = conn
                .query_row(
                    "SELECT id FROM symbol_texts WHERE text = ?1",
                    [tgt_sym],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO edge_facts
                    (source_file_id, target_file_id, source_id, target_id,
                     edge_kind, confidence, resolution, candidate_total, valid_from, valid_to)
                 VALUES (?1, ?2, ?3, ?4, 'Calls', ?5, 'exact', 1, ?6, NULL)",
                rusqlite::params![sf_id, tf_id, src_id, tgt_id, conf, gen_id],
            )
            .unwrap();
        }
        drop(conn);
        Store::open(db_path).expect("reopen store")
    }

    #[test]
    fn reports_unindexed_store_when_no_generation_exists() {
        let db_path = temp_store_path("unindexed");
        let store = Store::open(&db_path).expect("open empty store");
        let res = resolve_callers_transitive(
            &store,
            &["src/a.rs::target".to_string()],
            "src/a.rs",
            0.5,
            3,
            &DiffUpdateContext::default(),
        )
        .expect("resolve");
        assert!(res.store_unindexed, "expected store_unindexed=true");
        assert!(res.callers.is_empty());
        assert!(!res.callers_truncated);
        assert!(!res.depth_capped);
        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn reports_depth_cap_and_depth2_ambiguity_accurately() {
        let db_path = temp_store_path("depth_and_ambig");
        // Chain: target <- d1 (conf 1.0) <- d2 (conf 1.0) <- d3 (conf 1.0)
        // Plus low-confidence (0.2) callers at depth 1 and depth 2 to verify cumulative ambiguity.
        let edges = vec![
            (
                "src/d1.rs".into(),
                "src/core.rs".into(),
                "src/d1.rs::d1".into(),
                "src/core.rs::target".into(),
                1.0,
            ),
            (
                "src/low1.rs".into(),
                "src/core.rs".into(),
                "src/low1.rs::low1".into(),
                "src/core.rs::target".into(),
                0.2,
            ),
            (
                "src/d2.rs".into(),
                "src/d1.rs".into(),
                "src/d2.rs::d2".into(),
                "src/d1.rs::d1".into(),
                1.0,
            ),
            (
                "src/low2a.rs".into(),
                "src/d1.rs".into(),
                "src/low2a.rs::low2a".into(),
                "src/d1.rs::d1".into(),
                0.2,
            ),
            (
                "src/low2b.rs".into(),
                "src/d1.rs".into(),
                "src/low2b.rs::low2b".into(),
                "src/d1.rs::d1".into(),
                0.2,
            ),
            (
                "src/d3.rs".into(),
                "src/d2.rs".into(),
                "src/d3.rs::d3".into(),
                "src/d2.rs::d2".into(),
                1.0,
            ),
        ];
        let store = seed_edges(&db_path, &edges);

        // max_depth = 2 stops before d3 -> depth_capped = true, ambiguous = 1 (d1) + 2 (d2) = 3.
        let capped = resolve_callers_transitive(
            &store,
            &["src/core.rs::target".to_string()],
            "src/core.rs",
            0.5,
            2,
            &DiffUpdateContext::default(),
        )
        .expect("resolve capped");
        assert!(capped.depth_capped, "d3 exists beyond depth 2");
        assert_eq!(capped.effective_max_depth, 2);
        assert!(!capped.callers_truncated);
        assert!(!capped.store_unindexed);
        assert_eq!(capped.callers.len(), 2);
        assert_eq!(
            capped.ambiguous_callers, 3,
            "must sum depth-1 (1) and depth-2 (2) filtered callers"
        );

        // max_depth = 3 reaches d3 which has no callers -> depth_capped = false.
        let uncapped = resolve_callers_transitive(
            &store,
            &["src/core.rs::target".to_string()],
            "src/core.rs",
            0.5,
            3,
            &DiffUpdateContext::default(),
        )
        .expect("resolve uncapped");
        assert!(
            !uncapped.depth_capped,
            "d3 has no further callers so depth 3 is complete"
        );
        assert_eq!(uncapped.callers.len(), 3);
        assert_eq!(uncapped.ambiguous_callers, 3);

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn reports_callers_truncated_at_max_transitive_callers() {
        let db_path = temp_store_path("caller_cap");
        let mut edges = Vec::new();
        // 1 direct caller at depth 1, and MAX_TRANSITIVE_CALLERS + 5 callers at depth 2.
        edges.push((
            "src/mid.rs".into(),
            "src/core.rs".into(),
            "src/mid.rs::mid".into(),
            "src/core.rs::target".into(),
            1.0,
        ));
        for i in 0..(MAX_TRANSITIVE_CALLERS + 5) {
            edges.push((
                format!("src/c_{i:04}.rs"),
                "src/mid.rs".into(),
                format!("src/c_{i:04}.rs::call_{i}"),
                "src/mid.rs::mid".into(),
                1.0,
            ));
        }
        let store = seed_edges(&db_path, &edges);
        let res = resolve_callers_transitive(
            &store,
            &["src/core.rs::target".to_string()],
            "src/core.rs",
            0.5,
            3,
            &DiffUpdateContext::default(),
        )
        .expect("resolve");
        assert!(res.callers_truncated, "expected callers_truncated=true");
        assert_eq!(res.callers.len(), MAX_TRANSITIVE_CALLERS);
        assert!(!res.store_unindexed);

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }
}
