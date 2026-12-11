use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_scope, emit_truncation, emit_unavailable, emit_walk_incomplete, open_for_read,
    WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Unwired")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Unwired files under this repository-relative path prefix (repeatable).
    /// A prefix matching no indexed file is refused.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Unwired files in this language, as the index labels it (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Also include files marked unreachable by the call-graph dead-cluster pass.
    #[arg(long)]
    pub(crate) include_unreachable: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        paths,
        languages,
        include_unreachable,
    } = args;
    let scope = devmap_query::SymbolScope::new(paths, languages)?;
    let store = open_for_read(cli)?;
    let payload = store
        .engine()
        .unwired_files(*budget, scope.as_ref(), *include_unreachable)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&payload)?)?;
    } else {
        emit_unwired(&payload, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_unwired(resp: &devmap_query::Response<devmap_analyze::FileLivenessReport>, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        return;
    }
    emit_scope(resp.scope.as_ref());
    if resp.items.is_empty() {
        outln!("(no unwired files in budget)");
    } else {
        for row in &resp.items {
            let mut flags = Vec::new();
            if row.is_unwired {
                flags.push("unwired");
            }
            if row.is_unreachable {
                flags.push("unreachable");
            }
            let tag = if flags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", flags.join(", "))
            };
            outln!("{}  ({}){}", row.file_path, row.language, tag);
        }
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = resp.walk_incomplete.as_ref() {
        outln!("");
        emit_walk_incomplete(reason, verbose);
    }
    if let Some(reason) = resp.unreachable_files_incomplete.as_ref() {
        outln!("\nunreachable files: incomplete — {reason}");
    }
    if let Some(ex) = resp.unwired_exclusions.as_ref() {
        outln!(
            "\nexcluded from unwired check: coverage_loss={}, import_blind={}, not_code={}, exempt={}, directory_unit={}",
            ex.coverage_loss,
            ex.import_blind,
            ex.not_code,
            ex.exempt,
            ex.directory_unit
        );
    }
}
