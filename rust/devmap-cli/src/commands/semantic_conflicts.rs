//! `devmap semantic-conflicts`: compare two git branches/revisions or worktree
//! directories for hunk-scoped direct overlaps, path-level add/add collisions,
//! and 1-hop caller/callee conflicts.

use crate::cli::Cli;
use crate::output::{emit_text_footer, open_for_read, ReadStore, TextFooter};

/// Sentinel error carrying a structured non-zero exit code (`1` for conflicts,
/// `2` for degraded) after the report has already been emitted to stdout.
#[derive(Debug)]
pub(crate) struct SemanticConflictsExit(pub(crate) u8);

impl std::fmt::Display for SemanticConflictsExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            1 => write!(f, "semantic conflicts detected"),
            2 => write!(f, "semantic conflict check degraded"),
            code => write!(f, "semantic-conflicts exited with code {code}"),
        }
    }
}

impl std::error::Error for SemanticConflictsExit {}

#[derive(clap::Args)]
#[group(id = "SemanticConflicts")]
pub(crate) struct Args {
    /// First git branch/revision name or worktree directory path.
    pub(crate) target_a: String,
    /// Second git branch/revision name or worktree directory path.
    pub(crate) target_b: String,
    /// Optional base commit or ref to compute merge-bases against (defaults to
    /// the indexed generation's HEAD SHA).
    #[arg(long)]
    pub(crate) base_ref: Option<String>,
    /// Maximum symbol diagnostic entries returned per category.
    #[arg(long, default_value_t = devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT)]
    pub(crate) limit: usize,
    /// Exit 0 instead of 2 when the conflict check is degraded (e.g. missing
    /// CSR sidecar or unresolved base ref).
    #[arg(long, default_value_t = false)]
    pub(crate) allow_degraded: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let opened = open_for_read(cli)?;
    let (store, stacked) = match &opened {
        ReadStore::Plain(s) => (s.as_ref(), None),
        ReadStore::Stacked(st) => (st.base_store(), Some(st.as_ref())),
    };
    let root = opened.repo_root(&cli.root_hint())?;
    let engine = devmap_query::StoreQueryEngine::new(store).with_stacked(stacked);
    let report = engine.semantic_conflicts(
        &root,
        &args.target_a,
        &args.target_b,
        args.base_ref.as_deref(),
        args.limit,
    )?;

    if cli.json {
        opened.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_human(&report);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&opened)),
            cli.verbose,
        )?;
    }

    match report.status.as_str() {
        "clean" => Ok(()),
        "conflicts" => Err(SemanticConflictsExit(1).into()),
        "degraded" => {
            if args.allow_degraded {
                Ok(())
            } else {
                Err(SemanticConflictsExit(2).into())
            }
        }
        _ => Err(SemanticConflictsExit(2).into()),
    }
}

fn emit_human(report: &devmap_query::SemanticConflictsReport) {
    outln!(
        "semantic-conflicts ({} vs {}): status={} verified={}",
        report.target_a,
        report.target_b,
        report.status,
        report.verified,
    );
    if let Some(reason) = &report.degraded_reason {
        outln!("  degraded: {reason}");
    }
    if let Some(note) = &report.diagnostic_note {
        outln!("  note: {note}");
    }
    if report.direct_dirty_node_overlap > 0 || report.caller_callee_linked_nodes > 0 {
        outln!(
            "  direct_overlap={} caller_callee_links={}",
            report.direct_dirty_node_overlap,
            report.caller_callee_linked_nodes,
        );
    }
    for sym in &report.direct_symbols {
        outln!("  [DIRECT] {} ({})", sym.qualified_name, sym.file_path);
    }
    for link in &report.caller_callee_links {
        outln!(
            "  [1-HOP] {} ({}) -> {} ({})",
            link.caller_symbol,
            link.caller_file,
            link.callee_symbol,
            link.callee_file,
        );
    }
}
