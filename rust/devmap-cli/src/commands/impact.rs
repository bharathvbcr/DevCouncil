use std::collections::HashSet;

use devmap_query::Request;

use crate::cli::Cli;
use crate::commands::BlastCursorArgs;
use crate::daemon_client::{daemon_answer_honored_access_modes, try_query, DaemonQueryOutcome};
use crate::output::{
    emit_blast_radius, emit_daemon_answer, emit_edges, emit_edges_section, emit_text_footer,
    open_for_one_question, TextFooter,
};

#[derive(clap::Args)]
#[group(id = "Impact")]
pub(crate) struct Args {
    /// File path or symbol to compute inbound impact for.
    pub(crate) target: String,
    /// Maximum token budget for the response.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Maximum traversal depth for inbound callers.
    #[arg(long, default_value_t = 3)]
    pub(crate) depth: usize,
    /// Keep only edges at or above a named rung on the resolution ladder:
    /// `deterministic`, `high` or `speculative`. Omitted filters nothing.
    ///
    /// A name rather than a `--min-confidence` float, because the ladder
    /// has named rungs and a caller wanting deterministic edges should not
    /// have to know that means 1.0. The answer carries a `rungs` histogram
    /// of the population *before* the cut, so a short list is never
    /// mistaken for a sparse graph.
    #[arg(long)]
    pub(crate) min_rung: Option<String>,
    /// Keep only edges matching these symbol access modes (`read`, `write`,
    /// `read_write`, `unrecorded`), comma-separated or repeated. Refused
    /// together with `--layers`.
    #[arg(long = "access-mode", value_delimiter = ',')]
    pub(crate) access_modes: Vec<String>,
    /// Also band the reached symbols by distance from the target.
    ///
    /// The flat edge list says *what* reaches the target; it cannot say how
    /// far, because an edge does not carry the hop the walk found it at. A
    /// consumer that needs "3 call it directly and 39 are reached through
    /// those 3" gets it from the kernel here rather than inventing it.
    ///
    /// Refused together with `--min-rung`: the band walk filters on
    /// confidence and has no rung, so honouring one would narrow the edges
    /// and leave the bands wide.
    #[arg(long)]
    pub(crate) layers: bool,
    /// Leave out callers that are tests: a caller in a test file (the
    /// `dc_glob::is_test_path` rule) or a symbol the index records as a test
    /// entry point, which covers a Rust `#[cfg(test)]` module inside a source
    /// file that no path rule can see. How many were left out is printed, so a
    /// short list is never mistaken for the whole population.
    #[arg(long)]
    pub(crate) no_tests: bool,
    #[command(flatten)]
    pub(crate) cursor: BlastCursorArgs,
}

/// Whether `file`/`symbol` is a test, by path or by the index's test entries.
fn is_test_caller(file: &str, symbol: &str, test_symbols: &HashSet<String>) -> bool {
    devmap_query::is_test_path(file) || test_symbols.contains(symbol)
}

/// Drop test callers from an edge answer. `shown` and `total` shrink by
/// what was dropped from the shown items; hidden entries were never seen, so
/// they are left counted and the caller says so.
fn drop_test_edges(
    resp: &mut devmap_query::Response<devmap_resolve::ResolvedEdge>,
    test_symbols: &HashSet<String>,
) -> u32 {
    let before = resp.items.len();
    let mut callers = HashSet::new();
    resp.items.retain(|edge| {
        let test = is_test_caller(&edge.source_file, &edge.source_symbol, test_symbols);
        if test {
            callers.insert(edge.source_symbol.clone());
        }
        !test
    });
    let edges = u32::try_from(before - resp.items.len()).unwrap_or(u32::MAX);
    resp.shown = resp.shown.saturating_sub(edges);
    resp.total = resp.total.saturating_sub(edges);
    // Counted as callers, not edges: one test that calls and references the
    // target is one caller left out.
    u32::try_from(callers.len()).unwrap_or(u32::MAX)
}

