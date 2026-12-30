use crate::cli::Cli;
use crate::output::{
    emit_honesty_summary, emit_recovery, emit_text_footer, emit_truncation, emit_walk_incomplete,
    open_for_read, TextFooter, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Literals")]
pub(crate) struct Args {
    /// Text the value contains. May start with `-`: a CSS custom property
    /// such as `--sky-time` is a query, while a known flag stays a flag.
    #[arg(allow_hyphen_values = true)]
    pub(crate) query: String,
    /// Require the value to equal the query.
    #[arg(long)]
    pub(crate) exact: bool,
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        query,
        exact,
        budget,
    } = args;
    let store = open_for_read(cli)?;
    let report = store.engine().literals(query, *exact, *budget)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_literals(&report, cli.verbose);
        emit_text_footer(
            &TextFooter::freshness_and_lane(
                Some(&report.completeness.source_freshness),
                Some(&store),
            ),
            cli.verbose,
        )?;
    }
    Ok(())
}

fn emit_literals(report: &devmap_query::LiteralReport, verbose: bool) {
    let mode = if report.exact { "exact" } else { "substring" };
    outln!("literals {mode} {:?}", report.query);
    for site in &report.items {
        let symbol = if site.qualified_name.is_empty() {
            site.symbol_name.as_str()
        } else {
            site.qualified_name.as_str()
        };
        outln!(
            "{}:{}  {}  {}",
            site.file_path,
            site.line,
            symbol,
            site.value
        );
    }
    emit_truncation(
        report.shown,
        report.hidden,
        report.total,
        report.completeness.truncated,
        Some(WIDEN_BUDGET),
    );
    if !report.completeness.honesty.is_empty() {
        emit_honesty_summary(&report.completeness.honesty, verbose);
    } else if let Some(reason) = &report.completeness.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    emit_recovery(report.recovery.as_ref(), None);
}
