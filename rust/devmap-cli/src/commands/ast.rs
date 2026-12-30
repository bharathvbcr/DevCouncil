use crate::cli::Cli;
use crate::output::{
    emit_source_freshness, emit_store_answer, emit_walk_incomplete, open_for_read,
};

#[derive(clap::Args)]
#[group(id = "Ast")]
pub(crate) struct Args {
    /// Case-insensitive substring of the name or qualified name.
    #[arg(default_value = "")]
    pub(crate) query: String,
    /// Only this symbol kind. `--facets` lists the ones this index holds.
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Only this language.
    #[arg(long)]
    pub(crate) language: Option<String>,
    /// Only files under this repository-relative path prefix (repeatable).
    /// Applied before `--limit` truncation so `total` and `truncated` reflect
    /// the scoped corpus.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Rows to return. The total is reported whatever this is.
    #[arg(short, long, default_value_t = 100)]
    pub(crate) limit: usize,
    /// List the kinds and languages this generation holds, and stop.
    #[arg(long)]
    pub(crate) facets: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        query,
        kind,
        language,
        paths,
        limit,
        facets,
    } = args;
    let store = open_for_read(cli)?.require_plain()?;
    if *facets {
        let facets = devmap_query::ast::ast_facets(&store)?;
        if cli.json {
            emit_store_answer(cli, &store, facets)?;
        } else {
            outln!("kinds:");
            for (name, count) in facets["kinds"].as_object().into_iter().flatten() {
                outln!("  {name:<16} {count}");
            }
            outln!("languages:");
            for (name, count) in facets["languages"].as_object().into_iter().flatten() {
                outln!("  {name:<16} {count}");
            }
            emit_ast_warnings(&facets, &store, cli.verbose);
        }
        return Ok(());
    }
    let filter = devmap_query::ast::AstFilter {
        query: query.clone(),
        kind: kind.clone(),
        language: language.clone(),
        paths: paths.clone(),
        limit: *limit,
    };
    let answer = devmap_query::ast::ast_query(&store, &filter)?;
    if cli.json {
        emit_store_answer(cli, &store, answer)?;
    } else {
        report_ast(&answer);
        emit_ast_warnings(&answer, &store, cli.verbose);
    }
    Ok(())
}

fn emit_ast_warnings(payload: &serde_json::Value, store: &devmap_store::Store, verbose: bool) {
    if let Some(reason) = payload["walk_incomplete"].as_str() {
        emit_walk_incomplete(reason, verbose);
    }
    let freshness = payload
        .get("source_freshness")
        .and_then(|v| serde_json::from_value::<devmap_query::SourceFreshness>(v.clone()).ok())
        .unwrap_or_else(|| {
            devmap_query::SourceFreshness::from_store(store.query_source_freshness())
        });
    emit_source_freshness(&freshness);
}

/// One line per symbol, then the counts — never a page length alone.
fn report_ast(answer: &serde_json::Value) {
    for hit in answer["matches"].as_array().into_iter().flatten() {
        outln!(
            "{:<10} {:<12} {}  {}",
            hit["kind"].as_str().unwrap_or(""),
            hit["language"].as_str().unwrap_or(""),
            hit["qualified_name"].as_str().unwrap_or(""),
            hit["path"].as_str().unwrap_or(""),
        );
    }
    let shown = answer["shown"].as_u64().unwrap_or(0);
    let total = answer["total"].as_u64().unwrap_or(0);
    if answer["truncated"].as_bool().unwrap_or(false) {
        outln!("{shown} of {total} match(es); raise --limit to see the rest");
    } else {
        outln!("{total} match(es)");
    }
    // An empty answer because the filter names something the index does not
    // hold is a different problem from an empty answer because nothing matched.
    for unmatched in answer["unmatched_filters"].as_array().into_iter().flatten() {
        outln!(
            "  --{} {:?}: {}",
            unmatched["filter"].as_str().unwrap_or(""),
            unmatched["value"].as_str().unwrap_or(""),
            unmatched["detail"].as_str().unwrap_or(""),
        );
    }
}
