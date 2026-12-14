use crate::cli::Cli;
use crate::output::{emit_store_answer, emit_walk_incomplete, open_for_read};

#[derive(clap::Args)]
#[group(id = "Cypher")]
pub(crate) struct Args {
    /// The query.
    pub(crate) query: String,
    /// Rows to return when the query states no `LIMIT`. A query's own
    /// `LIMIT` is a request; the server's ceiling still applies, and both
    /// numbers are reported.
    #[arg(short, long, default_value_t = 50)]
    pub(crate) limit: usize,
}

/// Marker error returned after `cypher --json` has already printed its
/// single-line JSON refusal payload on stdout so `main` exits non-zero
/// without emitting a second JSON line.
#[derive(Debug)]
pub(crate) struct JsonRefusal(String);

impl std::fmt::Display for JsonRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JsonRefusal {}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { query, limit } = args;
    let store = open_for_read(cli)?.require_plain()?;
    let report = devmap_query::StoreQueryEngine::new(&store).cypher(query, *limit)?;
    if cli.json {
        let refused_message = (!report.ok).then(|| {
            report
                .error
                .clone()
                .unwrap_or_else(|| "query refused".to_string())
        });
        emit_store_answer(cli, &store, serde_json::to_value(&report)?)?;
        if let Some(message) = refused_message {
            return Err(JsonRefusal(message).into());
        }
    } else if report.ok {
        for row in &report.rows {
            match row.rel.as_deref() {
                Some(rel) => {
                    let conf = row
                        .confidence
                        .as_deref()
                        .map(|c| format!("  [{c}]"))
                        .unwrap_or_default();
                    outln!(
                        "{}  -[{rel}]->  {}{conf}",
                        row.a_id,
                        row.b_id.as_deref().unwrap_or("")
                    );
                }
                None => outln!("{}", row.a_id),
            }
        }
        // Both numbers, always: a page reported as a count reads as a
        // total, and this surface exists to answer "how many".
        outln!(
            "  {} of {} row(s){}",
            report.shown,
            report.total,
            if report.limit_capped {
                format!(
                    " (LIMIT {} capped to {})",
                    report.limit_requested, report.limit_applied
                )
            } else {
                String::new()
            }
        );
        if let Some(reason) = report.walk_incomplete.as_deref() {
            emit_walk_incomplete(reason, cli.verbose);
        }
    } else {
        // A refusal is an error exit, not a zero-row success: a caller
        // that scripts this must be able to tell "your query was not
        // run" from "your query matched nothing".
        let err = report.error.as_deref().unwrap_or("query refused");
        if let Some(example) = report
            .recovery
            .as_ref()
            .and_then(|recovery| recovery.suggestions.first())
            .map(String::as_str)
        {
            anyhow::bail!("{err}\nexample: {example}");
        }
        anyhow::bail!("{err}");
    }
    Ok(())
}
