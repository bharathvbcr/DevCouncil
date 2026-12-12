use devmap_query::{AccessDirection, AccessMode, AccessQuery, ResolutionAvailability, Response};
use devmap_resolve::model::ResolvedEdge;

use crate::cli::Cli;
use crate::output::{emit_truncation, emit_unavailable, open_for_read, WIDEN_BUDGET};

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol or function name (e.g. `file::symbol` or `symbol`).
    pub(crate) target: String,
    /// Query direction: `targets`, `accessors`, or `both`.
    #[arg(long, default_value = "both")]
    pub(crate) direction: String,
    /// Optional access-mode filter (`read`, `write`, `read_write`, `unrecorded`),
    /// comma-separated or repeated.
    #[arg(long = "mode", value_delimiter = ',')]
    pub(crate) modes: Vec<String>,
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Keep only edges at or above a named rung on the resolution ladder:
    /// `deterministic`, `high`, or `speculative`.
    #[arg(long)]
    pub(crate) min_rung: Option<String>,
}

fn emit_access_section(label: &str, resp: &Response<ResolvedEdge>, verbose: bool) {
    outln!("{label}:");
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        return;
    }
    for edge in &resp.items {
        let mode = edge.access_mode.unwrap_or(AccessMode::Unrecorded).label();
        if verbose {
            outln!(
                "  [{mode}] {} ({}) -> {} ({})  conf={:.2}",
                edge.source_symbol,
                edge.source_file,
                edge.target_symbol,
                edge.target_file,
                edge.confidence.0
            );
        } else {
            outln!(
                "  [{mode}] {} -> {}  ({:.2})",
                edge.source_symbol,
                edge.target_symbol,
                edge.confidence.0
            );
        }
    }
    if let Some(accounting) = &resp.access_accounting {
        outln!(
            "  accounting: read={} write={} read_write={} unrecorded={} filtered_out={} sites_omitted={} truncated={}",
            accounting.read,
            accounting.write,
            accounting.read_write,
            accounting.unrecorded,
            accounting.filtered_out,
            accounting.sites_omitted,
            accounting.truncated
        );
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = &resp.walk_incomplete {
        outln!("warning: {reason}");
    }
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let direction = AccessDirection::parse(&args.direction).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown --direction {:?}; expected one of: targets, accessors, both",
            args.direction
        )
    })?;
    let parsed_modes = if args.modes.is_empty() {
        None
    } else {
        let mut out = Vec::with_capacity(args.modes.len());
        for raw in &args.modes {
            let mode = AccessMode::parse(raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown --mode {:?}; expected one of: read, write, read_write, unrecorded",
                    raw
                )
            })?;
            out.push(mode);
        }
        Some(out)
    };

    let store = open_for_read(cli)?;
    let engine = store.engine();
    let resp = engine.accesses(AccessQuery {
        target: args.target.clone(),
        direction,
        modes: parsed_modes,
        token_budget: args.budget,
        min_confidence: args.min_confidence,
        min_rung: args.min_rung.as_deref().and_then(devmap_query::Rung::parse),
    })?;

    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&resp)?)?;
    } else {
        if let Some(targets) = &resp.targets {
            emit_access_section("targets", targets, cli.verbose);
        }
        if let Some(accessors) = &resp.accessors {
            emit_access_section("accessors", accessors, cli.verbose);
        }
        store.warn_incomplete()?;
    }
    Ok(())
}
