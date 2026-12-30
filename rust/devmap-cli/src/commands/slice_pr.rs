use crate::cli::Cli;
use crate::output::{
    emit_honesty_summary, emit_source_freshness, emit_store_answer, open_for_read,
};
use dc_regress::{SlicePrOptions, SlicePrReport, UnattributedReason, Unavailable};
use devmap_query::bounded::{bounded_reason, bounded_text};

/// Maximum bytes kept for a single sanitized source block (hunk patch or symbol
/// body) before truncation, matching a generous single-item ceiling while
/// guaranteeing no unbounded string reaches the envelope.
const MAX_SOURCE_BLOCK_BYTES: usize = 64 * 1024;

/// Maximum bytes per sanitized line inside a multi-line source block.
const MAX_SOURCE_LINE_BYTES: usize = 4 * 1024;

#[derive(clap::Args)]
#[group(id = "SlicePr")]
pub(crate) struct Args {
    /// The base revision to slice the pull request from. The slice covers
    /// everything between it and the indexed head commit.
    #[arg(long)]
    pub(crate) since: String,
    /// Maximum token budget for the packed PR slice.
    #[arg(long, default_value_t = dc_regress::DEFAULT_SLICE_BUDGET)]
    pub(crate) budget: u32,
    /// How far to walk inbound callers and outbound callees from changed symbols.
    #[arg(long, default_value_t = dc_regress::DEFAULT_BLAST_DEPTH)]
    pub(crate) depth: u32,
    /// Maximum number of diff hunks considered for packing.
    #[arg(long, default_value_t = dc_regress::DEFAULT_MAX_HUNKS)]
    pub(crate) max_hunks: usize,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        since,
        budget,
        depth,
        max_hunks,
    } = args;
    let store = open_for_read(cli)?.require_plain()?;
    let root =
        std::path::absolute(cli.root_hint()).unwrap_or_else(|_| cli.root_hint().to_path_buf());
    let graph = dc_regress_store::StoreGraph::new(&store, &root)?;
    let until = graph.indexed_head().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "this store recorded no head commit, so there is no revision whose \
             content its spans are known to describe — run `devmap build` in a \
             git repository first"
        )
    })?;
    let mut report = dc_regress::slice_pr(
        &root,
        &graph,
        since,
        &until,
        SlicePrOptions {
            budget: *budget,
            depth: *depth,
            max_hunks: *max_hunks,
        },
    );
    sanitize_report(&mut report);
    let store_envelope = devmap_query::HonestyEnvelope::from_store(&store)
        .with_store_analysis_status(&store)
        .with_store_pattern_recovered(&store);
    if cli.json {
        let mut json_envelope = store_envelope;
        json_envelope.extend_summary(walk_gap_caveats(&report.unavailable));
        let mut value = serde_json::to_value(&report)?;
        if let Some(map) = value.as_object_mut() {
            json_envelope.apply_to_json(map);
        }
        emit_store_answer(cli, &store, value)?;
    } else {
        emit_slice_pr(&report);
        emit_honesty_summary(&store_envelope.honesty, cli.verbose);
        emit_source_freshness(&store_envelope.source_freshness);
    }
    Ok(())
}

/// Typed caveats for the walk gaps a slice recorded, classified from each gap's
/// own reason: a plain depth stop stays a note, and anything else, including a
/// gap that names no reason, is a coverage gap.
fn walk_gap_caveats(unavailable: &[Unavailable]) -> devmap_query::HonestySummary {
    let mut summary = devmap_query::HonestySummary::default();
    for item in unavailable {
        let (Unavailable::ConeIncomplete { reason, .. }
        | Unavailable::ImpactIncomplete { reason, .. }
        | Unavailable::AffectedTestsIncomplete { reason, .. }) = item
        else {
            continue;
        };
        let classified =
            devmap_query::HonestySummary::from_legacy_reason(reason.as_deref().unwrap_or_default());
        if classified.is_empty() {
            summary.push_coverage_gap(
                devmap_query::HonestyCategory::CoverageGap,
                None,
                item.describe(),
            );
        } else {
            summary.extend(classified);
        }
    }
    summary
}

/// Sanitizes multi-line source or patch text line-by-line through
/// `devmap_query::bounded::bounded_text` so control and bidi-override
/// characters are escaped while preserving line breaks for code review.
pub(crate) fn sanitize_multiline(text: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut truncated_bytes = 0usize;
    for (idx, line) in text.split('\n').enumerate() {
        let clean = bounded_text(line, MAX_SOURCE_LINE_BYTES);
        let sep = usize::from(idx > 0);
        if out.len() + sep + clean.len() > max_bytes {
            let remaining = max_bytes.saturating_sub(out.len() + sep);
            if idx > 0 && remaining > 0 {
                out.push('\n');
            }
            if remaining > 0 {
                let mut cut = remaining.min(clean.len());
                while cut > 0 && !clean.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push_str(&clean[..cut]);
                truncated_bytes = truncated_bytes.saturating_add(clean.len().saturating_sub(cut));
            } else {
                truncated_bytes = truncated_bytes.saturating_add(clean.len() + sep);
            }
            // Account for remaining lines after this one.
            let consumed_prefix: usize = text.split('\n').take(idx + 1).map(|l| l.len() + 1).sum();
            truncated_bytes =
                truncated_bytes.saturating_add(text.len().saturating_sub(consumed_prefix));
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&clean);
    }
    if truncated_bytes > 0 {
        out.push_str(&format!("…[{truncated_bytes} bytes]"));
    }
    out
}

