//! Cross-repo org graph federation CLI (`devmap federate status|impact|clones|dead`).

use std::path::PathBuf;

use clap::Subcommand;
use devmap_query::{
    federate_clones_with_opts, federate_dead_with_opts, federate_impact_in, federate_status_in,
    parse_clone_granularity, parse_clone_kind, workspace::workspace_path, FederateOptions,
    FederatedCloneOptions, Freshness, OpenedWorkspace, DEFAULT_FEDERATE_LIMIT,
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
    /// Detect exact, structural, and near-duplicate code across sibling repositories in a workspace.
    Clones {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Filter by clone kind (`exact`, `structural`, or `near`). Omit for all.
        #[arg(long)]
        kind: Option<String>,
        /// Minimum AST node count for reported clone groups.
        #[arg(long, default_value_t = 0)]
        min_nodes: u32,
        /// Only report clone groups spanning two or more distinct repositories.
        #[arg(long, default_value_t = false)]
        cross_repo_only: bool,
        /// Clone granularity: whole symbols (`symbols`), sub-function AST blocks (`blocks`), or both (`all`).
        #[arg(long, default_value = "symbols")]
        granularity: String,
        /// Minimum AST shingle Jaccard similarity in (0.0, 1.0] for `near` clones.
        #[arg(long, default_value_t = devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)]
        min_similarity: f32,
        /// Include test files and test fixtures (excluded by default).
        #[arg(long, default_value_t = false)]
        include_tests: bool,
        /// Maximum clone groups to return (bounded completeness envelope; default 200, max 1000).
        #[arg(long, default_value_t = DEFAULT_FEDERATE_LIMIT)]
        limit: usize,
        /// Allow repository roots outside the workspace manifest's parent directory.
        /// Not needed for this repository's own registry while Git does not track it.
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
    },
    /// Evaluate exported symbols for cross-repo consumers (direct imports and transitive re-exports).
    Dead {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Optional repository name to restrict candidate exported symbols to (all repos are still scanned as consumers).
        #[arg(long)]
        source_repo: Option<String>,
        /// Maximum exported symbols to return (bounded completeness envelope; default 200, max 1000).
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
            granularity,
            min_similarity,
            include_tests,
            limit,
            allow_external_roots,
        } => {
            let parsed_kind = match kind.as_deref() {
                Some(raw) => Some(parse_clone_kind(raw).ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown clone kind {raw:?}: expected `exact`, `structural`, or `near`"
                    )
                })?),
                None => None,
            };
            let parsed_granularity = parse_clone_granularity(granularity).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown clone granularity {granularity:?}: expected `symbols`, `blocks`, or `all`"
                )
            })?;
            if !min_similarity.is_finite() || *min_similarity <= 0.0 || *min_similarity > 1.0 {
                anyhow::bail!(
                    "clone min_similarity must be a finite number in (0.0, 1.0], got {min_similarity}"
                );
            }
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let clone_opts = FederatedCloneOptions {
                kind: parsed_kind,
                min_nodes: *min_nodes,
                cross_repo_only: *cross_repo_only,
                granularity: parsed_granularity,
                min_similarity: *min_similarity,
                include_tests: *include_tests,
                limit: *limit,
            };
            let report = federate_clones_with_opts(&ws_path, &clone_opts, opts)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "workspace={} repos_queried={}/{} degraded={} signed={} unsigned={} shown={}/{} truncated={} walk_incomplete={}",
                    report.workspace_path,
                    report.repos_queried,
                    report.repos_total,
                    report.repos_degraded.len(),
                    report.signed_symbols,
                    report.unsigned_symbols,
                    report.shown,
                    report.total,
                    report.truncated,
                    report.walk_incomplete
                );
                for group in &report.groups {
                    let scope = if group.is_block { " [block]" } else { "" };
                    if let Some(sim) = group.similarity {
                        outln!(
                            "  group    kind={:?}{} sig={:#018x} min_nodes={} sim={:.0}% repos={} cross_repo={} members={}",
                            group.kind,
                            scope,
                            group.signature,
                            group.min_nodes,
                            sim * 100.0,
                            group.repo_count,
                            group.cross_repo,
                            group.members.len() + group.members_omitted
                        );
                    } else {
                        outln!(
                            "  group    kind={:?}{} sig={:#018x} min_nodes={} repos={} cross_repo={} members={}",
                            group.kind,
                            scope,
                            group.signature,
                            group.min_nodes,
                            group.repo_count,
                            group.cross_repo,
                            group.members.len() + group.members_omitted
                        );
                    }
                    for member in &group.members {
                        if let Some(block_kind) = member.block_kind.as_deref() {
                            outln!(
                                "    member [{}] {}:{}..{} {} ({}, {}, nodes={})",
                                member.repo,
                                member.file_path,
                                member.span_start,
                                member.span_end,
                                member.symbol_name,
                                member.qualified_name,
                                block_kind,
                                member.nodes
                            );
                        } else {
                            outln!(
                                "    member [{}] {}:{} ({}, nodes={})",
                                member.repo,
                                member.file_path,
                                member.symbol_name,
                                member.qualified_name,
                                member.nodes
                            );
                        }
                    }
                }
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
            }
        }
        FederateAction::Dead {
            workspace,
            source_repo,
            limit,
            allow_external_roots,
        } => {
            let (ws_path, registry_owner) = resolve_workspace_path(cli, workspace.as_ref());
            let opts = FederateOptions {
                allow_external_roots: *allow_external_roots,
                registry_owner,
            };
            let report = federate_dead_with_opts(&ws_path, source_repo.as_deref(), *limit, opts)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "workspace={} repos_queried={}/{} degraded={} examined={} confirmed_dead={} unverified_unused={} active={} coverage_complete={} walk_incomplete={}",
                    report.workspace_path,
                    report.repos_queried,
                    report.repos_total,
                    report.repos_degraded.len(),
                    report.examined_exports,
                    report.confirmed_dead_count,
                    report.unverified_unused_count,
                    report.active_count,
                    report.coverage_complete,
                    report.walk_incomplete
                );
                for item in &report.unused_exports {
                    outln!(
                        "  unused   [{:?}] [{}] {}:{}",
                        item.status,
                        item.repo,
                        item.file_path,
                        item.symbol_name
                    );
                }
                for item in &report.active_exports {
                    outln!(
                        "  active   [{:?}] [{}] {}:{} (consumers={})",
                        item.status,
                        item.repo,
                        item.file_path,
                        item.symbol_name,
                        item.consumers.len()
                    );
                    for consumer in &item.consumers {
                        outln!(
                            "    used   [{}] {} ({:?}, hops={}): {}",
                            consumer.repo,
                            consumer.file_path,
                            consumer.kind,
                            consumer.reexport_hops,
                            consumer.evidence
                        );
                    }
                }
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
            }
        }
    }
    Ok(())
}
