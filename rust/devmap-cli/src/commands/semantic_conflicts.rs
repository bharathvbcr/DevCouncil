use anyhow::bail;
use devmap_query::SemanticConflictsReport;

use crate::cli::Cli;
use crate::output::{open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "SemanticConflicts")]
pub(crate) struct Args {
    /// First git branch/revision name or worktree directory path.
    pub(crate) target_a: String,
    /// Second git branch/revision name or worktree directory path.
    pub(crate) target_b: String,
    /// Optional base commit or ref to diff against (defaults to the indexed generation's HEAD SHA).
    #[arg(long, value_name = "REF")]
    pub(crate) base_ref: Option<String>,
    /// Maximum symbol diagnostic entries returned per category (1..=128).
    #[arg(long, default_value_t = devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT)]
    pub(crate) limit: usize,
    /// Exit non-zero if any semantic conflicts are detected.
    #[arg(long)]
    pub(crate) strict: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let read_store = open_for_read(cli)?;
    let (root, store) = match &read_store {
        ReadStore::Plain(store) => {
            let root = std::path::absolute(cli.root_hint())
                .unwrap_or_else(|_| cli.root_hint().to_path_buf());
            (root, store.as_ref())
        }
        ReadStore::Stacked(stacked) => {
            (stacked.worktree_root().to_path_buf(), stacked.base_store())
        }
    };

    let report = devmap_query::query_semantic_conflicts(
        &root,
        store,
        &args.target_a,
        &args.target_b,
        args.base_ref.as_deref(),
        args.limit,
    )?;

    if cli.json {
        read_store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_semantic_conflicts(&report);
        read_store.warn_incomplete()?;
    }

    if args.strict && report.has_conflicts {
        let msg = format!(
            "semantic-conflicts failed: {} direct overlap(s), {} 1-hop caller/callee link(s)",
            report.direct_dirty_node_overlap, report.caller_callee_linked_nodes
        );
        if cli.json {
            // `emit_answer` already wrote the structured JSON object to stdout;
            // report the gate failure on stderr and exit 1 directly so `main`
            // does not append a second JSON object to stdout.
            crate::diagnostic(format_args!("Error: {msg}"));
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    Ok(())
}

fn emit_semantic_conflicts(report: &SemanticConflictsReport) {
    let status = if report.has_conflicts {
        "CONFLICTS"
    } else {
        "CLEAN"
    };
    let gen_label = report
        .csr_generation
        .map(|g| format!("gen {g}"))
        .unwrap_or_else(|| "no CSR".to_string());
    outln!(
        "semantic-conflicts ({status}, {gen_label}): {} vs {} — {} direct overlap(s), {} 1-hop link(s)",
        report.target_a,
        report.target_b,
        report.direct_dirty_node_overlap,
        report.caller_callee_linked_nodes
    );

    if let Some(base) = &report.base_head_sha {
        outln!("  base: {base}");
    }
    if let Some(reason) = &report.degraded_reason {
        outln!("  degraded: {reason}");
    }
    if !report.direct_symbols.is_empty() {
        outln!("Direct overlaps:");
        for sym in &report.direct_symbols {
            if sym.file_path.is_empty() || sym.qualified_name == sym.file_path {
                outln!("  - {}", sym.qualified_name);
            } else {
                outln!("  - {} ({})", sym.qualified_name, sym.file_path);
            }
        }
    }
    if !report.caller_callee_links.is_empty() {
        outln!("1-hop caller/callee links:");
        for link in &report.caller_callee_links {
            outln!(
                "  - {} ({}) -> {} ({})",
                link.caller_symbol,
                link.caller_file,
                link.callee_symbol,
                link.callee_file
            );
        }
    }
    if report.diagnostics_truncated || report.truncated {
        outln!("  note: results truncated by limit or delta file cap");
    }
}
