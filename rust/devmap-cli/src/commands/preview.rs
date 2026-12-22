use crate::cli::Cli;
use crate::output::{
    emit_completeness_footer, emit_honesty_summary, emit_truncation, open_for_read, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Preview")]
pub(crate) struct Args {
    /// Path the buffer would be written to. Resolved against the index as
    /// given, so it must match the indexed path.
    #[arg(long)]
    pub(crate) file: String,
    /// Where the candidate content comes from: a path, or `-` for stdin.
    #[arg(long, default_value = "-")]
    pub(crate) content: String,
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Confidence a call edge needs to be listed as affected. The default
    /// excludes the resolver's name-only tier, whose edges are counted
    /// separately rather than shown.
    #[arg(long, default_value_t = devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE)]
    pub(crate) min_confidence: f32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        file,
        content,
        budget,
        min_confidence,
    } = args;
    let source = if content == "-" {
        use std::io::Read;
        let mut buffer = Vec::new();
        std::io::stdin()
            .lock()
            .take(devmap_extract::MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut buffer)?;
        if buffer.len() as u64 > devmap_extract::MAX_SOURCE_BYTES {
            anyhow::bail!("preview source exceeds the 1 MiB source ceiling");
        }
        String::from_utf8(buffer)?
    } else {
        devmap_extract::read_source(std::path::Path::new(content))
            .map_err(|e| anyhow::anyhow!("cannot read {content}: {e}"))?
    };
    let store = open_for_read(cli)?;
    let report = store
        .engine()
        .preview(file, &source, *budget, *min_confidence)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_preview(&report, cli.verbose);
        emit_completeness_footer(&report, Some(&store), cli.verbose)?;
    }
    Ok(())
}

fn emit_preview(report: &devmap_query::PreviewReport, verbose: bool) {
    outln!("{}  parse={}", report.file_path, report.parse_status);
    if report.compared_against == "nothing" {
        outln!("note: no file at this path; every symbol reads as added");
    }
    if !report.file_is_indexed {
        outln!("note: this file is not in the index; no caller graph is available for it");
    }
    if let Some(reason) = &report.degraded_reason {
        outln!("note: {reason}");
    }
    if !report.delta_available {
        // The reason above already says why. Printing an empty symbol list
        // underneath it would read as "no changes".
        return;
    }
    for symbol in &report.symbols {
        let change = match symbol.change {
            devmap_query::PreviewChange::Added => "added",
            devmap_query::PreviewChange::Removed => "removed",
            devmap_query::PreviewChange::SignatureChanged => "signature",
            devmap_query::PreviewChange::BodyChanged => "body",
            devmap_query::PreviewChange::Changed => "changed",
        };
        outln!("{change:<11} {} ({})", symbol.qualified_name, symbol.kind);
    }
    if report.symbols.is_empty() {
        outln!("no symbol-level change");
    }
    if report.bodies_not_compared > 0 {
        outln!(
            "{} symbol(s) declared identically but not body-compared \
             (below the signature size floor, or no grammar)",
            report.bodies_not_compared
        );
    }
    for caller in &report.broken_callers.items {
        // `caller_symbol` and `target_symbol` are already `path::Name`, so the
        // file is not printed again beside them.
        outln!(
            "  affects  {}  ->  {}  ({:.2})",
            caller.caller_symbol,
            caller.target_symbol,
            caller.confidence
        );
    }
    let honesty = report.broken_callers.effective_honesty();
    let has_unresolved_namesakes = report
        .broken_callers
        .unresolved_namesakes
        .as_ref()
        .is_some_and(|ns| {
            !ns.sites.is_empty() || ns.sites_omitted > 0 || ns.names_not_checked > 0 || ns.truncated
        });
    if report.broken_callers.total == 0 {
        if honesty.is_empty() && !has_unresolved_namesakes {
            outln!("no calls from other files are affected");
        } else {
            outln!(
                "no confident resolved calls from other files are affected \
                 (coverage is incomplete; see warnings below)"
            );
        }
    }
    if report.ambiguous_callers > 0 {
        outln!(
            "{} further call edge(s) fell below the confidence floor and are not \
             listed (usually a bare method name matching many definitions); \
             pass --min-confidence 0 to see them",
            report.ambiguous_callers
        );
    }
    emit_truncation(
        report.broken_callers.shown,
        report.broken_callers.hidden,
        report.broken_callers.total,
        report.broken_callers.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_honesty_summary(&honesty, verbose);
    if let Some(namesakes) = &report.broken_callers.unresolved_namesakes {
        if !namesakes.sites.is_empty()
            || namesakes.sites_omitted > 0
            || namesakes.names_not_checked > 0
        {
            outln!(
                "unresolved namesake candidates (not confirmed callers): {} shown{}{}",
                namesakes.sites.len(),
                if namesakes.sites_omitted > 0 {
                    format!(", {} omitted by budget", namesakes.sites_omitted)
                } else {
                    String::new()
                },
                if namesakes.names_not_checked > 0 {
                    format!(", {} name(s) not checked", namesakes.names_not_checked)
                } else {
                    String::new()
                },
            );
            for site in &namesakes.sites {
                outln!(
                    "  candidate  {}  ->  {}  [{}]",
                    site.source_symbol,
                    site.callee_name,
                    site.classification
                );
            }
        }
    }
}
