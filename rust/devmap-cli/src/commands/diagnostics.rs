use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_completeness_footer, emit_truncation, emit_unavailable, emit_walk_incomplete,
    open_for_read, ReadStore, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Diagnostics")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = devmap_query::Budget::DIAGNOSTICS)]
    pub(crate) budget: u32,
    /// Scope findings to one or more repository-relative files or directories.
    /// May be repeated. When omitted, reports generation-wide diagnostics.
    #[arg(long = "path")]
    pub(crate) paths: Vec<String>,
    /// Skip git-log churn computation (hotspots_computed will be false).
    #[arg(long, default_value_t = false)]
    pub(crate) no_churn: bool,
    /// Scope dead/clone diagnostics to changes since this git revision (e.g. origin/main, HEAD~1).
    #[arg(long, value_name = "REV")]
    pub(crate) since: Option<String>,
    /// Diff HEAD dead symbols and clone groups against the persisted generation for `--since`.
    #[arg(long, default_value_t = false)]
    pub(crate) delta: bool,
    /// Dead-code results in this language, as the index labels it (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Dead symbols of this kind (repeatable). Case is ignored.
    #[arg(long = "kind", value_name = "KIND")]
    pub(crate) kinds: Vec<String>,
    /// Minimum confidence in [0, 1] for dead-symbol rows.
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Report only one clone kind. All kinds are reported by default.
    #[arg(long, value_parser = ["exact", "structural", "near"])]
    pub(crate) clone_kind: Option<String>,
    /// Drop clone groups whose smallest body is under this many parse nodes.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_nodes: u32,
    /// Include test files and test fixtures in clone detection.
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,
    /// Keep only clone groups whose members span at least two distinct files.
    #[arg(long, default_value_t = false)]
    pub(crate) cross_file_only: bool,
    /// Minimum AST shingle Jaccard similarity in (0.0, 1.0] for `near` clones.
    #[arg(long, default_value_t = devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)]
    pub(crate) min_similarity: f32,
    /// Clone granularity: whole symbols, sub-function AST blocks, or both.
    #[arg(long, value_parser = ["symbols", "blocks", "all"], default_value = "symbols")]
    pub(crate) granularity: String,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let clone_kind = args
        .clone_kind
        .as_deref()
        .and_then(devmap_query::parse_clone_kind);
    let granularity = devmap_query::parse_clone_granularity(&args.granularity)
        .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
    let options = devmap_query::DiagnosticsOptions {
        paths: &args.paths,
        include_churn: !args.no_churn,
        since: args.since.as_deref(),
        delta: args.delta,
        languages: &args.languages,
        kinds: &args.kinds,
        min_confidence: args.min_confidence,
        clone_kind,
        min_nodes: args.min_nodes,
        include_tests: args.include_tests,
        cross_file_only: args.cross_file_only,
        min_similarity: args.min_similarity,
        granularity,
    };
    let report = store
        .engine()
        .diagnostics_with_options(args.budget, &options)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_diagnostics(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_diagnostics(
    report: &devmap_query::DiagnosticsReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    if let Some(gen_id) = report.generation_id {
        outln!(
            "diagnostics (schema v{}, generation {}):",
            report.schema_version,
            gen_id
        );
    }
    if !report.scoped_paths.is_empty() {
        outln!("scope: {}", report.scoped_paths.join(", "));
    }
    if let Some(basis) = report.delta_basis.as_ref() {
        let mode = match basis.mode {
            devmap_query::DeltaMode::Touched => "touched",
            devmap_query::DeltaMode::Delta => "delta",
        };
        let base_sha = basis.base_sha.as_deref().unwrap_or("unresolved");
        outln!(
            "delta basis: since={} mode={} base_sha={} base_gen={:?} head_gen={:?}",
            basis.since,
            mode,
            base_sha,
            basis.base_generation_id,
            basis.head_generation_id
        );
        if let Some(reason) = basis.delta_incomplete.as_deref() {
            outln!("delta incomplete: {reason}");
        }
    }

    // Dead symbols + clusters
    outln!(
        "\ndead symbols: {} shown (total {}, hidden {})",
        report.dead.shown,
        report.dead.total,
        report.dead.hidden
    );
    for row in &report.dead.items {
        let tag = match row.delta_status {
            Some(devmap_analyze::DeltaStatus::New) => "[new] ",
            Some(devmap_analyze::DeltaStatus::Expanded) => "[expanded] ",
            None => "",
        };
        outln!(
            "  {tag}{:.2}  {}::{}",
            row.confidence,
            row.file_path,
            row.symbol_name
        );
    }
    emit_truncation(
        report.dead.shown,
        report.dead.hidden,
        report.dead.total,
        report.dead.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = report.dead.walk_incomplete.as_ref() {
        emit_walk_incomplete(reason, verbose);
    }
    if let Some(reason) = report.dead.dead_clusters_incomplete.as_ref() {
        outln!("abandoned cycles: incomplete — {reason}");
    } else if let Some(clusters) = report.dead.dead_clusters.as_ref() {
        outln!(
            "abandoned cycles: {} component(s){}",
            clusters.len(),
            if report.dead.dead_clusters_truncated > 0 {
                format!(" (+{} truncated)", report.dead.dead_clusters_truncated)
            } else {
                String::new()
            }
        );
    }

    // Unwired candidates
    for line in unwired_section_lines(&report.unwired) {
        outln!("{line}");
    }
    if report.unwired.truncated {
        let shown_u32 = u32::try_from(
            report
                .unwired
                .shown
                .max(report.unwired.candidates.len())
                .max(report.unwired.paths.len()),
        )
        .unwrap_or(u32::MAX);
        let total_u32 = u32::try_from(report.unwired.total).unwrap_or(u32::MAX);
        let hidden_u32 = total_u32.saturating_sub(shown_u32);
        emit_truncation(shown_u32, hidden_u32, total_u32, true, None);
    }
    if let Some(reason) = report.unwired.incomplete_reason.as_ref() {
        outln!("unwired incomplete: {reason}");
    }

    // Clones
    outln!(
        "\nclones: {} group(s) shown ({} signed, {} unsigned)",
        report.clones.groups.items.len(),
        report.clones.signed_symbols,
        report.clones.unsigned_symbols
    );
    for group in &report.clones.groups.items {
        outln!("{}", clone_group_line(group));
    }

    // Graph intel
    let gi = &report.graph_intel;
    outln!(
        "\ngraph intel: {} god node(s), {} circular import(s), {} hotspot(s) (hotspots_computed={})",
        gi.god_nodes.len(),
        gi.circular_imports.len(),
        gi.hotspots.len(),
        gi.hotspots_computed
    );
    if !gi.hotspots_computed && !gi.hotspots_unavailable_reason.is_empty() {
        outln!("  hotspots unavailable: {}", gi.hotspots_unavailable_reason);
    }
    if let Some(reason) = gi.incomplete_reason.as_ref() {
        outln!("  graph intel incomplete: {reason}");
    }
    emit_completeness_footer(report, Some(store), verbose)
}

fn unwired_section_lines(unwired: &devmap_query::UnwiredReport) -> Vec<String> {
    let shown = if !unwired.candidates.is_empty() {
        unwired.candidates.len()
    } else {
        unwired.paths.len()
    };
    let generation_total = unwired.generation_total.unwrap_or(unwired.total);
    let mut lines = vec![format!(
        "\nunwired candidates: {shown} in scope (generation total {generation_total})",
    )];
    if !unwired.candidates.is_empty() {
        for cand in &unwired.candidates {
            lines.push(format!(
                "  {}  (confidence: {:.2}, reason: {})",
                cand.path,
                cand.confidence,
                cand.reason.as_str()
            ));
        }
    } else {
        for path in &unwired.paths {
            lines.push(format!("  {path}"));
        }
    }
    lines
}

fn clone_group_line(group: &devmap_analyze::CloneGroup) -> String {
    let kind = match group.kind {
        devmap_analyze::CloneKind::Exact => "exact",
        devmap_analyze::CloneKind::Structural => "structural",
        devmap_analyze::CloneKind::Near => "near",
    };
    let tag = match group.delta_status {
        Some(devmap_analyze::DeltaStatus::New) => "[new] ",
        Some(devmap_analyze::DeltaStatus::Expanded) => "[expanded] ",
        None => "",
    };
    if let Some(sim) = group.similarity {
        format!(
            "  {tag}{kind}  {} members  {} nodes  {:.0}% sim  conf {:.2}  #{:016x}",
            group.members.len(),
            group.min_nodes,
            sim * 100.0,
            group.confidence,
            group.signature
        )
    } else {
        format!(
            "  {tag}{kind}  {} members  {} nodes  conf {:.2}  #{:016x}",
            group.members.len(),
            group.min_nodes,
            group.confidence,
            group.signature
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwired_section_lines_render_confidence_and_reason() {
        let report = devmap_query::UnwiredReport {
            paths: vec!["src/orphan.py".to_string()],
            candidates: vec![devmap_analyze::UnwiredCandidate {
                path: "src/orphan.py".to_string(),
                confidence: 0.90,
                reason: devmap_analyze::UnwiredReason::DirectZeroInbound,
            }],
            shown: 1,
            total: 3,
            truncated: true,
            ..Default::default()
        };
        let rendered = unwired_section_lines(&report).join("\n");
        assert!(
            rendered.contains("src/orphan.py")
                && rendered.contains("confidence: 0.90")
                && rendered.contains("reason: direct_zero_inbound"),
            "expected confidence and reason in unwired text output: {rendered}"
        );
    }

    #[test]
    fn unwired_section_lines_render_in_scope_count_and_generation_total() {
        let scoped = devmap_query::UnwiredReport {
            paths: vec!["pkg_a/orphan.py".to_string()],
            candidates: vec![devmap_analyze::UnwiredCandidate {
                path: "pkg_a/orphan.py".to_string(),
                confidence: 0.90,
                reason: devmap_analyze::UnwiredReason::DirectZeroInbound,
            }],
            shown: 1,
            total: 1,
            generation_total: Some(7),
            truncated: false,
            ..Default::default()
        };
        let rendered = unwired_section_lines(&scoped).join("\n");
        assert!(
            rendered.contains("unwired candidates: 1 in scope (generation total 7)"),
            "expected in-scope count and generation_total in unwired text output: {rendered}"
        );

        let legacy = devmap_query::UnwiredReport {
            paths: vec!["pkg_a/orphan.py".to_string()],
            shown: 1,
            total: 4,
            generation_total: None,
            truncated: false,
            ..Default::default()
        };
        let legacy_rendered = unwired_section_lines(&legacy).join("\n");
        assert!(
            legacy_rendered.contains("unwired candidates: 1 in scope (generation total 4)"),
            "expected fallback to total when generation_total is None: {legacy_rendered}"
        );
    }

    #[test]
    fn clone_group_line_renders_confidence_and_similarity() {
        let near = devmap_analyze::CloneGroup {
            kind: devmap_analyze::CloneKind::Near,
            signature: 0xdeadbeef,
            min_nodes: 64,
            repo_count: 0,
            members: Vec::new(),
            members_omitted: 0,
            similarity: Some(0.87),
            confidence: 0.6612,
            is_block: false,
            delta_status: None,
        };
        let near_line = clone_group_line(&near);
        assert!(
            near_line.contains("87% sim") && near_line.contains("conf 0.66"),
            "expected similarity and confidence on near clone line: {near_line}"
        );

        let structural = devmap_analyze::CloneGroup {
            kind: devmap_analyze::CloneKind::Structural,
            signature: 0x1234,
            min_nodes: 40,
            repo_count: 0,
            members: Vec::new(),
            members_omitted: 0,
            similarity: None,
            confidence: 0.765,
            is_block: false,
            delta_status: Some(devmap_analyze::DeltaStatus::New),
        };
        let structural_line = clone_group_line(&structural);
        assert!(
            structural_line.contains("[new] structural")
                && structural_line.contains("conf 0.76")
                && !structural_line.contains("% sim"),
            "expected confidence without sim on structural clone line: {structural_line}"
        );
    }
}