/// The same for a banded answer's node lists (`file::symbol` ids).
fn drop_test_nodes(radius: &mut devmap_query::BlastRadius, test_symbols: &HashSet<String>) -> u32 {
    let mut dropped = 0u32;
    for layer in &mut radius.layers.items {
        let before = layer.nodes.len();
        layer.nodes.retain(|node| {
            let file = node
                .split_once("::")
                .map_or(node.as_str(), |(file, _)| file);
            !is_test_caller(file, node, test_symbols)
        });
        let gone = u32::try_from(before - layer.nodes.len()).unwrap_or(u32::MAX);
        layer.node_count = layer.node_count.saturating_sub(gone);
        dropped = dropped.saturating_add(gone);
    }
    if dropped > 0 {
        radius.total_impacted = radius.total_impacted.saturating_sub(dropped);
        radius.next_cursor = None;
    }
    dropped
}

/// Tokens one edge costs in the engine's budget; the filter needs it to cut
/// the remaining edges to the caller's own budget.
use devmap_query::engine::EDGE_TOKENS;

/// With `--no-tests` the engine is asked for this many times the caller's
/// budget, so test edges do not spend the budget the caller meant for
/// production callers; what survives the filter is then cut to that budget.
const NO_TESTS_FETCH_FACTOR: u32 = 8;
const NO_TESTS_FETCH_CAP: u32 = 100_000;

fn fetch_budget(budget: u32, no_tests: bool) -> u32 {
    if no_tests {
        budget
            .saturating_mul(NO_TESTS_FETCH_FACTOR)
            .min(NO_TESTS_FETCH_CAP)
            .max(budget)
    } else {
        budget
    }
}

/// Cut a filtered edge answer back to the caller's budget, counting what the
/// cut hid so the truncation line still says the list is partial.
fn cut_to_budget(resp: &mut devmap_query::Response<devmap_resolve::ResolvedEdge>, budget: u32) {
    let keep = usize::try_from(budget / EDGE_TOKENS).unwrap_or(usize::MAX);
    if resp.items.len() > keep {
        let cut = u32::try_from(resp.items.len() - keep).unwrap_or(u32::MAX);
        resp.items.truncate(keep);
        resp.shown = resp.shown.saturating_sub(cut);
        resp.hidden = resp.hidden.saturating_add(cut);
        resp.truncated = true;
    }
}

fn note_dropped(dropped: u32, band_nodes: u32, hidden_unclassified: u32) {
    if dropped == 0 && band_nodes == 0 {
        return;
    }
    let bands = if band_nodes > 0 {
        format!(", {band_nodes} test node(s) from the depth bands")
    } else {
        String::new()
    };
    let unseen = if hidden_unclassified > 0 {
        format!("; {hidden_unclassified} entries beyond the fetch were not classified")
    } else {
        String::new()
    };
    outln!("left out {dropped} test caller(s){bands} (--no-tests){unseen}");
}

