use clap::ValueEnum;

use crate::cli::Cli;
use crate::commands::BlastCursorArgs;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{emit_daemon_answer, emit_text_footer, open_for_read, ReadStore, TextFooter};

#[derive(clap::Args)]
#[group(id = "Blast")]
pub(crate) struct Args {
    /// The revision the change is measured from. The change is everything
    /// between it and the indexed head.
    #[arg(long, conflicts_with = "at")]
    pub(crate) since: Option<String>,
    /// An explicit location instead of a diff: `path:start-end`, or
    /// `path:line` for one line. Read at the indexed head.
    ///
    /// For "what depends on the line I am looking at", which has no
    /// revision range to speak of.
    #[arg(long, conflicts_with = "since")]
    pub(crate) at: Option<String>,
    /// How far to walk inbound call edges from the changed symbols.
    #[arg(long, default_value_t = dc_regress::DEFAULT_BLAST_DEPTH)]
    pub(crate) depth: u32,
    /// Optional maximum token budget for the response.
    #[arg(short, long)]
    pub(crate) budget: Option<u32>,
    /// How to render the report. `markdown` is for review notes; analysis
    /// still runs in `dc-regress`. `--json` wins when both are set.
    #[arg(long, value_enum, default_value_t = BlastFormat::Text)]
    pub(crate) format: BlastFormat,
    #[command(flatten)]
    pub(crate) cursor: BlastCursorArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        since,
        at,
        depth,
        budget,
        format,
        cursor,
    } = args;
    let parsed_cursor = cursor.parse().map_err(anyhow::Error::msg)?;
    let answer = try_query(
        cli,
        serde_json::json!({
            "version": devmap_serve::PROTOCOL_VERSION,
            "cmd": "blast",
            "since": since,
            "at": at,
            "depth": *depth,
            "budget": *budget,
            "cursor": parsed_cursor,
        }),
    );
    match answer {
        DaemonQueryOutcome::Answered(value) => {
            if cli.json {
                emit_daemon_answer(cli, &cli.db(), value)?;
                return Ok(());
            }
            if let Ok(report) = serde_json::from_value::<dc_regress::BlastReport>(value) {
                if *format == BlastFormat::Markdown {
                    emit_blast_markdown(&report);
                } else {
                    emit_blast(&report);
                }
                emit_text_footer(&TextFooter::freshness_and_lane(None, None), cli.verbose)?;
                return Ok(());
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let read_store = open_for_read(cli)?;
    let current_generation = match &read_store {
        ReadStore::Plain(store) => store.latest_generation_id()?,
        ReadStore::Stacked(stacked) => stacked.base_store().latest_generation_id()?,
    };
    devmap_serve::check_blast_cursor_generation(parsed_cursor.as_ref(), current_generation)?;
    let (root, graph) = match &read_store {
        ReadStore::Plain(store) => {
            let root = std::path::absolute(cli.root_hint())
                .unwrap_or_else(|_| cli.root_hint().to_path_buf());
            let graph = dc_regress_store::StoreGraph::new(store, &root)?;
            (root, graph)
        }
        ReadStore::Stacked(stacked) => {
            let root = stacked.worktree_root().to_path_buf();
            let graph = dc_regress_store::StoreGraph::from_stacked(stacked)?;
            (root, graph)
        }
    };
    // Pinned to the indexed head for the same reason `suspects` is:
    // the graph's byte offsets describe that revision's content and
    // no other, so any other post-image makes every file's basis check
    // refuse — a report of nothing but refusals rather than a wrong
    // answer, but still not an answer.
    let until = graph.indexed_head().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "this store recorded no head commit, so there is no revision whose \
             content its spans are known to describe — run `devmap build` in a \
             git repository first"
        )
    })?;
    let analyze = |depth: u32| -> anyhow::Result<dc_regress::BlastReport> {
        Ok(match (since.as_deref(), at.as_deref()) {
            (Some(since), _) => dc_regress::blast(&root, &graph, since, &until, depth),
            (None, Some(at)) => {
                let (path, start, end) = dc_regress::change::parse_location(at)
                    .map_err(|error| anyhow::anyhow!(error))?;
                dc_regress::blast::blast_change_with_program(
                    std::ffi::OsStr::new("git"),
                    &root,
                    &graph,
                    &dc_regress::ChangeSet::at(&path, start, end),
                    at,
                    &until,
                    depth,
                )
            }
            // Refused in `validate` before the store was opened.
            (None, None) => unreachable!("blast requires --since or --at"),
        })
    };
    let mut report = analyze(*depth)?;
    let _ = devmap_serve::paginate_blast_report(
        &mut report,
        parsed_cursor.as_ref(),
        current_generation,
    );
    if cli.json || budget.is_some() {
        let value = serde_json::to_value(&report)?;
        let value = devmap_serve::apply_optional_budget("devmap_blast", value, *budget)?;
        if cli.json {
            read_store.emit_answer(cli, value)?;
            return Ok(());
        }
        if let Ok(fitted) = serde_json::from_value::<dc_regress::BlastReport>(value) {
            report = fitted;
        }
    }
    if *format == BlastFormat::Markdown {
        emit_blast_markdown(&report);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&read_store)),
            cli.verbose,
        )?;
    } else {
        emit_blast(&report);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&read_store)),
            cli.verbose,
        )?;
    }
    Ok(())
}

