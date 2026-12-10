use std::io::Write;
use std::path::PathBuf;

use devmap_query::{resolved_edge_from_stored, FreshnessInfo, StampedFreshness};
use devmap_store::Store;

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::output::{emit_json, open_for_read};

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
    let gen_id = store
        .latest_generation_id()?
        .ok_or_else(|| anyhow::anyhow!("no committed generation: run `devmap build` first"))?;

    let to_stdout = out.as_deref() == Some(std::path::Path::new("-"));
    let destination = out
        .clone()
        .filter(|_| !to_stdout)
        .unwrap_or_else(|| devmap_extract::paths::state_dir(path).join("graph.graphml"));
    let (report, bytes) = if to_stdout {
        let stdout = std::io::stdout();
        let mut writer = std::io::BufWriter::new(stdout.lock());
        match devmap_query::export::export_graphml_from_store(&store, &mut writer) {
            Ok((report, bytes)) => {
                if let Err(err) = writer.flush() {
                    crate::stdout_failed(&err);
                }
                (report, bytes)
            }
            Err(err) => {
                if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                    crate::stdout_failed(io_err);
                }
                return Err(err);
            }
        }
    } else {
        let mut buf = Vec::new();
        let (report, bytes) = devmap_query::export::export_graphml_from_store(&store, &mut buf)?;
        devmap_query::write_atomic(&destination, &buf)?;
        (report, bytes)
    };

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
                "bytes": bytes,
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

/// The graph model, read from the store, for a surface that only wants to look.
///
/// One owner for `html` and `cypher`: both project the same value the artifact
/// writer builds, so a picture and a query cannot describe different
/// generations — and neither pays to parse a 20 MB `code_graph.json` back off
/// disk to answer.
///
/// The freshness stamps are the store's own and are deliberately not computed
/// here. These surfaces describe the generation, not the working tree, and
/// digesting the tree would make rendering a picture cost a full rehash.
pub(crate) fn graph_value_for_read(
    store: &Store,
    db: &std::path::Path,
) -> anyhow::Result<serde_json::Value> {
    let gen_id = store
        .latest_generation_id()?
        .ok_or_else(|| anyhow::anyhow!("no committed generation: run `devmap build` first"))?;
    let extractions = store.latest_extractions()?;
    let analysis = store
        .latest_analysis()?
        .ok_or_else(|| anyhow::anyhow!("no committed generation: run `devmap build` first"))?;
    let edges = store
        .latest_edges(0.0)?
        .into_iter()
        .map(resolved_edge_from_stored)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let freshness = FreshnessInfo {
        head_sha: store
            .latest_generation_head()?
            .unwrap_or_else(|| devmap_store::UNAVAILABLE_HEAD.to_string()),
        generation_id: gen_id,
        pending_count: store.status(&db.display().to_string())?.pending_count,
        stamped: StampedFreshness::default(),
    };
    let repo_root = store.latest_repo_root()?;
    devmap_query::build_code_graph_value(
        &extractions,
        &analysis,
        &edges,
        &freshness,
        repo_root.as_deref(),
    )
}
