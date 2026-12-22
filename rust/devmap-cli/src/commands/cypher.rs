use crate::cli::Cli;
use crate::output::{open_for_read, ReadStore};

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
    let read_store = open_for_read(cli)?;
    let cancel = devmap_query::Cancel::new();
    let result = match &read_store {
        ReadStore::Plain(store) => {
            devmap_query::cypher::run_from_store(store, query, *limit, &cancel)?
        }
        ReadStore::Stacked(stacked) => {
            devmap_query::cypher::run_from_stacked(stacked, query, *limit, &cancel)?
        }
    };
    if cli.json {
        let refused_message = (result["ok"].as_bool() == Some(false)).then(|| {
            result["error"]
                .as_str()
                .unwrap_or("query refused")
                .to_string()
        });
        read_store.emit_answer(cli, result)?;
        if let Some(message) = refused_message {
            return Err(JsonRefusal(message).into());
        }
    } else if result["ok"].as_bool() == Some(true) {
        for row in result["rows"].as_array().into_iter().flatten() {
            match row.get("rel").and_then(serde_json::Value::as_str) {
                Some(rel) => {
                    // How far the edge can be trusted, on the row itself: an
                    // `ambiguous` edge must not read like an `extracted` one.
                    let confidence = row
                        .get("confidence")
                        .and_then(serde_json::Value::as_str)
                        .map(|label| format!("  [{label}]"))
                        .unwrap_or_default();
                    outln!(
                        "{}  -[{rel}]->  {}{confidence}",
                        row["a_id"].as_str().unwrap_or(""),
                        row["b_id"].as_str().unwrap_or("")
                    );
                }
                None => outln!("{}", row["a_id"].as_str().unwrap_or("")),
            }
        }
        // Both numbers, always: a page reported as a count reads as a
        // total, and this surface exists to answer "how many".
        outln!(
            "  {} of {} row(s){}",
            result["shown"].as_u64().unwrap_or(0),
            result["total"].as_u64().unwrap_or(0),
            if result["limit_capped"].as_bool() == Some(true) {
                format!(
                    " (LIMIT {} capped to {})",
                    result["limit_requested"].as_u64().unwrap_or(0),
                    result["limit_applied"].as_u64().unwrap_or(0)
                )
            } else {
                String::new()
            }
        );
        read_store.warn_incomplete()?;
    } else {
        // A refusal is an error exit, not a zero-row success: a caller
        // that scripts this must be able to tell "your query was not
        // run" from "your query matched nothing".
        let err = result["error"].as_str().unwrap_or("query refused");
        if let Some(example) = result["recovery"]["suggestions"][0].as_str() {
            anyhow::bail!("{err}\nexample: {example}");
        }
        anyhow::bail!("{err}");
    }
    Ok(())
}