/// How `devmap blast` renders when `--json` is not set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum BlastFormat {
    #[default]
    Text,
    Markdown,
}

/// `start-end` for a human renderer. The whole-file sentinel is "to the end of
/// the file" (it is `null` in JSON), never the number `u32::MAX`.
pub(crate) fn line_span(start: u32, end: u32) -> String {
    if end == dc_regress::WHOLE_FILE_END_LINE {
        format!("{start}-EOF")
    } else {
        format!("{start}-{end}")
    }
}

/// Render a blast report.
///
/// The refusals and the unattributed lines print *first*, for the same reason
/// they do in `emit_suspects`: a reader's question is "is this the whole
/// story", and an impact list computed from half the change looks exactly like
/// one computed from all of it.
fn emit_blast(report: &dc_regress::BlastReport) {
    let rendered = render_blast_text(report);
    crate::write_stdout(format_args!("{rendered}"));
}

fn render_blast_text(report: &dc_regress::BlastReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let warnings = report.incompleteness_messages();
    if !warnings.is_empty() {
        let _ = writeln!(out, "could not examine everything:");
        for warning in &warnings {
            let _ = writeln!(out, "  - {warning}");
        }
        let _ = writeln!(out);
    }

    if report.changed_files.is_empty() {
        // The distinction this whole command is built on, applied to its own
        // summary line. An empty change set after a refusal is not a finding
        // that nothing changed — it is the absence of a finding, and printing
        // "changed no files" under a banner explaining that the diff could not
        // be read invites a reader to take the first sentence and leave.
        if report.complete {
            let _ = writeln!(out, "{} changed no files", report.change);
        } else {
            let _ = writeln!(
                out,
                "{}: what changed could not be determined — see above. This is not a \
                 finding that nothing changed.",
                report.change
            );
        }
        return out;
    }

    let _ = writeln!(
        out,
        "{}: {} file(s) changed, {} symbol(s) touched",
        report.change,
        report.changed_files.len(),
        report.seeds.len()
    );
    for seed in report.seeds.iter().take(10) {
        let _ = writeln!(
            out,
            "  changed  {} ({}-{}, {} line(s){})",
            seed.qualified_name,
            seed.start_line,
            seed.end_line,
            seed.changed_lines,
            if seed.deletion_only {
                ", deletions only"
            } else {
                ""
            }
        );
    }
    if report.seeds.len() > 10 {
        let _ = writeln!(
            out,
            "  … {} more changed symbol(s)",
            report.seeds.len() - 10
        );
    }

    // Printed even when empty is *not* the rule here — an empty list with
    // nothing in `unavailable` means the change really did land entirely in
    // symbols, which is worth not saying. A non-empty one is always shown in
    // full up to its own cap, because each entry is a place the walk could not
    // start.
    if !report.unattributed.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{} range(s) landed in no symbol — the impact below cannot account for them:",
            report.unattributed.len()
        );
        for entry in report.unattributed.iter().take(10) {
            if entry.start_line == 0 {
                let _ = writeln!(out, "  {}: {}", entry.path, entry.reason.describe());
            } else {
                let _ = writeln!(
                    out,
                    "  {}:{}: {}",
                    entry.path,
                    line_span(entry.start_line, entry.end_line),
                    entry.reason.describe()
                );
            }
        }
        if report.unattributed.len() > 10 {
            let _ = writeln!(out, "  … {} more", report.unattributed.len() - 10);
        }
    }

    let _ = writeln!(out);
    if report.impacted.is_empty() {
        if report.complete {
            let _ = writeln!(out, "nothing outside the changed symbols depends on them");
        } else {
            let _ = writeln!(
                out,
                "no dependents found — but the analysis was incomplete, so this is not \
                 evidence that none exist"
            );
        }
    } else {
        let _ = writeln!(out, "{} symbol(s) affected:", report.impacted.len());
        for symbol in report.impacted.iter().take(15) {
            let _ = writeln!(out, "  d{} {}", symbol.distance, symbol.qualified_name);
        }
        if report.impacted.len() > 15 {
            let _ = writeln!(out, "  … {} more", report.impacted.len() - 15);
        }
        if report.nodes_omitted > 0 {
            let _ = writeln!(
                out,
                "  … {} more impacted symbol(s) on subsequent page(s)",
                report.nodes_omitted
            );
        }
    }
    if let Some(cursor) = report.next_cursor.as_ref() {
        if let Ok(json) = serde_json::to_string(cursor) {
            let _ = writeln!(out, "next_cursor: {json}");
        }
    }

    if !report.modules.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{} module(s) affected:", report.modules.len());
        for module in report.modules.iter().take(15) {
            let _ = writeln!(
                out,
                "  d{} {} ({} file(s), {} symbol(s){}, tests: {})",
                module.nearest_distance,
                module.path,
                module.files,
                module.symbols,
                if module.changed { ", changed" } else { "" },
                test_signal_label(module.test_signal)
            );
        }
        if report.modules.len() > 15 {
            let _ = writeln!(out, "  … {} more", report.modules.len() - 15);
        }
    }

    if !report.tests.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{} test file(s) to run:", report.tests.len());
        for test in report.tests.iter().take(20) {
            let _ = writeln!(out, "  d{} {}", test.distance, test.path);
        }
        if report.tests.len() > 20 {
            let _ = writeln!(out, "  … {} more", report.tests.len() - 20);
        }
    }

    if !report.owners.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{} owner(s):", report.owners.len());
        for owner in report.owners.iter().take(15) {
            let _ = writeln!(out, "  {} <{}>", owner.name, owner.email);
        }
        if report.owners.len() > 15 {
            let _ = writeln!(out, "  … {} more", report.owners.len() - 15);
        }
    }
    out
}

