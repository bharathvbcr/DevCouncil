use devmap_query::Request;

use crate::cli::Cli;
use crate::daemon_client::{daemon_answer_honored_access_modes, try_query, DaemonQueryOutcome};
use crate::output::{emit_daemon_answer, emit_edges, open_for_one_question};

#[derive(clap::Args)]
#[group(id = "Deps")]
pub(crate) struct Args {
    /// Repository-relative file path or symbol to inspect.
    pub(crate) file: String,
    /// Maximum token budget for the response.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Minimum edge confidence threshold (0.0 to 1.0).
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Keep only edges at or above a named rung on the resolution ladder:
    /// `deterministic`, `high` or `speculative`. Omitted filters nothing.
    ///
    /// A name rather than a `--min-confidence` float, because the ladder
    /// has named rungs and a caller wanting deterministic edges should not
    /// have to know that means 1.0. The answer carries a `rungs` histogram
    /// of the population *before* the cut, so a short list is never
    /// mistaken for a sparse graph.
    #[arg(long)]
    pub(crate) min_rung: Option<String>,
    /// Keep only edges matching these symbol access modes (`read`, `write`,
    /// `read_write`, `unrecorded`), comma-separated or repeated. Omitted
    /// filters nothing and omits `access_accounting`.
    #[arg(long = "access-mode", value_delimiter = ',')]
    pub(crate) access_modes: Vec<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        file,
        budget,
        min_confidence,
        min_rung,
        access_modes,
    } = args;
    let parsed_modes = if access_modes.is_empty() {
        None
    } else {
        Some(devmap_query::parse_access_modes(access_modes).map_err(anyhow::Error::msg)?)
    };
    let access_modes_param = (!access_modes.is_empty()).then_some(access_modes.as_slice());
    match try_query(
        cli,
        serde_json::json!({
            "version": devmap_serve::PROTOCOL_VERSION,
            "cmd": "deps",
            "target": file,
            "budget": *budget,
            "min_confidence": *min_confidence,
            "min_rung": min_rung,
            "access_modes": access_modes_param,
        }),
    ) {
        DaemonQueryOutcome::Answered(value) => {
            if daemon_answer_honored_access_modes(&value, !access_modes.is_empty()) {
                if cli.json {
                    emit_daemon_answer(cli, &cli.db(), value)?;
                    return Ok(());
                }
                if let Ok(resp) = serde_json::from_value::<
                    devmap_query::Response<devmap_resolve::ResolvedEdge>,
                >(value)
                {
                    emit_edges(&resp, cli.verbose, None)?;
                    return Ok(());
                }
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let store = open_for_one_question(cli)?;
    let engine = store.engine();
    // Both floors apply, at different places: `min_confidence` goes to
    // the store, which drops rows before the engine sees them, and the
    // rung is applied over what came back — so only the rung's cut is
    // countable in the histogram.
    let resp = engine.dependencies_at_rung(
        Request {
            query: file.clone(),
            token_budget: *budget,
            min_confidence: *min_confidence,
            max_depth: 1,
        },
        min_rung.as_deref().and_then(devmap_query::Rung::parse),
        parsed_modes.as_deref(),
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&resp)?)?;
    } else {
        emit_edges(&resp, cli.verbose, Some(&store))?;
    }
    Ok(())
}
