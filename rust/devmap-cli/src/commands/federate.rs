//! Cross-repo org graph federation CLI (`devmap federate status|impact|clones|dead`).

use std::path::PathBuf;

use clap::Subcommand;
use devmap_query::{
    federate_clones_with_opts, federate_dead_with_opts, federate_impact_in, federate_status_in,
    parse_clone_kind, workspace::workspace_path, FederateOptions, FederatedDeadStatus, Freshness,
    OpenedWorkspace, DEFAULT_FEDERATE_LIMIT,
};

use crate::cli::{root_parser, Cli};
use crate::output::emit_json;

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
    /// Group exact and structural code clones across sibling repositories using persisted 64-bit hashes.
    Clones {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Report only one clone kind (`exact` or `structural`). Both are reported by default.
        #[arg(long, value_parser = ["exact", "structural"])]
        kind: Option<String>,
        /// Drop groups whose smallest body is under this many parse nodes.
        #[arg(long, default_value_t = 0)]
        min_nodes: u32,
        /// Report only groups spanning two or more distinct repositories.
        #[arg(long, default_value_t = false)]
        cross_repo_only: bool,
        /// Maximum clone groups to return (default 200, max 1000).
        #[arg(long, default_value_t = DEFAULT_FEDERATE_LIMIT)]
        limit: usize,
        /// Allow repository roots outside the workspace manifest's parent directory.
        /// Not needed for this repository's own registry while Git does not track it.
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
    },
    /// Annotate single-repo exported dead-symbol exemptions with direct cross-repo consumer counts.
    Dead {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Optional repository name to filter exported candidates to (all repos are still scanned for consumers).
        #[arg(long)]
        repo: Option<String>,
        /// Show only exported symbols with zero direct cross-repo consumers.
        #[arg(long, default_value_t = false)]
        unconsumed_only: bool,
        /// Maximum exported symbols to return (default 200, max 1000).
        #[arg(long, default_value_t = DEFAULT_FEDERATE_LIMIT)]
        limit: usize,
        /// Allow repository roots outside the workspace manifest's parent directory.
        /// Not needed for this repository's own registry while Git does not track it.
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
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
                    "target={} repos_queried={} degraded={} shown={}/{} truncated={} walk_incomplete={}",
                    report.target,
                    report.repos_queried,
                    report.repos_degraded.len(),
                    report.shown,
                    report.total,
                    report.truncated,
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
            }
        }
        FederateAction::Clones {
            workspace,
            kind,
            min_nodes,
            cross_repo_only,
            limit,
            allow_external_roots,
        } => {
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let wanted = kind.as_deref().and_then(parse_clone_kind);
            let report = federate_clones_with_opts(
                &ws_path,
                wanted,
                *min_nodes,
                *cross_repo_only,
                *limit,
                opts,
            )?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "repos_queried={} degraded={} shown={}/{} truncated={} walk_incomplete={}",
                    report.repos_queried,
                    report.repos_degraded.len(),
                    report.shown,
                    report.total,
                    report.truncated,
                    report.walk_incomplete
                );
                for group in &report.groups {
                    let kind_label = match group.kind {
                        devmap_analyze::CloneKind::Exact => "exact",
                        devmap_analyze::CloneKind::Structural => "structural",
                        devmap_analyze::CloneKind::Near => "near",
                    };
                    outln!(
                        "  {kind_label}  {} members  {} nodes  repos=[{}]  #{:016x}",
                        group.members.len() + group.members_omitted,
                        group.min_nodes,
                        group.repos.join(", "),
                        group.signature
                    );
                    for member in &group.members {
                        outln!(
                            "    [{}] {}:{}  {}",
                            member.repo,
                            member.file_path,
                            member.span_start,
                            member.symbol_name
                        );
                    }
                    if group.members_omitted > 0 {
                        outln!("    ... {} more members not listed", group.members_omitted);
                    }
                }
                outln!(
                    "coverage: {} symbols signed, {} unsigned",
                    report.signed_symbols,
                    report.unsigned_symbols
                );
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
            }
        }
        FederateAction::Dead {
            workspace,
            repo,
            unconsumed_only,
            limit,
            allow_external_roots,
        } => {
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let report =
                federate_dead_with_opts(&ws_path, repo.as_deref(), *unconsumed_only, *limit, opts)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "repos_queried={} degraded={} exported={} consumed={} zero_consumers={} skipped_reexports={} shown={}/{} walk_incomplete={}",
                    report.repos_queried,
                    report.repos_degraded.len(),
                    report.total_exported_candidates,
                    report.consumed_count,
                    report.zero_consumer_count,
                    report.skipped_reexports,
                    report.shown,
                    report.total,
                    report.walk_incomplete
                );
                for sym in &report.symbols {
                    let status_label = match sym.status {
                        FederatedDeadStatus::Consumed => "consumed",
                        FederatedDeadStatus::UnverifiedCandidate => "unverified_candidate",
                        FederatedDeadStatus::NoWorkspaceConsumers => "no_workspace_consumers",
                    };
                    outln!(
                        "  {:<22} consumers={:<3} [{}] {}  {}",
                        status_label,
                        sym.direct_consumer_count,
                        sym.repo,
                        sym.file_path,
                        sym.symbol_name
                    );
                    for consumer in &sym.sample_consumers {
                        outln!(
                            "    <- [{}] {} ({})",
                            consumer.repo,
                            consumer.file_path,
                            consumer.evidence
                        );
                    }
                }
                for reason in &report.walk_incomplete_reasons {
                    outln!("  note: {reason}");
                }
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
            }
        }
    }
    Ok(())
}
