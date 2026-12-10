use std::path::PathBuf;

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::output::{emit_json, open_for_read};
use crate::write_stdout;

#[derive(clap::Args)]
#[group(id = "Export")]
pub(crate) struct Args {
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    /// Where to write. Defaults to `<state dir>/graph.graphml`; `-` is stdout.
    #[arg(short, long)]
    pub(crate) out: Option<PathBuf>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { path, out } = args;
    if cli.json && out.as_deref() == Some(std::path::Path::new("-")) {
        anyhow::bail!("--json cannot be combined with --out -: choose a JSON receipt with an output file, or raw GraphML on stdout");
    }
    let store = open_for_read(cli)?.require_plain()?;
    let graph = devmap_query::graph_core_for_store(&store)?;
    let gen_id = store.latest_generation_id()?.unwrap_or(0);
    let (xml, report) = devmap_query::export::export_graphml(&graph);

    let to_stdout = out.as_deref() == Some(std::path::Path::new("-"));
    let destination = out
        .clone()
        .filter(|_| !to_stdout)
        .unwrap_or_else(|| devmap_extract::paths::state_dir(path).join("graph.graphml"));
    if to_stdout {
        write_stdout(format_args!("{xml}"));
    } else {
        devmap_query::write_atomic(&destination, xml.as_bytes())?;
    }

    if cli.json {
        emit_json(
            cli,
            &serde_json::json!({
                "output": if to_stdout { serde_json::Value::Null }
                          else { serde_json::json!(destination) },
                "generation_id": gen_id,
                "nodes": report.nodes,
                "edges": report.edges,
                // GraphML cannot express an edge to an undeclared node,
                // and a symbol name can hold bytes XML forbids. Both are
                // repairs, and a repair nobody is told about is a
                // difference between the graph and its export.
                "edges_dangling": report.edges_dangling,
                "characters_replaced": report.characters_replaced,
                // Repaired ids can coincide; GraphML cannot declare one id
                // twice, so those nodes are written as `<id>~<n>`.
                "id_collisions": report.id_collisions,
                "duplicate_nodes": report.duplicate_nodes,
                "bytes": xml.len(),
            }),
        )?;
    } else if !to_stdout {
        outln!("Wrote {}", destination.display());
        outln!("  {} nodes, {} edges", report.nodes, report.edges);
        if report.edges_dangling > 0 {
            outln!(
                "  {} edge(s) omitted: an endpoint is not a declared node \
(GraphML cannot express one)",
                report.edges_dangling
            );
        }
        if report.characters_replaced > 0 {
            outln!(
                "  {} character(s) replaced with U+FFFD: XML 1.0 cannot \
represent them",
                report.characters_replaced
            );
        }
        if report.id_collisions > 0 {
            outln!(
                "  {} node id(s) renamed to <id>~<n>: after replacement they \
matched another node's id",
                report.id_collisions
            );
        }
        if report.duplicate_nodes > 0 {
            outln!(
                "  {} node(s) omitted: the same id was declared earlier",
                report.duplicate_nodes
            );
        }
    }
    Ok(())
}
