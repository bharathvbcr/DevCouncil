//! Cross-repo org graph federation CLI (`devmap federate status|impact`).

use std::path::PathBuf;

use clap::Subcommand;
use devmap_query::{
    federate_impact_in, federate_status_in, workspace::workspace_path, FederateOptions, Freshness,
    OpenedWorkspace, DEFAULT_FEDERATE_LIMIT,
};

use crate::cli::{root_parser, Cli};
use crate::output::{emit_honesty_summary, emit_json};

#[derive(clap::Args)]
#[group(id = "Federate")]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) action: FederateAction,
}

#[derive(Subcommand)]
pub(crate) enum FederateAction {
    /// Inspect health and degradation state of every repository declared in a workspace manifest.
    Status {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Allow repository roots outside the workspace manifest's parent directory.
        /// Not needed for this repository's own registry while Git does not track it.
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
        /// Walk each repository's working tree to verify freshness and counts.
        #[arg(long, default_value_t = false)]
        check_freshness: bool,
    },
    /// Find cross-repo references, imports, and namesakes for an exported symbol across sibling repos.
    Impact {
        /// Exported symbol name (bare or qualified, e.g. `CalculateInvoiceTotal` or `pkg::Foo`).
        symbol: String,
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Optional source repository name to treat as the symbol's origin.
        #[arg(long)]
        source_repo: Option<String>,
        /// Maximum hits to return (bounded completeness envelope; default 200, max 1000).
        #[arg(long, default_value_t = DEFAULT_FEDERATE_LIMIT)]
        limit: usize,
        /// Allow repository roots outside the workspace manifest's parent directory.
        /// Not needed for this repository's own registry while Git does not track it.
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
        /// Walk each repository's working tree to verify freshness before querying.
        #[arg(long, default_value_t = false)]
        check_freshness: bool,
    },
}

/// The manifest to read, and — when it is this repository's own registry
/// rather than a path the caller named — the repository that owns it. Only
/// the owned registry can be trusted to name repositories outside its
/// directory, and only while Git does not track it.
fn resolve_workspace_path(cli: &Cli, explicit: Option<&PathBuf>) -> (PathBuf, Option<PathBuf>) {
    if let Some(p) = explicit {
        return (p.clone(), None);
    }
    let root = match &cli.db {
        Some(db) => devmap_extract::paths::repo_root_from_store(db)
            .unwrap_or_else(|| cli.root_hint().to_path_buf()),
        None => cli.root_hint().to_path_buf(),
    };
    let root = root.canonicalize().unwrap_or(root);
    (workspace_path(&root), Some(root))
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    match &args.action {
        FederateAction::Status {
            workspace,
            allow_external_roots,
            check_freshness,
        } => {
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let freshness = if *check_freshness {
                Freshness::WalkTree
            } else {
                Freshness::GenerationOnly
            };
            let opened = OpenedWorkspace::from_manifest(&ws_path, &opts, freshness)?;
            let report = federate_status_in(&opened);
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "workspace={} queried={}/{} degraded={} walk_incomplete={}",
                    report.workspace_path,
                    report.repos_queried,
                    report.repos_total,
                    report.repos_degraded.len(),
                    report.walk_incomplete
                );
                outln!(
                    "roots {}: {}",
                    if report.root_confinement.confined {
                        "confined"
                    } else {
                        "not confined"
                    },
                    report.root_confinement.reason
                );
                for repo in &report.repos {
                    if repo.healthy {
                        match (repo.symbols, repo.edges) {
                            (Some(symbols), Some(edges)) => outln!(
                                "  ok       {:<20} schema={} gen={} symbols={} edges={}",
                                repo.repo,
                                repo.schema_version.unwrap_or(0),
                                repo.generation.unwrap_or(0),
                                symbols,
                                edges,
                            ),
                            _ => outln!(
                                "  ok       {:<20} schema={} gen={}",
                                repo.repo,
                                repo.schema_version.unwrap_or(0),
                                repo.generation.unwrap_or(0),
                            ),
                        }
                    } else {
                        outln!(
                            "  degraded {:<20} {}",
                            repo.repo,
                            repo.degraded_reason.as_deref().unwrap_or("unknown")
                        );
                    }
                }
            }
        }
        FederateAction::Impact {
            symbol,
            workspace,
            source_repo,
            limit,
            allow_external_roots,
            check_freshness,
        } => {
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let freshness = if *check_freshness {
                Freshness::WalkTree
            } else {
                Freshness::GenerationOnly
            };
            let opened = OpenedWorkspace::from_manifest(&ws_path, &opts, freshness)?;
            let report = federate_impact_in(&opened, symbol, source_repo.as_deref(), *limit)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "target={} repos_queried={} degraded={} shown={}/{} truncated={} complete={} all_repos_examined={} walk_incomplete={}",
                    report.target,
                    report.repos_queried,
                    report.repos_degraded.len(),
                    report.shown,
                    report.total,
                    report.truncated,
                    report.complete,
                    report.all_repos_examined,
                    report.walk_incomplete
                );
                for def in &report.defining_repos {
                    outln!(
                        "  defined  [{}] {}: {} ({})",
                        def.repo,
                        def.file_path,
                        def.qualified_name,
                        def.kind
                    );
                }
                for hit in &report.hits {
                    outln!(
                        "  hit      [{}] {} ({:?}, conf={:.2}): {}",
                        hit.repo,
                        hit.file_path,
                        hit.kind,
                        hit.confidence,
                        hit.evidence
                    );
                }
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
                emit_honesty_summary(&report.honesty, cli.verbose);
            }
        }
    }
    Ok(())
}