fn sanitize_report(report: &mut SlicePrReport) {
    for hunk in &mut report.hunks {
        hunk.header = bounded_reason(&hunk.header);
        hunk.patch = sanitize_multiline(&hunk.patch, MAX_SOURCE_BLOCK_BYTES);
    }
    for sym in &mut report.symbols {
        sym.body = sanitize_multiline(&sym.body, MAX_SOURCE_BLOCK_BYTES);
    }
    for caller in &mut report.callers {
        caller.body = sanitize_multiline(&caller.body, MAX_SOURCE_BLOCK_BYTES);
    }
    for callee in &mut report.callees {
        callee.body = sanitize_multiline(&callee.body, MAX_SOURCE_BLOCK_BYTES);
    }
    for item in &mut report.unattributed {
        if let UnattributedReason::ContentUnavailable { reason } = &mut item.reason {
            *reason = bounded_reason(reason);
        }
    }
    for item in &mut report.unavailable {
        match item {
            Unavailable::GraphEmpty { reason }
            | Unavailable::GitUnavailable { reason }
            | Unavailable::BlameRefused { reason, .. }
            | Unavailable::ChangeUnreadable { reason }
            | Unavailable::OwnersUnavailable { reason }
            | Unavailable::BudgetExhausted { reason, .. } => {
                *reason = bounded_reason(reason);
            }
            Unavailable::ConeIncomplete {
                reason: Some(reason),
                ..
            }
            | Unavailable::ImpactIncomplete {
                reason: Some(reason),
                ..
            }
            | Unavailable::AffectedTestsIncomplete {
                reason: Some(reason),
                ..
            } => {
                *reason = bounded_reason(reason);
            }
            _ => {}
        }
    }
    // Re-enforce token budget and completeness counts after escaping.
    report.enforce_budget_invariants();
}

fn format_unattributed_line(path: &str, reason: &str) -> String {
    format!("  - {}: {}", bounded_reason(path), bounded_reason(reason))
}

fn emit_slice_pr(report: &SlicePrReport) {
    outln!(
        "slice-pr {} (head {}, tokens {}/{}, shown {}/{}, hidden {}, truncated {})",
        bounded_reason(&report.change),
        bounded_reason(&report.head_sha),
        report.tokens_used,
        report.budget,
        report.shown,
        report.total,
        report.hidden,
        report.truncated,
    );
    if !report.unavailable.is_empty() {
        outln!("unavailable:");
        for u in &report.unavailable {
            outln!("  - {}", bounded_reason(&u.describe()));
        }
    }
    if !report.unattributed.is_empty() {
        outln!("unattributed ({}):", report.unattributed.len());
        for u in &report.unattributed {
            outln!(
                "{}",
                format_unattributed_line(&u.path, &u.reason.describe())
            );
        }
    }
    outln!(
        "packed: {} hunk(s), {} changed symbol(s), {} caller(s), {} callee(s)",
        report.hunks.len(),
        report.symbols.len(),
        report.callers.len(),
        report.callees.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_multiline_escapes_controls_and_preserves_newlines() {
        let raw = "fn ok() {\n    let x = \"a\u{1b}b\u{202e}c\";\n}";
        let clean = sanitize_multiline(raw, 4096);
        assert!(clean.contains('\n'), "newlines should be preserved");
        assert!(!clean.contains('\u{1b}'), "ESC must be escaped");
        assert!(!clean.contains('\u{202e}'), "bidi override must be escaped");
        assert!(clean.contains("\\u{1b}"));
        assert!(clean.contains("\\u{202e}"));
    }

    fn cone_gap(reason: Option<&str>) -> Unavailable {
        Unavailable::ConeIncomplete {
            depth: 3,
            reached: 4,
            reason: reason.map(str::to_string),
        }
    }

    #[test]
    fn a_walk_gap_that_is_not_a_depth_stop_is_not_labelled_as_one() {
        for reason in [
            Some("3 edge(s) omitted by the token budget"),
            Some("the trace query failed: database is locked"),
            None,
        ] {
            let summary = walk_gap_caveats(&[cone_gap(reason)]);
            assert_eq!(summary.caveats.len(), 1, "{reason:?}: {summary:?}");
            assert_ne!(
                summary.caveats[0].category(),
                devmap_query::HonestyCategory::DepthLimit,
                "{reason:?}"
            );
            assert!(summary.has_warnings(), "{reason:?}");
            let message = summary.caveats[0].message();
            assert!(
                reason.is_none_or(|reason| message.contains(reason)),
                "{message}"
            );
            assert!(!message.is_empty(), "{reason:?}");
        }
    }

    #[test]
    fn a_plain_depth_stop_stays_a_note() {
        let stop = "the walk did not complete: stopped at depth 3; the result is a lower bound, \
                    not the full blast radius";
        let summary = walk_gap_caveats(&[cone_gap(Some(stop))]);
        assert_eq!(summary.depth_only(), Some(3), "{summary:?}");
        assert!(!summary.has_warnings(), "{summary:?}");
    }

    #[test]
    fn format_unattributed_line_escapes_terminal_control_sequences() {
        let line = format_unattributed_line("src/\u{1b}[31mevil\u{202e}.rs", "unindexed");
        assert!(!line.contains('\u{1b}'), "ESC in path must be escaped");
        assert!(!line.contains('\u{202e}'), "bidi in path must be escaped");
        assert!(line.contains("\\u{1b}"));
    }
}
