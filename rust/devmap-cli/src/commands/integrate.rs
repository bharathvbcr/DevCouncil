use std::path::{Path, PathBuf};

use crate::cli::{default_root_hint, Cli};
use crate::output::emit_json;
use crate::{claude, hook, integrate};

#[derive(clap::Args)]
#[group(id = "Integrate")]
pub(crate) struct Args {
    /// Host to integrate.
    // The accepted names are clap's own, read off `integrate::Host`, so
    // this help cannot advertise a set the integrator does not accept —
    // which is what a hand-written list here did, naming three of six.
    #[arg(value_enum)]
    pub(crate) host: integrate::Host,
    /// Repository root (defaults to the current worktree; unused under
    /// `--scope user`).
    #[arg(long, default_value_os_t = default_root_hint())]
    pub(crate) project_root: PathBuf,
    /// Config scope to manage: `all` (default: user + project), `project`, or
    /// `user` (user-level MCP config only; skips guides, skills, hooks, and
    /// project files).
    #[arg(long, value_enum, default_value_t = integrate::IntegrateScope::All)]
    pub(crate) scope: integrate::IntegrateScope,
    /// Report what would change without writing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Exit non-zero when on-disk assets differ from the expected install.
    #[arg(long)]
    pub(crate) check: bool,
    /// Command path written into MCP entries. Unset: this binary.
    #[arg(long)]
    pub(crate) binary: Option<PathBuf>,
    /// Also register the servers named on stdin, in each host's own
    /// document shape: `{"servers": [{"name", "command", "args"?, "env"?,
    /// "cwd"?}]}`. `command` and `cwd` are absolute; `devmap` is reserved.
    /// DevCouncil and Waylode Connect pass their own servers this way.
    #[arg(long)]
    pub(crate) servers_stdin: bool,
    /// Register (or `--remove`) ONLY the servers passed via `--servers-stdin`:
    /// skip guides, skills, hooks, and DevMap's own server entry.
    #[arg(long, requires = "servers_stdin")]
    pub(crate) servers_only: bool,
    /// Take back what an apply registered instead of registering: remove
    /// `devmap` and the servers named on stdin from the host documents named by
    /// `--only-path`, leaving every other entry, key and comment. Guides,
    /// skills and hook files are not touched; the report names them. `--check`
    /// exits non-zero while anything is still registered; `--dry-run` reports
    /// without writing.
    #[arg(long, requires = "only_path")]
    pub(crate) remove: bool,
    /// A host document `--remove` may open. Repeatable; one apply's receipt
    /// names them. A document not listed is never read.
    #[arg(long, value_name = "PATH")]
    pub(crate) only_path: Vec<PathBuf>,
    /// Append a DevMap block to a hand-written `AGENTS.md` / `CLAUDE.md`
    /// (one with no marker), keeping its text byte for byte. Without it a
    /// hand-written guide is left alone. Once the block exists, later runs
    /// refresh only the block and need no flag.
    #[arg(long, conflicts_with = "remove")]
    pub(crate) adopt_guides: bool,
    /// Replace a Codex `.codex-plugin/plugin.json` or `hooks/hooks.json` that
    /// DevMap did not generate. The old file is first saved beside itself as
    /// `<name>.devcouncil-backup-<id>`. Without it such a file is left alone.
    #[arg(long, conflicts_with = "remove")]
    pub(crate) force: bool,
    /// Retire self-owned duplicate project assets when an enabled Claude plugin
    /// already provides them: removes a `--root <project_root>` entry from
    /// `.mcp.json` and unmodified receipt-verified DevMap skills from
    /// `.claude/skills/`. Custom `--db` / foreign `--root` pins and locally
    /// modified or unowned skills are never removed.
    #[arg(long, conflicts_with = "remove")]
    pub(crate) retire_duplicates: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        host,
        project_root,
        scope,
        dry_run,
        check,
        binary,
        servers_stdin,
        servers_only,
        remove,
        only_path,
        adopt_guides,
        force,
        retire_duplicates,
    } = args;
    if *remove {
        return run_remove(
            cli,
            *host,
            *scope,
            project_root,
            *dry_run,
            *check,
            *servers_stdin,
            *servers_only,
            only_path,
        );
    }
    run_integrate(
        cli,
        *host,
        *scope,
        project_root,
        *dry_run,
        *check,
        binary.as_deref(),
        *servers_stdin,
        *servers_only,
        if *adopt_guides {
            devmap_query::guides::HandWrittenGuides::Adopt
        } else {
            devmap_query::guides::HandWrittenGuides::Preserve
        },
        *force,
        *retire_duplicates,
    )
}

