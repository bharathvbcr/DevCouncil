use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_source_freshness, emit_truncation, emit_unavailable, emit_walk_incomplete, open_for_read,
    WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Clones")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Report only one kind. Both are reported by default.
    #[arg(long, value_parser = ["exact", "structural"])]
    pub(crate) kind: Option<String>,
    /// Drop groups whose smallest body is under this many parse nodes.
    /// Raises the floor for this query only; it cannot lower it below the
    /// one signatures were computed with.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_nodes: u32,
    /// Report only the groups holding a symbol from this repository-relative
    /// file or directory. Each group still lists every member, so the copy
    /// elsewhere is shown.
    #[arg(long)]
    pub(crate) path: Option<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        kind,
        min_nodes,
        path,
    } = args;
    // `--path` is checked by the engine (`devmap_query::clone_path_scope`),
    // which also knows the indexed root an absolute path must lie under.
    let store = open_for_read(cli)?;
    // `value_parser` has already rejected anything but the two names,
    // so a `None` here can only be "no filter requested".
    let wanted = kind.as_deref().and_then(devmap_query::parse_clone_kind);
    let report = store
        .engine()
        .clones(*budget, wanted, *min_nodes, path.as_deref())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_clones(&report, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_clones(report: &devmap_query::CloneReport, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &report.groups.resolution {
        emit_unavailable(reason);
        return;
    }
    for group in &report.groups.items {
        let kind = match group.kind {
            devmap_analyze::CloneKind::Exact => "exact",
            devmap_analyze::CloneKind::Structural => "structural",
        };
        outln!(
            "{kind}  {} members  {} nodes  #{:016x}",
            group.members.len(),
            group.min_nodes,
            group.signature
        );
        for member in &group.members {
            outln!(
                "    {}:{}  {}",
                member.file_path,
                member.span_start,
                member.symbol_name
            );
        }
        if group.members_omitted > 0 {
            outln!("    ... {} more members not listed", group.members_omitted);
        }
    }
    // Always printed, including when nothing was found: "no duplicates" and
    // "nothing was examined" are different answers and must not print the same.
    outln!(
        "coverage: {} symbols signed, {} unsigned",
        report.signed_symbols,
        report.unsigned_symbols
    );
    emit_truncation(
        report.groups.shown,
        report.groups.hidden,
        report.groups.total,
        report.groups.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = &report.groups.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    emit_source_freshness(&report.groups.source_freshness);
}
