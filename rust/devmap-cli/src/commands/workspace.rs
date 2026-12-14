use std::path::PathBuf;

use clap::Subcommand;

use crate::cli::{root_parser, Cli};
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "Workspace")]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) action: WorkspaceAction,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { action } = args;
    // Rooted at the store's repository when `--db` names a store in its
    // standard place, so `devmap --db X workspace` and `dev map workspace`
    // agree on where the registry lives. A store anywhere else — a
    // `$DEVMAP_HOME` layout, a scratch path — names no repository, and
    // the registry belongs to the repository this command ran in. The
    // inverse used to answer the grandparent of *any* path, and an
    // off-layout `--db` put the registry two directories above the
    // store, in a directory that was nobody's repository.
    let root = match &cli.db {
        Some(explicit) => devmap_extract::paths::repo_root_from_store(explicit)
            .unwrap_or_else(|| cli.root_hint().to_path_buf()),
        None => cli.root_hint().to_path_buf(),
    };
    // Absolute in the answer: the registry records absolute roots, and
    // a `registry` of `./.devmap/workspace.json` tells a caller in
    // another directory nothing.
    let root = root.canonicalize().unwrap_or(root);
    // Mutating actions go through `Workspace::update`, which holds an
    // advisory lock across the read and the write. Loading here and
    // saving later — which is what this did — let two concurrent
    // registrations each read the same registry and write their own
    // entry over the other's.
    match action {
        WorkspaceAction::Add { path, name } => {
            let canonical = path
                .canonicalize()
                .map_err(|error| anyhow::anyhow!("cannot resolve {}: {error}", path.display()))?;
            let label = name
                .clone()
                .unwrap_or_else(|| devmap_query::workspace::name_for(&canonical));
            let (added, written) =
                devmap_query::workspace::Workspace::update(&root, |workspace| {
                    workspace.add(label.clone(), canonical.clone())
                })?;
            let replaced = added?;
            if cli.json {
                emit_json(
                    cli,
                    &serde_json::json!({
                        "added": label,
                        "root": canonical,
                        "registry": written,
                        "replaced": replaced,
                    }),
                )?;
            } else {
                outln!(
                    "{} {label} -> {} ({})",
                    if replaced { "replaced" } else { "added" },
                    canonical.display(),
                    written.display()
                );
            }
        }
        WorkspaceAction::Remove { name } => {
            // Distinguished from success: a caller retrying a removal
            // should learn the name was never registered.
            //
            // The registry is rewritten unconditionally rather than
            // only when something was removed: the write is a rename of
            // identical bytes when nothing changed, and skipping it
            // would mean the "nothing to do" path took a different
            // route through the lock than the mutating one.
            let (removed, _) = devmap_query::workspace::Workspace::update(&root, |workspace| {
                workspace.remove(name)
            })?;
            if cli.json {
                emit_json(cli, &serde_json::json!({"removed": removed, "name": name}))?;
            } else if removed {
                outln!("removed {name}");
            } else {
                outln!("{name} is not registered");
            }
        }
        WorkspaceAction::List {
            allow_external_roots,
            check_freshness,
        } => {
            // Through the one guarded loader, as `search`, `links` and
            // `federate` are: read-only, symlinks refused, roots confined unless
            // the registry is trusted. Defaults to `GenerationOnly` so large
            // workspaces answer quickly; pass `--check-freshness` to walk each
            // working tree.
            let freshness = if *check_freshness {
                devmap_query::Freshness::WalkTree
            } else {
                devmap_query::Freshness::GenerationOnly
            };
            let workspace = open_own_registry(&root, *allow_external_roots, freshness)?;
            let rows = workspace.status_rows();
            let source_freshness = devmap_query::FederatedSourceFreshness::for_freshness(freshness);
            if cli.json {
                let repos: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "name": row.repo,
                            "root": row.root,
                            "db": row.db_path,
                            // Null rather than zero when there is no
                            // generation: "never indexed" and "indexed
                            // and empty" are different states, and one
                            // of the repositories here is the second.
                            "generation": row.generation,
                            "symbols": row.symbols,
                            "edges": row.edges,
                            "healthy": row.healthy,
                            "reason": row.degraded_reason,
                        })
                    })
                    .collect();
                let mut payload = serde_json::json!({
                    "repos": repos,
                    "registry_root": root,
                    "root_confinement": workspace.root_confinement,
                });
                if let Some(sf) = &source_freshness {
                    payload["source_freshness"] = serde_json::to_value(sf)?;
                }
                emit_json(cli, &payload)?;
                return Ok(());
            }
            if rows.is_empty() {
                outln!("no repositories registered ({})", root.display());
            }
            for row in &rows {
                // The store *file* existing says nothing about whether
                // it holds anything. One of these repositories has two
                // generations whose latest contains zero symbols, and
                // reporting that as "indexed" because the file is on
                // disk is the same error as a check that could not run
                // reporting as one that passed.
                let state = match row.generation {
                    Some(gen) => {
                        let stale_suffix = if row.healthy { "" } else { " (stale)" };
                        match (row.symbols, row.edges) {
                            (Some(symbols), Some(edges)) => {
                                format!("gen {gen}, {symbols} symbols, {edges} edges{stale_suffix}")
                            }
                            _ => format!("gen {gen}{stale_suffix}"),
                        }
                    }
                    None => format!(
                        "unavailable: {}",
                        row.degraded_reason.as_deref().unwrap_or("unknown")
                    ),
                };
                outln!("{:<16} {:<34} {}", row.repo, state, row.root);
            }
            if let Some(sf) = &source_freshness {
                outln!("source freshness not verified: {}", sf.reason);
            }
            if workspace.root_confinement.confined {
                outln!("roots confined: {}", workspace.root_confinement.reason);
            }
        }
        WorkspaceAction::Sync {
            workspace,
            allow_external_roots,
        } => {
            let opened = match workspace {
                Some(explicit) => devmap_query::OpenedWorkspace::from_manifest(
                    explicit,
                    &devmap_query::FederateOptions {
                        allow_external_roots: *allow_external_roots,
                        registry_owner: None,
                    },
                    devmap_query::Freshness::GenerationOnly,
                )?,
                None => open_own_registry(
                    &root,
                    *allow_external_roots,
                    devmap_query::Freshness::GenerationOnly,
                )?,
            };
            let report = devmap_query::sync_workspace_index(&opened)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&report)?)?;
            } else {
                outln!(
                    "synced {}/{} repo(s) ({} unchanged, {} degraded) -> {}",
                    report.repos_synced,
                    report.repos_total,
                    report.repos_unchanged,
                    report.repos_degraded.len(),
                    report.cache_path
                );
                for deg in &report.repos_degraded {
                    outln!("  degraded [{}] {}", deg.repo, deg.degraded_reason);
                }
                if report.root_confinement.confined {
                    outln!("roots confined: {}", report.root_confinement.reason);
                }
            }
        }
        WorkspaceAction::Search {
            query,
            budget,
            semantic,
            allow_external_roots,
        } => {
            let workspace = open_own_registry(
                &root,
                *allow_external_roots,
                devmap_query::Freshness::GenerationOnly,
            )?;
            let result = devmap_query::workspace_search(&workspace, query, *budget, *semantic)?;
            if cli.json {
                emit_json(cli, &serde_json::to_value(&result)?)?;
            } else {
                for entry in &result.items {
                    outln!(
                        "[{}] {}:{}  {}",
                        entry.repo,
                        entry.hit.file_path,
                        entry.hit.span.0,
                        entry.hit.symbol_name
                    );
                }
                outln!(
                    "{} repo(s) queried, {} shown of {}",
                    result.repos_queried,
                    result.shown,
                    result.total
                );
                // Never silent. A workspace answer assembled from a
                // subset is not a workspace answer.
                for missing in &result.unavailable {
                    outln!("  unavailable: {} — {}", missing.repo, missing.reason);
                }
                for stale in &result.stale {
                    outln!("  stale: {} — {}", stale.repo, stale.reason);
                }
                if let Some(confinement) = result.root_confinement.as_ref().filter(|c| c.confined) {
                    outln!("  roots confined: {}", confinement.reason);
                }
            }
        }
        WorkspaceAction::Links {
            allow_external_roots,
        } => {
            let workspace = open_own_registry(
                &root,
                *allow_external_roots,
                devmap_query::Freshness::GenerationOnly,
            )?;
            let devmap_query::workspace::LinkCandidates {
                links,
                coverage_gaps,
                stale,
                root_confinement,
            } = devmap_query::link_candidates(&workspace)?;
            if cli.json {
                // An object, not a bare array: the count and the set of
                // repositories considered are part of the answer, and a
                // reader seeing `[]` should be able to tell "no links"
                // from "no repositories were examined".
                emit_json(
                    cli,
                    &serde_json::json!({
                        "links": links,
                        "count": links.len(),
                        // What could not be examined. Never empty by
                        // omission: a store that would not open was skipped
                        // without a word, and the answer read as complete.
                        "coverage_gaps": coverage_gaps,
                        "stale": stale,
                        "root_confinement": root_confinement,
                        "repos_considered": workspace.repo_names(),
                    }),
                )?;
            } else {
                for link in &links {
                    match link.kind {
                        devmap_query::workspace::LinkKind::Import => outln!(
                            "{} {} -> {}  ({}; {})",
                            link.from_repo,
                            link.module_specifier,
                            link.to_repo,
                            link.from_file,
                            link.evidence
                        ),
                        devmap_query::workspace::LinkKind::EntryName => outln!(
                            "{} {} -> {} {}  (\"{}\"; {})",
                            link.from_repo,
                            link.from_symbol.as_deref().unwrap_or(&link.from_file),
                            link.to_repo,
                            link.to_symbol.as_deref().unwrap_or_default(),
                            link.module_specifier,
                            link.evidence
                        ),
                    }
                }
                outln!("{} candidate link(s)", links.len());
                for gap in &coverage_gaps {
                    outln!("  not examined: {} — {}", gap.repo, gap.reason);
                }
                for row in &stale {
                    outln!("  stale: {} — {}", row.repo, row.reason);
                }
                if let Some(confinement) = root_confinement.as_ref().filter(|c| c.confined) {
                    outln!("  roots confined: {}", confinement.reason);
                }
            }
        }
    }
    Ok(())
}

