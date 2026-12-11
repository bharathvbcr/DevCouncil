use devmap_query::{ArchitectureFilter, ArchitectureResponse, Budget, MAX_TOKEN_BUDGET};

use crate::cli::Cli;
use crate::output::{emit_truncation, open_for_read, WIDEN_BUDGET};

#[derive(clap::Args)]
#[group(id = "Architecture")]
pub(crate) struct Args {
    /// Filter to subsystems matching this directory area prefix or substring.
    #[arg(long)]
    pub(crate) subsystem: Option<String>,
    /// Filter to one inferred architectural layer (e.g. api, domain, data).
    #[arg(long)]
    pub(crate) layer: Option<String>,
    /// Token budget for the architectural response.
    #[arg(short, long, default_value_t = Budget::ARCHITECTURE, value_parser = clap::value_parser!(u32).range(1..=MAX_TOKEN_BUDGET as i64))]
    pub(crate) budget: u32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let filter = ArchitectureFilter {
        subsystem: args.subsystem.clone(),
        layer: args.layer.clone(),
        budget: args.budget,
    };
    let store = open_for_read(cli)?;
    let payload = store.engine().architecture(&filter)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&payload)?)?;
    } else {
        emit_architecture(&payload);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_architecture(resp: &ArchitectureResponse) {
    if resp.subsystems.is_empty() {
        outln!("(no subsystems matched)");
    } else {
        let mut by_layer: std::collections::BTreeMap<(usize, &str), Vec<_>> =
            std::collections::BTreeMap::new();
        for sub in &resp.subsystems {
            by_layer
                .entry((devmap_query::layer_rank(&sub.layer), sub.layer.as_str()))
                .or_default()
                .push(sub);
        }
        for ((_, layer), subs) in by_layer {
            outln!("[{layer}]");
            for sub in subs {
                let langs = if sub.languages.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", sub.languages.join(", "))
                };
                outln!(
                    "  {}/ ({} file{}){langs}",
                    sub.area,
                    sub.file_count,
                    if sub.file_count == 1 { "" } else { "s" }
                );
                if !sub.entry_points.is_empty() {
                    outln!("    entry_points: {}", sub.entry_points.join(", "));
                }
                if !sub.neighbors.is_empty() {
                    outln!("    neighbors: {}", sub.neighbors.join(", "));
                }
            }
        }
    }

    if !resp.cross_subsystem_edges.is_empty() {
        outln!("cross-subsystem edges:");
        for edge in &resp.cross_subsystem_edges {
            outln!("  {} -> {} ({})", edge.from, edge.to, edge.edge_count);
        }
    }

    if let Some(note) = &resp.note {
        outln!("note: {note}");
    }

    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
}