/// `integrate HOST --remove`: see [`integrate::remove_registered_in_scope`].
#[allow(clippy::too_many_arguments)]
fn run_remove(
    cli: &Cli,
    host: integrate::Host,
    scope: integrate::IntegrateScope,
    project_root: &Path,
    dry_run: bool,
    check: bool,
    servers_stdin: bool,
    servers_only: bool,
    only: &[PathBuf],
) -> anyhow::Result<()> {
    let mut names = if servers_only {
        Vec::new()
    } else {
        vec![crate::claude::MCP_SERVER_NAME.to_string()]
    };
    if servers_stdin {
        let bytes = hook::read_stdin_limited(integrate::MAX_SERVER_REQUEST_BYTES)?;
        names.extend(
            integrate::parse_server_request(&bytes)?
                .into_iter()
                .map(|spec| spec.name),
        );
    }
    let root = (scope != integrate::IntegrateScope::User).then_some(project_root);
    let removals =
        integrate::remove_registered_in_scope(host, scope, root, &names, only, dry_run, check)?;
    // Still registered after this run: only a run that wrote nothing leaves
    // entries behind it found.
    let pending = (dry_run || check) && removals.iter().any(|r| r.changed || !r.removed.is_empty());
    let retained = "guides, skills, agents, hook and plugin files are not removed by --remove: \
        AGENTS.md and CLAUDE.md are shared by every host, and the receipts \
        (.devcouncil-skills.json and .devcouncil-agents.json) list what to delete by hand";
    if cli.json {
        emit_json(
            cli,
            &serde_json::json!({
                "host": host.as_str(),
                "scope": scope.as_str(),
                "servers_only": servers_only,
                "removed": removals.iter().map(|r| serde_json::json!({
                    "path": r.path.display().to_string(),
                    "servers": r.removed,
                    "changed": r.changed,
                    "deleted": r.deleted,
                    "note": r.note,
                })).collect::<Vec<_>>(),
                "notes": [retained],
                "dry_run": dry_run,
                "check": check,
                "check_ok": !pending,
            }),
        )?;
    } else {
        outln!("integrate {} --remove:", host.as_str());
        for r in &removals {
            outln!("  {}: {:?} {}", r.path.display(), r.removed, r.note);
        }
        outln!("  note: {retained}");
    }
    if check && pending {
        anyhow::bail!("integrate --remove --check: servers are still registered");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_integrate(
    cli: &Cli,
    host: integrate::Host,
    scope: integrate::IntegrateScope,
    project_root: &Path,
    dry_run: bool,
    check: bool,
    binary: Option<&Path>,
    servers_stdin: bool,
    servers_only: bool,
    hand_written: devmap_query::guides::HandWrittenGuides,
    force: bool,
    retire_duplicates: bool,
) -> anyhow::Result<()> {
    // Read and validated before anything is written: a malformed request must
    // not leave DevMap's half applied and the caller's half missing.
    let servers = if servers_stdin {
        let bytes = hook::read_stdin_limited(integrate::MAX_SERVER_REQUEST_BYTES)?;
        integrate::parse_server_request(&bytes)?
    } else {
        Vec::new()
    };
    let (mut report, executable) = if scope == integrate::IntegrateScope::User {
        let executable = if servers_only {
            None
        } else {
            Some(claude::reachable_command(
                &std::env::current_exe()?,
                binary,
                None,
            )?)
        };
        let report = integrate::integrate_user_scope(
            host,
            executable.as_deref(),
            &servers,
            servers_only,
            dry_run,
            check,
        )?;
        (report, executable)
    } else if servers_only {
        let report = integrate::integrate_project_servers_only(
            host,
            project_root,
            &servers,
            dry_run,
            check,
        )?;
        (report, None)
    } else {
        // Absolute, canonical and outside the repository being configured: a
        // `devmap` file in that repository must never become the command a host
        // runs in every session.
        let executable =
            claude::reachable_command(&std::env::current_exe()?, binary, Some(project_root))?;
        let db = cli.db();
        let (map, map_rel, graph_rel, store_rel) = integrate_map_context(project_root, &db)?;
        let report = integrate::integrate_with_scope(
            host,
            scope,
            project_root,
            &executable,
            &map,
            &map_rel,
            &graph_rel,
            &store_rel,
            &servers,
            dry_run,
            check,
            hand_written,
            force,
            retire_duplicates,
        )?;
        (report, Some(executable))
    };
    // The warning `mcp_entry` prints on stderr, kept in the receipt's own
    // `notes` so a caller reading the JSON sees it too. It covers MCP entries
    // only. It is keyed on the documents as they stand after this run, not on
    // `changed`: an entry that was already current still breaks, and a removal
    // (`retire_beside_plugin`) leaves nothing to break.
    if let Some(executable) = &executable {
        let names_executable = |outcome: &integrate::McpMergeOutcome, project_scope: bool| {
            integrate::registered_devmap_command(host, &outcome.path, project_scope)
                .is_some_and(|command| command_names_executable(&command, executable))
        };
        let registered = report.global_mcp.iter().any(|o| names_executable(o, false))
            || report.project_mcp.iter().any(|o| names_executable(o, true));
        if let Some(warning) = claude::mcp_receipt_note(executable, registered) {
            report.notes.push(warning);
        }
    }
    if cli.json {
        emit_json(
            cli,
            &serde_json::json!({
                "host": host.as_str(),
                "scope": scope.as_str(),
                "servers_only": servers_only,
                "guides": report.guides.iter().map(|g| serde_json::json!({
                    "path": g.path.display().to_string(),
                    "disposition": g.disposition.as_str(),
                    "block": g.block,
                    "reason": g.disposition.reason(),
                })).collect::<Vec<_>>(),
                "skills_written": report.skills_written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skills_differing": report.skills_differing.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skills_retired": report.skills_retired.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skills_duplicate": report.skills_duplicate.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skills_needs_attention": report.skills_duplicate.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skills_withheld": report.skills_withheld.as_ref().map(|p| p.display().to_string()),
                "global_mcp": report.global_mcp.iter().map(|m| serde_json::json!({
                    "path": m.path.display().to_string(),
                    "changed": m.changed,
                    "removed_stale_db": m.removed_stale_db,
                    "needs_attention": m.needs_attention,
                    "note": m.note,
                })).collect::<Vec<_>>(),
                "project_mcp": report.project_mcp.iter().map(|m| serde_json::json!({
                    "path": m.path.display().to_string(),
                    "changed": m.changed,
                    "removed_stale_db": m.removed_stale_db,
                    "needs_attention": m.needs_attention,
                    "note": m.note,
                })).collect::<Vec<_>>(),
                "hooks": report.hooks.iter().map(|m| serde_json::json!({
                    "path": m.path.display().to_string(),
                    "changed": m.changed,
                    "needs_attention": m.needs_attention,
                    "note": m.note,
                })).collect::<Vec<_>>(),
                "servers": report.servers.iter().map(|m| serde_json::json!({
                    "path": m.path.display().to_string(),
                    "changed": m.changed,
                    "needs_attention": m.needs_attention,
                    "note": m.note,
                })).collect::<Vec<_>>(),
                "notes": report.notes,
                "kept_foreign": report.kept.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "dry_run": dry_run,
                "check": check,
                "check_ok": report.check_ok,
            }),
        )?;
    } else {
        outln!(
            "integrate {}:{}",
            host.as_str(),
            if dry_run {
                " dry-run"
            } else if check {
                " check"
            } else {
                ""
            }
        );
        for guide in &report.guides {
            if guide.changed()
                || !matches!(
                    guide.disposition,
                    devmap_query::guides::GuideDisposition::Unchanged
                )
            {
                outln!("  guide {}: {:?}", guide.path.display(), guide.disposition);
            }
        }
        if !report.skills_written.is_empty() {
            outln!("  skills wrote {}", report.skills_written.len());
        } else if !report.skills_differing.is_empty() {
            outln!("  skills differing {}", report.skills_differing.len());
        } else if !report.skills_retired.is_empty() {
            outln!("  skills retired {}", report.skills_retired.len());
        } else if let Some(plugin_skills) = &report.skills_withheld {
            outln!(
                "  skills withheld: the enabled plugin ships them at {}",
                plugin_skills.display()
            );
        }
        if !report.skills_duplicate.is_empty() {
            outln!("  skills needs_attention {}", report.skills_duplicate.len());
        }
        for mcp in report
            .global_mcp
            .iter()
            .chain(report.project_mcp.iter())
            .chain(report.hooks.iter())
            .chain(report.servers.iter())
        {
            outln!("  {}: {}", mcp.path.display(), mcp.note);
        }
        for note in &report.notes {
            outln!("  note: {note}");
        }
    }
    // Printed first, then refused: the report is what says which asset differs.
    if check && !report.check_ok {
        let has_claude_migration_issue = host == integrate::Host::Claude
            && (!report.skills_duplicate.is_empty()
                || report
                    .global_mcp
                    .iter()
                    .chain(report.project_mcp.iter())
                    .any(|m| m.needs_attention));
        if has_claude_migration_issue {
            anyhow::bail!(
                "integrate --check: incomplete Claude plugin migration; run \
                 `devmap migrate claude-plugin --apply`"
            );
        }
        anyhow::bail!("integrate --check: assets differ from the expected installation");
    }
    Ok(())
}

/// True when a registered `command` is `executable`, as written or resolved.
///
/// Only an absolute command is resolved: a bare `devmap` is looked up on
/// `PATH` by the host, never against this process's working directory.
fn command_names_executable(command: &str, executable: &Path) -> bool {
    let command = Path::new(command);
    command == executable
        || (command.is_absolute()
            && executable.is_absolute()
            && matches!(
                (command.canonicalize(), executable.canonicalize()),
                (Ok(a), Ok(b)) if a == b
            ))
}

/// Map context for integrate: prefer an on-disk repo map, else an empty shell
/// so guides still name the canonical relative paths.
fn integrate_map_context(
    project_root: &Path,
    db: &Path,
) -> anyhow::Result<(serde_json::Value, String, String, String)> {
    let map_path = devmap_extract::paths::repo_map_path(project_root);
    let graph_path = devmap_extract::paths::code_graph_path(project_root);
    let relative = |absolute: &Path| -> String {
        let text = absolute
            .trim_prefix(project_root)
            .to_string_lossy()
            .replace('\\', "/");
        text.trim_prefix("./").to_string()
    };
    let map_rel = relative(&map_path);
    let graph_rel = relative(&graph_path);
    let store_rel = relative(db);
    let map = if map_path.is_file() {
        let text = std::fs::read_to_string(&map_path)?;
        serde_json::from_str(&text).unwrap_or_else(|_| integrate::empty_map())
    } else {
        integrate::empty_map()
    };
    Ok((map, map_rel, graph_rel, store_rel))
}
