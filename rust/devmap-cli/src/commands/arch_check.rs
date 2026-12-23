use anyhow::bail;
use devmap_query::{ArchCheckOptions, ArchCheckReport, SubsystemGranularity};

use crate::cli::Cli;
use crate::output::{emit_completeness_footer, emit_unavailable, open_for_read};

#[derive(clap::Args)]
#[group(id = "ArchCheck")]
pub(crate) struct Args {
    /// Path to a boundaries TOML config file. Defaults to
    /// `.devcouncil/boundaries.toml` under the repository root when present.
    #[arg(long, value_name = "PATH")]
    pub(crate) config: Option<String>,
    /// Subsystem grouping granularity (`package`, `directory`, or `layer`).
    /// Defaults to the config's `defaults.granularity` or `package`.
    #[arg(long, value_name = "MODE")]
    pub(crate) granularity: Option<SubsystemGranularity>,
    /// Minimum edge confidence (`0.0..=1.0`) for subsystem cycle and boundary
    /// checks. Defaults to the config's `defaults.min_confidence` or `0.9`.
    #[arg(long)]
    pub(crate) min_confidence: Option<f32>,
    /// Baseline generation ID to diff against using `edge_rows` validity ranges.
    #[arg(long, value_name = "GEN")]
    pub(crate) since: Option<u32>,
    /// Maximum number of subsystem cycles and boundary violations to return
    /// in each list. Exact totals and `--strict` pass/fail verdicts are preserved.
    #[arg(long)]
    pub(crate) limit: Option<usize>,
    /// Exit non-zero if any boundary violation is found, a configured cycle
    /// budget (`max_cycles`) is exceeded, the index is unbuilt, or a requested
    /// `--since` baseline generation is unavailable.
    #[arg(long)]
    pub(crate) strict: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let report = store.engine().arch_check(&ArchCheckOptions {
        config_path: args.config.clone(),
        min_confidence: args.min_confidence,
        since_generation: args.since,
        granularity: args.granularity,
        limit: args.limit,
    })?;

    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_arch_check(&report);
        emit_completeness_footer(&report, Some(&store), cli.verbose)?;
    }

    let diff_unavailable = report.diff.as_ref().is_some_and(|d| !d.available);
    if args.strict && (!report.available || !report.passed || diff_unavailable) {
        let msg = if !report.available {
            format!(
                "arch-check failed: index unavailable — {}",
                report
                    .note
                    .as_deref()
                    .unwrap_or("no generation is persisted")
            )
        } else if let Some(diff) = report.diff.as_ref().filter(|d| !d.available) {
            let reason = diff
                .unavailable_reason
                .as_deref()
                .unwrap_or("requested baseline generation is not retained");
            if report.boundary_violations_total > 0 || report.budget_exceeded {
                format!(
                    "arch-check failed: --since baseline unavailable ({reason}); {} boundary violation(s), {} subsystem cycle(s){}",
                    report.boundary_violations_total,
                    report.subsystem_cycles_total,
                    report
                        .max_cycles
                        .map(|cap| format!(" (max_cycles={cap})"))
                        .unwrap_or_default(),
                )
            } else {
                format!("arch-check failed: --since baseline unavailable — {reason}")
            }
        } else {
            format!(
                "arch-check failed: {} boundary violation(s), {} subsystem cycle(s){}",
                report.boundary_violations_total,
                report.subsystem_cycles_total,
                report
                    .max_cycles
                    .map(|cap| format!(" (max_cycles={cap})"))
                    .unwrap_or_default(),
            )
        };
        if cli.json {
            // `emit_answer` already wrote the structured JSON object to stdout;
            // write the gate failure synchronously to stderr and exit 1
            // directly so `main` does not append a second JSON object to
            // stdout (and the async progress worker cannot be cut off by
            // `process::exit`).
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    Ok(())
}

fn emit_arch_check(report: &ArchCheckReport) {
    if !report.available {
        emit_unavailable(report.note.as_deref().unwrap_or("no generation"));
        return;
    }

    let status = if report.passed { "passed" } else { "failed" };
    outln!(
        "arch-check (gen {}, granularity={}, {}): {} subsystem(s), {} cross-subsystem edge(s) across {} pair(s), {} cycle(s), {} boundary violation(s)",
        report.generation_id.unwrap_or(0),
        report.granularity,
        status,
        report.subsystems_analyzed,
        report.cross_subsystem_edges_total,
        report.cross_subsystem_pairs,
        report.subsystem_cycles_total,
        report.boundary_violations_total
    );

    if let Some(cfg) = &report.config_path {
        outln!("  config: {cfg}");
    }

    if !report.subsystem_cycles.is_empty() {
        outln!("Subsystem cycles:");
        for (idx, cycle) in report.subsystem_cycles.iter().enumerate() {
            outln!(
                "  {}. [{} subsystems, {} edge(s)] {}",
                idx + 1,
                cycle.length,
                cycle.edge_count,
                cycle.subsystems.join(" <-> ")
            );
            for edge in cycle.edges.iter().take(5) {
                outln!(
                    "     - ({}) {} -> {} [{} -> {}]",
                    edge.edge_kind,
                    edge.source_subsystem,
                    edge.target_subsystem,
                    edge.source_symbol,
                    edge.target_symbol
                );
            }
            if cycle.edge_count > 5 {
                outln!("     ... ({} more edge(s))", cycle.edge_count - 5);
            }
        }
        if report.subsystem_cycles_total > report.subsystem_cycles.len() {
            outln!(
                "  ... ({} more cycle(s) omitted by --limit; {} of {} shown)",
                report.subsystem_cycles_total - report.subsystem_cycles.len(),
                report.subsystem_cycles.len(),
                report.subsystem_cycles_total
            );
        }
    }

    if !report.boundary_violations.is_empty() {
        outln!("Boundary violations:");
        for violation in &report.boundary_violations {
            let reason = violation
                .reason
                .as_deref()
                .map(|r| format!(" — {r}"))
                .unwrap_or_default();
            outln!(
                "  [{}] ({}) {} -> {} [{} -> {}]{}",
                violation.action,
                violation.edge.edge_kind,
                violation.edge.source_subsystem,
                violation.edge.target_subsystem,
                violation.edge.source_symbol,
                violation.edge.target_symbol,
                reason
            );
        }
        if report.boundary_violations_total > report.boundary_violations.len() {
            outln!(
                "  ... ({} more boundary violation(s) omitted by --limit; {} of {} shown)",
                report.boundary_violations_total - report.boundary_violations.len(),
                report.boundary_violations.len(),
                report.boundary_violations_total
            );
        }
    }

    if let Some(diff) = &report.diff {
        if !diff.available {
            outln!(
                "Diff (gen {} -> gen {}): unavailable — {}",
                diff.baseline_generation,
                diff.current_generation,
                diff.unavailable_reason.as_deref().unwrap_or("unknown")
            );
        } else {
            outln!(
                "Diff (gen {} -> gen {}): +{} new cycle(s), -{} resolved cycle(s), +{} new violation(s), -{} resolved violation(s), +{} / -{} cross-subsystem edge(s)",
                diff.baseline_generation,
                diff.current_generation,
                diff.diff.new_cycles.len(),
                diff.diff.resolved_cycles.len(),
                diff.diff.new_violations.len(),
                diff.diff.resolved_violations.len(),
                diff.diff.added_cross_subsystem_edges_total,
                diff.diff.removed_cross_subsystem_edges_total
            );
        }
    }
}