/// Attach explicit client-side test-filter metadata to a JSON impact answer
/// when `--no-tests` is active. Never called when `--no-tests` is false so
/// existing JSON consumers see zero schema drift.
fn attach_no_tests_metadata(
    value: &mut serde_json::Value,
    dropped_callers: u32,
    dropped_band_nodes: Option<u32>,
    unclassified_hidden: u32,
) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.insert("tests_excluded".to_string(), serde_json::json!(true));
    object.insert(
        "dropped_test_callers".to_string(),
        serde_json::json!(dropped_callers),
    );
    if let Some(band_nodes) = dropped_band_nodes {
        object.insert(
            "dropped_test_band_nodes".to_string(),
            serde_json::json!(band_nodes),
        );
    }
    if unclassified_hidden > 0 {
        object.insert(
            "unclassified_hidden".to_string(),
            serde_json::json!(unclassified_hidden),
        );
    }
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        target,
        budget,
        depth,
        min_rung,
        access_modes,
        layers,
        no_tests,
        cursor,
    } = args;
    let parsed_cursor = cursor.parse().map_err(anyhow::Error::msg)?;
    let parsed_modes = if access_modes.is_empty() {
        None
    } else {
        Some(devmap_query::parse_access_modes(access_modes).map_err(anyhow::Error::msg)?)
    };
    let access_modes_param = (!access_modes.is_empty()).then_some(access_modes.as_slice());
    if !*no_tests {
        match try_query(
            cli,
            serde_json::json!({
                "version": devmap_serve::PROTOCOL_VERSION,
                "cmd": "impact",
                "target": target,
                "budget": *budget,
                "depth": *depth,
                "min_rung": min_rung,
                "access_modes": access_modes_param,
                "layers": *layers,
                "cursor": parsed_cursor,
            }),
        ) {
            DaemonQueryOutcome::Answered(value) => {
                if daemon_answer_honored_access_modes(&value, !access_modes.is_empty()) {
                    if cli.json {
                        emit_daemon_answer(cli, &cli.db(), value)?;
                        return Ok(());
                    }
                    if *layers {
                        if let Ok(resp) =
                            serde_json::from_value::<devmap_query::LayeredImpact>(value)
                        {
                            let available = emit_edges_section(&resp.edges, cli.verbose);
                            emit_blast_radius(&resp.blast_radius, cli.verbose);
                            if available {
                                emit_text_footer(
                                    &TextFooter::freshness_and_lane(
                                        Some(&resp.edges.source_freshness),
                                        None,
                                    ),
                                    cli.verbose,
                                )?;
                            }
                            return Ok(());
                        }
                    } else if let Ok(resp) = serde_json::from_value::<
                        devmap_query::Response<devmap_resolve::ResolvedEdge>,
                    >(value)
                    {
                        emit_edges(&resp, cli.verbose, None)?;
                        return Ok(());
                    }
                }
            }
            DaemonQueryOutcome::Rejected(err) => return Err(err),
            DaemonQueryOutcome::Fallback => {}
        }
    }
    let store = open_for_one_question(cli)?;
    let engine = store.engine();
    let req = Request {
        query: target.clone(),
        token_budget: fetch_budget(*budget, *no_tests),
        min_confidence: 0.0,
        max_depth: *depth,
    };
    if *layers {
        // `--min-rung` with `--layers` was refused in validation, so
        // dropping the floor here cannot silently widen an answer a
        // caller asked to narrow.
        let mut resp = engine.impact_layered_with_cursor(req, parsed_cursor.as_ref())?;
        let (mut dropped, mut band_nodes, mut unclassified) = (0, 0, 0);
        if *no_tests {
            let tests = engine.latest_test_entry_symbols()?;
            unclassified = resp.edges.hidden;
            dropped = drop_test_edges(&mut resp.edges, &tests);
            band_nodes = drop_test_nodes(&mut resp.blast_radius, &tests);
            cut_to_budget(&mut resp.edges, *budget);
        }
        if cli.json {
            let mut value = serde_json::to_value(&resp)?;
            if *no_tests {
                attach_no_tests_metadata(&mut value, dropped, Some(band_nodes), unclassified);
            }
            store.emit_answer(cli, value)?;
        } else {
            let available = emit_edges_section(&resp.edges, cli.verbose);
            emit_blast_radius(&resp.blast_radius, cli.verbose);
            note_dropped(dropped, band_nodes, unclassified);
            if available {
                emit_text_footer(
                    &TextFooter::freshness_and_lane(
                        Some(&resp.edges.source_freshness),
                        Some(&store),
                    ),
                    cli.verbose,
                )?;
            } else {
                store.warn_incomplete()?;
            }
        }
    } else {
        let mut resp = engine.impact_at_rung(
            req,
            // Already validated above, so `None` here means "none was
            // asked for", never "one was asked for and did not parse".
            min_rung.as_deref().and_then(devmap_query::Rung::parse),
            parsed_modes.as_deref(),
        )?;
        let (mut dropped, mut unclassified) = (0, 0);
        if *no_tests {
            unclassified = resp.hidden;
            dropped = drop_test_edges(&mut resp, &engine.latest_test_entry_symbols()?);
            cut_to_budget(&mut resp, *budget);
        }
        if cli.json {
            let mut value = serde_json::to_value(&resp)?;
            if *no_tests {
                attach_no_tests_metadata(&mut value, dropped, None, unclassified);
            }
            store.emit_answer(cli, value)?;
        } else {
            let available = emit_edges_section(&resp, cli.verbose);
            note_dropped(dropped, 0, unclassified);
            if available {
                emit_text_footer(
                    &TextFooter::freshness_and_lane(Some(&resp.source_freshness), Some(&store)),
                    cli.verbose,
                )?;
            } else {
                store.warn_incomplete()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_blast_radius(
        nodes: Vec<String>,
        next_cursor: Option<devmap_query::BlastBandCursor>,
    ) -> devmap_query::BlastRadius {
        let count = u32::try_from(nodes.len()).unwrap_or(u32::MAX);
        devmap_query::BlastRadius {
            seeds: vec!["src/lib.rs::target".to_string()],
            seeds_total: 1,
            seeds_omitted: 0,
            unmatched_targets: Vec::new(),
            layers: devmap_query::Response {
                index_state: devmap_query::IndexState::Ready,
                recovery_action: None,
                source_freshness: devmap_query::SourceFreshness::unverified("test"),
                items: vec![devmap_query::BlastLayer {
                    depth: 1,
                    node_count: count,
                    nodes,
                    nodes_omitted: 0,
                    lowest_confidence: Some(1.0),
                    node_confidences: std::collections::BTreeMap::new(),
                    direct: Vec::new(),
                    dispatch: Vec::new(),
                }],
                shown: 1,
                hidden: 0,
                total: 1,
                truncated: false,
                tokens_used: 10,
                resolution: devmap_query::ResolutionAvailability::Available,
                walk_incomplete: None,
                honesty: devmap_query::HonestySummary::default(),
                rungs: None,
                dead_clusters: None,
                dead_clusters_truncated: 0,
                dead_clusters_incomplete: None,
                unreachable_files: None,
                unreachable_files_detailed: None,
                unwired_candidates: None,
                unwired_candidates_detailed: None,
                unwired_excluded: None,
                unwired_incomplete: None,
                excluded: None,
                unresolved_namesakes: None,
                note: None,
                scope: None,
                recovery: None,
                access_accounting: None,
                delta_basis: None,
            },
            total_impacted: count,
            nodes_omitted: 0,
            next_cursor,
        }
    }

    #[test]
    fn drop_test_nodes_decrements_total_impacted_and_clears_next_cursor() {
        let cursor = devmap_query::BlastBandCursor {
            depth: 1,
            after_symbol: Some("tests/a.rs::test_one".to_string()),
            page_limit: Some(2),
            generation_id: Some(1),
        };
        let mut radius = sample_blast_radius(
            vec![
                "src/app.rs::prod_caller".to_string(),
                "src/lib.rs::inline_test".to_string(),
                "tests/a.rs::test_one".to_string(),
            ],
            Some(cursor),
        );
        let tests: HashSet<String> = ["src/lib.rs::inline_test".to_string()]
            .into_iter()
            .collect();

        let dropped = drop_test_nodes(&mut radius, &tests);
        assert_eq!(dropped, 2);
        assert_eq!(
            radius.layers.items[0].nodes,
            vec!["src/app.rs::prod_caller"]
        );
        assert_eq!(radius.layers.items[0].node_count, 1);
        assert_eq!(radius.total_impacted, 1);
        assert_eq!(radius.next_cursor, None);
    }

    #[test]
    fn drop_test_nodes_keeps_counts_and_cursor_when_nothing_dropped() {
        let cursor = devmap_query::BlastBandCursor {
            depth: 1,
            after_symbol: Some("src/app.rs::prod_caller".to_string()),
            page_limit: Some(1),
            generation_id: Some(1),
        };
        let mut radius = sample_blast_radius(
            vec!["src/app.rs::prod_caller".to_string()],
            Some(cursor.clone()),
        );
        let tests: HashSet<String> = HashSet::new();

        let dropped = drop_test_nodes(&mut radius, &tests);
        assert_eq!(dropped, 0);
        assert_eq!(radius.layers.items[0].node_count, 1);
        assert_eq!(radius.total_impacted, 1);
        assert_eq!(radius.next_cursor, Some(cursor));
    }

    #[test]
    fn attach_no_tests_metadata_sets_flat_and_layered_fields() {
        let mut flat = serde_json::json!({ "items": [], "shown": 0, "hidden": 0, "total": 0 });
        attach_no_tests_metadata(&mut flat, 2, None, 0);
        assert_eq!(flat["tests_excluded"], serde_json::json!(true));
        assert_eq!(flat["dropped_test_callers"], serde_json::json!(2));
        assert!(flat.get("dropped_test_band_nodes").is_none());
        assert!(flat.get("unclassified_hidden").is_none());

        let mut layered = serde_json::json!({ "items": [], "shown": 0, "hidden": 5, "total": 5 });
        attach_no_tests_metadata(&mut layered, 3, Some(4), 5);
        assert_eq!(layered["tests_excluded"], serde_json::json!(true));
        assert_eq!(layered["dropped_test_callers"], serde_json::json!(3));
        assert_eq!(layered["dropped_test_band_nodes"], serde_json::json!(4));
        assert_eq!(layered["unclassified_hidden"], serde_json::json!(5));
    }
}
