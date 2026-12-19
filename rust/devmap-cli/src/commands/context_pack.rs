use devmap_query::{
    body_fts_path_for_store, is_context_pack_enabled, ContextPackOptions, ContextPackReport,
    ResolutionAvailability, CONTEXT_PACK_DEFAULT_BUDGET, CONTEXT_PACK_DEFAULT_FOCAL_COUNT,
    CONTEXT_PACK_DEFAULT_HOPS, CONTEXT_PACK_DEFAULT_MAX_NODES, CONTEXT_PACK_DEFAULT_MIN_CONFIDENCE,
    EXP_CONTEXT_PACK_ENV,
};

use crate::cli::Cli;
use crate::output::{emit_unavailable, open_for_read};

#[derive(clap::Args)]
#[group(id = "ContextPack")]
pub(crate) struct Args {
    /// Natural-language question or task description to pack context for.
    pub(crate) query: String,
    /// Approximate token ceiling for the packed response (focal bodies + neighbor skeletons).
    #[arg(short, long, default_value_t = CONTEXT_PACK_DEFAULT_BUDGET)]
    pub(crate) budget: u32,
    /// Maximum k-hop ego-graph depth (1..=3).
    #[arg(long, default_value_t = CONTEXT_PACK_DEFAULT_HOPS)]
    pub(crate) max_hops: u32,
    /// Maximum neighbor nodes considered during ego-graph expansion (1..=256).
    #[arg(long, default_value_t = CONTEXT_PACK_DEFAULT_MAX_NODES)]
    pub(crate) max_nodes: usize,
    /// Maximum focal symbols packed with verbatim bodies (1..=20).
    #[arg(long, default_value_t = CONTEXT_PACK_DEFAULT_FOCAL_COUNT)]
    pub(crate) focal_count: usize,
    /// Minimum call-edge confidence floor. Defaults to the deterministic rung (1.0).
    #[arg(long, default_value_t = CONTEXT_PACK_DEFAULT_MIN_CONFIDENCE)]
    pub(crate) min_confidence: f32,
    /// Restrict packing to files under this repository-relative path prefix (repeatable).
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Restrict packing to files in this language (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    if !is_context_pack_enabled() {
        anyhow::bail!(
            "`devmap context-pack` is experimental and disabled by default; set {EXP_CONTEXT_PACK_ENV}=1 to enable it"
        );
    }

    let scope = devmap_query::SymbolScope::new(&args.paths, &args.languages)?;
    let store = open_for_read(cli)?;
    let engine = store.engine();
    if let Some(db_path) = store.path() {
        let fts_path = body_fts_path_for_store(db_path);
        if !fts_path.is_file() {
            let _ = engine.build_body_fts_index();
        }
    }
    let options = ContextPackOptions {
        token_budget: args.budget,
        max_hops: args.max_hops,
        max_nodes: args.max_nodes,
        focal_count: args.focal_count,
        min_confidence: args.min_confidence,
    };
    let report = engine.context_pack_scoped(&args.query, &options, scope.as_ref())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_context_pack(&report, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_context_pack(report: &ContextPackReport, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        return;
    }
    outln!(
        "Context pack: {} focal symbol{}, {} neighbor skeleton{} ({}/{} tokens, hops<={}, nodes<={}, min_conf={:.2}, csr={}).",
        report.focal.len(),
        if report.focal.len() == 1 { "" } else { "s" },
        report.neighbors.len(),
        if report.neighbors.len() == 1 { "" } else { "s" },
        report.tokens_used,
        report.token_budget,
        report.max_hops,
        report.max_nodes,
        report.min_confidence,
        if report.omissions.csr_used { "yes" } else { "no" },
    );

    if !report.focal.is_empty() {
        outln!("\nFocal symbols:");
        for focal in &report.focal {
            outln!(
                "- {}  ({}:{}-{}, {}, score={:.4}, sources=[{}], tokens={}{})",
                focal.qualified_name,
                focal.file_path,
                focal.line,
                focal.end_line,
                focal.kind,
                focal.score,
                focal.seed_sources.join(","),
                focal.tokens,
                if focal.body_truncated {
                    ", truncated"
                } else {
                    ""
                },
            );
            if !focal.body.is_empty() {
                for line in focal.body.lines() {
                    outln!("    {line}");
                }
            }
        }
    }

    if !report.neighbors.is_empty() {
        outln!("\nNeighbor skeletons:");
        for neighbor in &report.neighbors {
            outln!(
                "- [hop {} {}] {}  ({}:{}-{}, {})",
                neighbor.hop,
                neighbor.relation,
                neighbor.qualified_name,
                neighbor.file_path,
                neighbor.line,
                neighbor.end_line,
                neighbor.kind,
            );
            if let Some(signature) = &neighbor.signature {
                if !signature.is_empty() {
                    outln!("    {signature}");
                }
            }
            if verbose {
                if let Some(docstring) = &neighbor.docstring {
                    if !docstring.is_empty() {
                        outln!("    /// {docstring}");
                    }
                }
            }
        }
    }

    let o = &report.omissions;
    if o.focal_omitted > 0
        || o.low_confidence_edges_dropped > 0
        || o.neighbors_truncated_by_node_cap > 0
        || o.neighbors_omitted_by_hop_cap > 0
        || o.neighbors_truncated_by_budget > 0
        || o.budget_exhausted
        || o.missing_source_files > 0
    {
        outln!(
            "\nOmissions: focal_omitted={}, low_conf_edges_dropped={}, node_cap_dropped={}, hop_cap_omitted={}, budget_dropped={}, budget_exhausted={}, missing_source_files={}",
            o.focal_omitted,
            o.low_confidence_edges_dropped,
            o.neighbors_truncated_by_node_cap,
            o.neighbors_omitted_by_hop_cap,
            o.neighbors_truncated_by_budget,
            o.budget_exhausted,
            o.missing_source_files,
        );
    }
}
