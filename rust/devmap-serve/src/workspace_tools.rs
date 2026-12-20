//! The serve side of the workspace tools: which commands they are, and the
//! mapping onto [`devmap_query::workspace_answer`], which owns the envelope,
//! the bound and the refusals for every server that publishes them.

use std::path::Path;

use devmap_query::workspace_answer::{self, WorkspaceQuestion};
use serde_json::Value;

use crate::protocol::IpcCommand;

pub(crate) use devmap_query::workspace_answer::{DEFAULT_WORKSPACE_ROWS, MAX_WORKSPACE_ROWS};

/// Whether `command` is one of the workspace tools.
pub(crate) fn is_workspace_command(command: &IpcCommand) -> bool {
    question(command).is_some()
}

fn question(command: &IpcCommand) -> Option<WorkspaceQuestion> {
    match command {
        IpcCommand::WorkspaceSearch { query, budget } => Some(WorkspaceQuestion::Search {
            query: query.clone(),
            budget: *budget,
        }),
        IpcCommand::WorkspaceLinks { limit } => Some(WorkspaceQuestion::Links { limit: *limit }),
        IpcCommand::FederateImpact {
            symbol,
            source_repo,
            limit,
        } => Some(WorkspaceQuestion::Impact {
            symbol: symbol.clone(),
            source_repo: source_repo.clone(),
            limit: *limit,
        }),
        IpcCommand::WorkspaceClones {
            clone_kind,
            min_nodes,
            cross_repo_only,
            granularity,
            min_similarity,
            include_tests,
            limit,
        } => Some(WorkspaceQuestion::Clones {
            kind: clone_kind.clone(),
            min_nodes: *min_nodes,
            cross_repo_only: *cross_repo_only,
            granularity: granularity.clone(),
            min_similarity: *min_similarity,
            include_tests: *include_tests,
            limit: *limit,
        }),
        IpcCommand::WorkspaceDead {
            source_repo,
            limit,
            paths,
            languages,
            kinds,
            min_confidence,
        } => Some(WorkspaceQuestion::Dead {
            source_repo: source_repo.clone(),
            limit: *limit,
            paths: paths.clone(),
            languages: languages.clone(),
            kinds: kinds.clone(),
            min_confidence: *min_confidence,
        }),
        _ => None,
    }
}

/// Answer a workspace tool for the repository rooted at `owner` — the MCP
/// call's own repository.
pub(crate) fn answer(
    owner: &Path,
    command: &IpcCommand,
    cancel: &devmap_query::Cancel,
) -> anyhow::Result<Value> {
    let question = question(command)
        .ok_or_else(|| anyhow::anyhow!("{command:?} is not a workspace command"))?;
    workspace_answer::answer(owner, question, cancel)
}
