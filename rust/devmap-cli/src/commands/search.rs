use devmap_query::Request;

use crate::cli::Cli;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{emit_daemon_answer, emit_search, open_for_read};

#[derive(clap::Args)]
#[group(id = "Search")]
pub(crate) struct Args {
    /// Symbol name or search query.
    pub(crate) query: String,
    /// Maximum token budget for the response.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Rank by TF-IDF similarity of symbol names instead of FTS5 prefix
    /// matching. Finds symbols whose names are *about* the query rather
    /// than ones that contain it.
    #[arg(long)]
    pub(crate) semantic: bool,
    /// Rank only files under this repository-relative path prefix
    /// (repeatable). Applied before the page is cut, for keyword and
    /// `--semantic` search. A prefix matching no indexed file is refused.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Rank only files in this language, as the index labels it
    /// (repeatable; `typescript` and `tsx` are distinct).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Keep only symbols of this kind (repeatable). `function` and
    /// `Function` are the same kind. An unknown kind is refused.
    #[arg(long = "kind", value_name = "KIND")]
    pub(crate) kinds: Vec<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        query,
        budget,
        semantic,
        paths,
        languages,
        kinds,
    } = args;
    let filter = devmap_query::NameQueryFilter::new(paths, languages, kinds)?;
    match try_query(
        cli,
        serde_json::json!({
            "version": devmap_serve::PROTOCOL_VERSION,
            "cmd": "search",
            "query": query,
            "budget": *budget,
            "semantic": *semantic,
            "paths": paths,
            "languages": languages,
            "kinds": kinds,
        }),
    ) {
        DaemonQueryOutcome::Answered(value) => {
            if cli.json {
                emit_daemon_answer(cli, &cli.db(), value)?;
                return Ok(());
            }
            if let Ok(resp) =
                serde_json::from_value::<devmap_query::Response<devmap_query::SymbolHit>>(value)
            {
                emit_search(&resp, cli.verbose);
                return Ok(());
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let store = open_for_read(cli)?;
    let engine = store.engine();
    let resp = if *semantic {
        let scope = filter
            .as_ref()
            .map(|filter| filter.symbol_scope())
            .transpose()?
            .flatten();
        let kinds = filter.as_ref().map(|filter| filter.kinds()).unwrap_or(&[]);
        engine.search_semantic_filtered(query, *budget, scope.as_ref(), kinds)?
    } else {
        engine.search_filtered(
            Request {
                query: query.clone(),
                token_budget: *budget,
                min_confidence: 0.0,
                max_depth: 1,
            },
            filter.as_ref(),
        )?
    };
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&resp)?)?;
    } else {
        emit_search(&resp, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}
