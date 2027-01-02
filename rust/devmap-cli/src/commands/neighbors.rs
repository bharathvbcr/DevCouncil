use crate::cli::Cli;
use crate::output::{emit_edges_section, emit_text_footer, open_for_one_question, TextFooter};

#[derive(clap::Args)]
#[group(id = "Neighbors")]
pub(crate) struct Args {
    #[arg(required = true, num_args = 1..)]
    pub(crate) targets: Vec<String>,
    #[arg(short, long, default_value_t = devmap_query::params::DEFAULT_TOKEN_BUDGET)]
    pub(crate) budget: u32,
    #[arg(long, default_value_t = devmap_query::params::DEFAULT_WALK_DEPTH)]
    pub(crate) depth: usize,
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Keep only edges at or above a named rung on the resolution ladder:
    /// `deterministic`, `high` or `speculative`. Omitted filters nothing.
    ///
    /// Accepted here because this command *is* `impact` and `deps` composed,
    /// and both take the floor. A composition that drops a filter its parts
    /// accept answers the narrower question its caller did not ask.
    #[arg(long)]
    pub(crate) min_rung: Option<String>,
    /// Keep only edges matching these symbol access modes (`read`, `write`,
    /// `read_write`, `unrecorded`), comma-separated or repeated. Applied
    /// uniformly to both callers and callees.
    #[arg(long = "access-mode", value_delimiter = ',')]
    pub(crate) access_modes: Vec<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        targets,
        budget,
        depth,
        min_confidence,
        min_rung,
        access_modes,
    } = args;
    let parsed_modes = if access_modes.is_empty() {
        None
    } else {
        Some(devmap_query::parse_access_modes(access_modes).map_err(anyhow::Error::msg)?)
    };
    let store = open_for_one_question(cli)?;
    let engine = store.engine();
    // `check_rung` above has already refused an unparseable name, so a
    // `None` here means no floor was asked for and never that one was
    // asked for and dropped.
    let answers = engine.neighbors_at_rung(
        targets,
        *budget,
        *min_confidence,
        *depth,
        min_rung.as_deref().and_then(devmap_query::Rung::parse),
        parsed_modes.as_deref(),
    )?;
    if cli.json {
        let report = devmap_query::NeighborsReport::from_entries(answers);
        store.emit_answer(cli, serde_json::to_value(report)?)?;
    } else {
        let mut any_available = answers.is_empty();
        for entry in &answers {
            outln!("{}", entry.target);
            outln!("  callers:");
            any_available |= emit_edges_section(&entry.callers, cli.verbose);
            outln!("  callees:");
            any_available |= emit_edges_section(&entry.callees, cli.verbose);
        }
        if any_available {
            let freshness = answers.first().map(|entry| &entry.callers.source_freshness);
            emit_text_footer(
                &TextFooter::freshness_and_lane(freshness, Some(&store)),
                cli.verbose,
            )?;
        } else {
            store.warn_incomplete()?;
        }
    }
    Ok(())
}