/// The registry `root` owns, opened through the one guarded loader — the
/// same one `devmap federate` uses — as that repository's own registry, so
/// its entries are trusted while Git does not track it.
fn open_own_registry(
    root: &std::path::Path,
    allow_external_roots: bool,
    freshness: devmap_query::Freshness,
) -> anyhow::Result<devmap_query::OpenedWorkspace> {
    devmap_query::OpenedWorkspace::from_manifest(
        &devmap_query::workspace::workspace_path(root),
        &devmap_query::FederateOptions {
            allow_external_roots,
            registry_owner: Some(root.to_path_buf()),
        },
        freshness,
    )
}

#[derive(Subcommand)]
pub(crate) enum WorkspaceAction {
    /// Register a repository in this workspace.
    Add {
        /// Repository root. Stored canonicalised, so the registry survives a
        /// caller with a different working directory.
        path: PathBuf,
        /// Label for results. Defaults to the directory name.
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a repository by name.
    Remove { name: String },
    /// List registered repositories and whether each has a readable store.
    List {
        /// Allow repository roots outside the registry's directory even when
        /// the registry is not trusted (tracked by Git, or Git could not say).
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
        /// Walk each repository's working tree to verify freshness against its
        /// indexed generation (slower on large workspaces).
        #[arg(long, default_value_t = false)]
        check_freshness: bool,
    },
    /// Build or incrementally refresh `.devmap/workspace_index.sqlite` beside
    /// the workspace registry for fast multi-repo `links` and `federate impact`
    /// queries.
    Sync {
        /// Path to multi-repo workspace.json (defaults to this repository's workspace.json).
        #[arg(long, value_parser = root_parser())]
        workspace: Option<PathBuf>,
        /// Allow repository roots outside the registry's directory even when
        /// the registry is not trusted (tracked by Git, or Git could not say).
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
    },
    /// Search every registered repository at once.
    Search {
        query: String,
        #[arg(short, long, default_value_t = 2000)]
        budget: u32,
        #[arg(long)]
        semantic: bool,
        /// Allow repository roots outside the registry's directory even when
        /// the registry is not trusted (tracked by Git, or Git could not say).
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
    },
    /// Imports in one repository that another repository declares the module
    /// for, or reaches through a Cargo `path` dependency. Candidates with
    /// evidence, not resolved edges.
    Links {
        /// Allow repository roots outside the registry's directory even when
        /// the registry is not trusted (tracked by Git, or Git could not say).
        #[arg(long, default_value_t = false)]
        allow_external_roots: bool,
    },
}