/// Markdown rendering of a blast report for review notes.
///
/// Analysis stays in `dc-regress`; this is only presentation. Refusals and
/// unattributed ranges print first for the same reason as [`emit_blast`].
fn emit_blast_markdown(report: &dc_regress::BlastReport) {
    let rendered = render_blast_markdown(report);
    crate::write_stdout(format_args!("{rendered}"));
}

fn render_blast_markdown(report: &dc_regress::BlastReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "# Blast: {}", report.change);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Complete: **{}**",
        if report.complete { "yes" } else { "no" }
    );

    let warnings = report.incompleteness_messages();
    if !warnings.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Could not examine everything");
        for warning in &warnings {
            let _ = writeln!(out, "- {warning}");
        }
    }

    if report.changed_files.is_empty() {
        let _ = writeln!(out);
        if report.complete {
            let _ = writeln!(out, "Changed no files.");
        } else {
            let _ = writeln!(
                out,
                "What changed could not be determined — see above. This is not a finding \
                 that nothing changed."
            );
        }
        return out;
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Change");
    let _ = writeln!(
        out,
        "{} file(s) changed, {} symbol(s) touched.",
        report.changed_files.len(),
        report.seeds.len()
    );
    for seed in report.seeds.iter().take(20) {
        let _ = writeln!(
            out,
            "- `{}` ({}–{}, {} line(s){})",
            seed.qualified_name,
            seed.start_line,
            seed.end_line,
            seed.changed_lines,
            if seed.deletion_only {
                ", deletions only"
            } else {
                ""
            }
        );
    }
    if report.seeds.len() > 20 {
        let _ = writeln!(out, "- … {} more", report.seeds.len() - 20);
    }

    if !report.unattributed.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Unattributed");
        let _ = writeln!(
            out,
            "{} range(s) landed in no symbol — the impact below cannot account for them:",
            report.unattributed.len()
        );
        for entry in report.unattributed.iter().take(20) {
            if entry.start_line == 0 {
                let _ = writeln!(out, "- `{}`: {}", entry.path, entry.reason.describe());
            } else {
                let _ = writeln!(
                    out,
                    "- `{}:{}`: {}",
                    entry.path,
                    line_span(entry.start_line, entry.end_line),
                    entry.reason.describe()
                );
            }
        }
        if report.unattributed.len() > 20 {
            let _ = writeln!(out, "- … {} more", report.unattributed.len() - 20);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Impacted");
    if report.impacted.is_empty() {
        if report.complete {
            let _ = writeln!(out, "Nothing outside the changed symbols depends on them.");
        } else {
            let _ = writeln!(
                out,
                "No dependents found — but the analysis was incomplete, so this is not \
                 evidence that none exist."
            );
        }
    } else {
        for symbol in report.impacted.iter().take(30) {
            let _ = writeln!(out, "- d{} `{}`", symbol.distance, symbol.qualified_name);
        }
        if report.impacted.len() > 30 {
            let _ = writeln!(out, "- … {} more", report.impacted.len() - 30);
        }
        if report.nodes_omitted > 0 {
            let _ = writeln!(
                out,
                "- … {} more impacted symbol(s) on subsequent page(s)",
                report.nodes_omitted
            );
        }
    }
    if let Some(cursor) = report.next_cursor.as_ref() {
        if let Ok(json) = serde_json::to_string(cursor) {
            let _ = writeln!(out);
            let _ = writeln!(out, "Next cursor: `{json}`");
        }
    }

    if !report.modules.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Modules");
        for module in report.modules.iter().take(30) {
            let _ = writeln!(
                out,
                "- d{} `{}` ({} file(s), {} symbol(s){}, tests: {})",
                module.nearest_distance,
                module.path,
                module.files,
                module.symbols,
                if module.changed { ", changed" } else { "" },
                test_signal_label(module.test_signal)
            );
        }
        if report.modules.len() > 30 {
            let _ = writeln!(out, "- … {} more", report.modules.len() - 30);
        }
    }

    if !report.tests.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Tests");
        for test in report.tests.iter().take(30) {
            let _ = writeln!(out, "- d{} `{}`", test.distance, test.path);
        }
        if report.tests.len() > 30 {
            let _ = writeln!(out, "- … {} more", report.tests.len() - 30);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Owners");
    if report.owners.is_empty() {
        if report
            .unavailable
            .iter()
            .any(|u| matches!(u, dc_regress::Unavailable::OwnersUnavailable { .. }))
        {
            let _ = writeln!(out, "Owners could not be read — see the refusals above.");
        } else {
            let _ = writeln!(out, "No owners recorded for the changed paths.");
        }
    } else {
        for owner in report.owners.iter().take(30) {
            let _ = writeln!(out, "- {} `<{}>`", owner.name, owner.email);
        }
        if report.owners.len() > 30 {
            let _ = writeln!(out, "- … {} more", report.owners.len() - 30);
        }
    }
    out
}

fn test_signal_label(signal: dc_regress::TestSignal) -> &'static str {
    match signal {
        dc_regress::TestSignal::Changed => "changed",
        dc_regress::TestSignal::Stale => "stale",
        dc_regress::TestSignal::None => "none",
        dc_regress::TestSignal::Na => "n/a",
        dc_regress::TestSignal::Unavailable => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> dc_regress::BlastReport {
        dc_regress::BlastReport::new(
            "cmd/manvi/refresh.go:307".into(),
            vec![dc_regress::FileChange {
                path: "cmd/manvi/refresh.go".into(),
                status: dc_regress::ChangeStatus::Modified,
                renamed_from: None,
                ranges: vec![dc_regress::ChangedRange {
                    start_line: 307,
                    end_line: 307,
                    deletion_only: false,
                }],
            }],
            vec![dc_regress::SeedSymbol {
                qualified_name: "cmd/manvi/refresh.go::planIndexRefresh".into(),
                file_path: "cmd/manvi/refresh.go".into(),
                start_line: 300,
                end_line: 350,
                changed_lines: 1,
                deletion_only: false,
            }],
            Vec::new(),
            (0..7)
                .map(|i| dc_regress::ImpactedSymbol {
                    qualified_name: format!("cmd/manvi/caller_{i}.go::caller_{i}"),
                    file_path: format!("cmd/manvi/caller_{i}.go"),
                    distance: 1,
                    confidence: 1.0,
                })
                .collect(),
            Vec::new(),
            Vec::new(),
            vec![
                dc_regress::AffectedTestFile {
                    path: "cmd/manvi/refresh_test.go".into(),
                    distance: 1,
                    reason: None,
                },
                dc_regress::AffectedTestFile {
                    path: "cmd/manvi/cli_test.go".into(),
                    distance: 2,
                    reason: None,
                },
            ],
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn budgeted_report_renders_truncation_warnings_and_incomplete_in_text_and_markdown() {
        let report = sample_report();
        let value = serde_json::to_value(&report).unwrap();
        let fitted_val = devmap_serve::apply_optional_budget("devmap_blast", value, Some(300))
            .expect("budgeting must succeed");
        assert_eq!(fitted_val["truncated"], serde_json::json!(true));
        assert_eq!(fitted_val["complete"], serde_json::json!(false));

        let fitted: dc_regress::BlastReport =
            serde_json::from_value(fitted_val).expect("deserialize fitted BlastReport");
        assert!(fitted.truncated);
        assert!(fitted.result_truncation.is_some());
        assert!(!fitted.complete);

        let text = render_blast_text(&fitted);
        let warn_pos = text
            .find("could not examine everything:")
            .expect("text must render warning header");
        let change_pos = text
            .find("cmd/manvi/refresh.go:307:")
            .expect("text must render change summary");
        assert!(
            warn_pos < change_pos,
            "truncation warning must print before change summary:\n{text}"
        );
        assert!(
            text.contains("response truncated to fit wire budget"),
            "text must explain wire-budget truncation:\n{text}"
        );

        let md = render_blast_markdown(&fitted);
        assert!(
            md.contains("Complete: **no**"),
            "markdown must report Complete: **no**:\n{md}"
        );
        let md_warn_pos = md
            .find("## Could not examine everything")
            .expect("markdown must include Could not examine everything section");
        let md_change_pos = md
            .find("## Change")
            .expect("markdown must include Change section");
        assert!(
            md_warn_pos < md_change_pos,
            "markdown warnings must appear before Change section:\n{md}"
        );
        assert!(
            md.contains("response truncated to fit wire budget"),
            "markdown must describe wire-budget truncation:\n{md}"
        );
    }

    #[test]
    fn paginated_report_renders_omitted_warning_and_incomplete_in_markdown() {
        let mut report = sample_report();
        report.apply_pagination(
            15,
            Some(dc_regress::BlastBandCursor {
                depth: 1,
                after_symbol: Some("cmd/manvi/caller_6.go::caller_6".into()),
                page_limit: Some(50),
                generation_id: Some(4),
            }),
        );
        let md = render_blast_markdown(&report);
        assert!(md.contains("Complete: **no**"), "{md}");
        assert!(md.contains("## Could not examine everything"), "{md}");
        assert!(
            md.contains("band pagination omitted 15 impacted symbol(s)"),
            "{md}"
        );
        assert!(md.contains("Next cursor:"), "{md}");

        let text = render_blast_text(&report);
        assert!(text.contains("could not examine everything:"), "{text}");
        assert!(
            text.contains("band pagination omitted 15 impacted symbol(s)"),
            "{text}"
        );
        assert!(text.contains("next_cursor:"), "{text}");
    }
}
