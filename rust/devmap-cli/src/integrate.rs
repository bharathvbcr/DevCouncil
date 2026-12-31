//! Host integration: global DevMap MCP registration and project assets.
//!
//! `devmap integrate <host>` (the hosts are [`Host`]'s variants):
//! - writes/refreshes marker-guarded guides and `.cursor/rules/devmap.mdc`
//! - installs the five embedded DevMap skills into the host's skill layout
//! - registers `devmap mcp` (no `--db`) in the global Cursor / Claude configs,
//!   except that Claude's user-scope entry is withheld — and an owned unpinned
//!   one removed — while the enabled Dev Map plugin registers the same server
//! - rewrites per-project owned entries to `--root <abs>` (belt-and-braces;
//!   insufficient for multi-tab Cursor — callers must still pass `repo_path`),
//!   except that Claude's project `.mcp.json` gets the same withholding as its
//!   user-scope entry while the plugin is enabled
//! - with `--servers-stdin`, registers a caller's servers (DevCouncil's
//!   `devcouncil`) in each host's project document via [`register_server`]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Map, Value};

use crate::claude::{self, CURSOR_HOOKS_MARKER, MCP_SERVER_NAME};
use crate::skills;

/// A host `devmap integrate` can configure.
///
/// The variants are the single list of *names*: clap derives the positional's
/// accepted values and its `--help` from them, and [`Host::parse`] and the
/// refusal it returns are generated from the same list, so none of the three
/// can advertise a host the others do not accept.
///
/// A new host still needs its arm in each match below — that is per-host
/// behaviour, and the compiler asks for it. What it no longer needs is for
/// anyone to remember a list of names written somewhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Host {
    Cursor,
    Claude,
    Codex,
    /// Google Antigravity CLI. Reads `.agents/mcp_config.json`, the same
    /// `mcpServers` document shape Cursor and Claude use, and shares
    /// `.agents/skills` with Codex.
    Antigravity,
    /// OpenCode. Reads `opencode.json` at the repository root — a *user-owned*
    /// file, not a dot-directory this tool owns — under an `mcp` key whose
    /// entries name the program as an argv array rather than command+args.
    // clap's default rename would spell this `open-code`; the host is one word.
    #[value(name = "opencode")]
    OpenCode,
    /// Warp / Oz. Reads `.devcouncil/integrations/warp-mcp.json`, a file
    /// DevCouncil writes and passes explicitly via `oz agent run --mcp`, so
    /// the document is a bare server map with no wrapper key.
    Warp,
}

impl Host {
    /// Parse a host name, for callers holding a string rather than a parsed
    /// argument. `devmap integrate` itself gets its `Host` from clap.
    ///
    /// Acceptance and refusal are both generated from the variant list, so the
    /// message cannot name a set of hosts the parser does not accept — the way
    /// the `--help` text came to promise three of six.
    ///
    /// Retained, not wired: since the positional is typed, the only in-tree
    /// caller is the test below. The attribute states that rather than letting
    /// a blanket allow hide a later unwiring.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        <Self as clap::ValueEnum>::from_str(name, false).map_err(|_| {
            anyhow!(
                "unsupported host {name:?}; expected {}",
                Self::accepted_names()
            )
        })
    }

    /// The accepted names as prose: `a, b, or c`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn accepted_names() -> String {
        let names: Vec<&str> = <Self as clap::ValueEnum>::value_variants()
            .iter()
            .map(|host| host.as_str())
            .collect();
        match names.as_slice() {
            // Unreachable while the enum has variants, but a refusal that had
            // nothing to name must say so rather than trail off after "expected".
            [] => "no host: this build accepts none".to_string(),
            [only] => (*only).to_string(),
            [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
        }
    }

    /// The canonical name of this host, as typed on the command line.
    ///
    /// Tied to clap's own accepted values by a test below. DevCouncil's Go host
    /// keeps no copy of this list: it passes host names through to `devmap
    /// integrate`, whose refusal of an unknown one prints clap's list.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
            Self::Warp => "warp",
        }
    }

    /// Every supported host in canonical declaration order.
    pub(crate) fn all() -> &'static [Self] {
        <Self as clap::ValueEnum>::value_variants()
    }

    pub(crate) fn skill_destinations(self) -> &'static [&'static str] {
        match self {
            Self::Cursor => &[".cursor/skills"],
            Self::Claude => &[".claude/skills"],
            // Antigravity and Warp read the same `.agents/skills` tree Codex does.
            Self::Codex | Self::Antigravity | Self::Warp => &[".agents/skills"],
            Self::OpenCode => &[".opencode/skills"],
        }
    }
}

/// Which config scope `devmap integrate` targets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum IntegrateScope {
    /// Both user-level and project-level host assets (default).
    #[default]
    All,
    /// Project-level assets only (skips user-level configs).
    Project,
    /// User-level MCP config only (skips guides, skills, hooks, and project configs).
    User,
}

impl IntegrateScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

#[derive(Debug, Default)]
pub struct IntegrateReport {
    pub guides: Vec<devmap_query::guides::GuideOutcome>,
    pub skills_written: Vec<PathBuf>,
    pub skills_differing: Vec<PathBuf>,
    /// Duplicate project skill copies removed by `--retire-duplicates`.
    pub skills_retired: Vec<PathBuf>,
    /// Duplicate project skill copies left on disk beside an enabled plugin
    /// (either because `--retire-duplicates` was not passed, or because they
    /// are locally modified or unowned).
    pub skills_duplicate: Vec<PathBuf>,
    /// The enabled plugin's skills directory, when its skills stood in for the
    /// project copy and nothing was installed or checked here.
    pub skills_withheld: Option<PathBuf>,
    pub global_mcp: Vec<McpMergeOutcome>,
    pub project_mcp: Vec<McpMergeOutcome>,
    pub hooks: Vec<McpMergeOutcome>,
    /// The caller's servers from `--servers-stdin`, one outcome each.
    pub servers: Vec<McpMergeOutcome>,
    pub notes: Vec<String>,
    /// Files DevMap left alone because it did not generate them, or because
    /// they were edited since, so its own asset is not installed there.
    pub kept: Vec<PathBuf>,
    /// Under `--check`, whether every asset already matched. The report is
    /// returned either way, so a caller can see *which* file differs.
    pub check_ok: bool,
}

impl IntegrateReport {
    /// Every path this report says an apply has already changed on disk.
    fn written_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .guides
            .iter()
            .filter(|g| g.changed())
            .map(|g| g.path.clone())
            .collect();
        paths.extend(self.skills_written.iter().cloned());
        paths.extend(
            self.global_mcp
                .iter()
                .chain(&self.project_mcp)
                .chain(&self.hooks)
                .chain(&self.servers)
                .filter(|m| m.changed)
                .map(|m| m.path.clone()),
        );
        paths
    }

    /// `err` with the list of what this apply had already written, if anything.
    fn stopped_part_way(&self, err: anyhow::Error) -> anyhow::Error {
        let written = self.written_paths();
        if written.is_empty() {
            return err;
        }
        err.context(format!(
            "apply stopped part-way; already written: {}",
            written
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpMergeOutcome {
    pub path: PathBuf,
    pub changed: bool,
    pub removed_stale_db: bool,
    pub needs_attention: bool,
    pub note: String,
}

/// Apply (or check / dry-run) DevMap host assets for one repository.
///
/// An apply is planned in full before it writes: every document, guide and
/// skill destination is examined by the same code in its read-only mode, so a
/// document that refuses (JSON with comments, an unparseable TOML, a layout the
/// editor cannot change without loss) stops the run with nothing written. A
/// failure after that point — a full disk, a file that changed underneath — is
/// reported with the list of what had already been written, because the
/// receipt of a half-applied install is the only way to put it back.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn integrate(
    host: Host,
    project_root: &Path,
    executable: &Path,
    map: &Value,
    map_rel: &str,
    graph_rel: &str,
    store_rel: &str,
    servers: &[ServerSpec],
    dry_run: bool,
    check: bool,
    hand_written: devmap_query::guides::HandWrittenGuides,
    force: bool,
) -> anyhow::Result<IntegrateReport> {
    integrate_with_scope(
        host,
        IntegrateScope::All,
        project_root,
        executable,
        map,
        map_rel,
        graph_rel,
        store_rel,
        servers,
        dry_run,
        check,
        hand_written,
        force,
        false,
    )
}

/// Apply (or check / dry-run) DevMap host assets for one repository under
/// `scope` (`All` or `Project`). For `IntegrateScope::User`, call
/// [`integrate_user_scope`].
#[allow(clippy::too_many_arguments)]
pub fn integrate_with_scope(
    host: Host,
    scope: IntegrateScope,
    project_root: &Path,
    executable: &Path,
    map: &Value,
    map_rel: &str,
    graph_rel: &str,
    store_rel: &str,
    servers: &[ServerSpec],
    dry_run: bool,
    check: bool,
    hand_written: devmap_query::guides::HandWrittenGuides,
    force: bool,
    retire_duplicates: bool,
) -> anyhow::Result<IntegrateReport> {
    if scope == IntegrateScope::User {
        return integrate_user_scope(
            host,
            Some(executable),
            servers,
            false,
            dry_run,
            check,
            force,
        );
    }
    let writes = !dry_run && !check;
    if writes {
        integrate_with_scope(
            host,
            scope,
            project_root,
            executable,
            map,
            map_rel,
            graph_rel,
            store_rel,
            servers,
            true,
            false,
            hand_written,
            force,
            retire_duplicates,
        )
        .context("nothing was written: the plan was refused")?;
    }
    let mut report = IntegrateReport::default();
    match integrate_into(
        host,
        scope,
        project_root,
        executable,
        map,
        map_rel,
        graph_rel,
        store_rel,
        servers,
        dry_run,
        check,
        hand_written,
        force,
        retire_duplicates,
        &mut report,
    ) {
        Ok(()) => Ok(report),
        Err(err) if writes => Err(report.stopped_part_way(err)),
        Err(err) => Err(err),
    }
}

/// Register only the caller's `--servers-stdin` entries into `host`'s project
/// document, skipping guides, skills, hooks, and DevMap's own server entry.
pub fn integrate_project_servers_only(
    host: Host,
    project_root: &Path,
    servers: &[ServerSpec],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<IntegrateReport> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("project root {}", project_root.display()))?;
    for spec in servers {
        register_server(host, &root, spec, true)?;
    }
    let mut report = IntegrateReport::default();
    for spec in servers {
        report
            .servers
            .push(register_server(host, &root, spec, dry_run || check)?);
    }
    report.check_ok = !report.servers.iter().any(|m| m.changed);
    Ok(report)
}

/// Register user-level MCP configuration for `host` (no project root or DevMap
/// store required). Refuses `Host::Warp`, which has no user-level config.
pub fn integrate_user_scope(
    host: Host,
    executable: Option<&Path>,
    servers: &[ServerSpec],
    servers_only: bool,
    dry_run: bool,
    check: bool,
    force: bool,
) -> anyhow::Result<IntegrateReport> {
    let writes = !dry_run && !check;
    if writes {
        integrate_user_scope(host, executable, servers, servers_only, true, false, force)
            .context("nothing was written: the plan was refused")?;
    }
    let mut report = IntegrateReport::default();
    match integrate_user_scope_into(
        host,
        executable,
        servers,
        servers_only,
        dry_run,
        check,
        force,
        &mut report,
    ) {
        Ok(()) => Ok(report),
        Err(err) if writes => Err(report.stopped_part_way(err)),
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn integrate_user_scope_into(
    host: Host,
    executable: Option<&Path>,
    servers: &[ServerSpec],
    servers_only: bool,
    dry_run: bool,
    check: bool,
    force: bool,
    report: &mut IntegrateReport,
) -> anyhow::Result<()> {
    let home = dirs_home()?;
    let (user_path, user_doc) = host.user_document(&home).ok_or_else(|| {
        anyhow!(
            "{}: host has no user-level MCP configuration; use --scope project",
            host.as_str()
        )
    })?;
    let mut plugin_kept = false;
    let mut skills_check_ok = true;

    if !servers_only {
        let exe = executable.ok_or_else(|| {
            anyhow!("internal error: devmap executable is required when --servers-only is unset")
        })?;
        let plugin_registration = if host == Host::Claude {
            let install = claude::claude_plugin_install(&home);
            let registration = claude_plugin_registration(&install);
            if registration.is_none() {
                for error in install.record_error.iter().chain(&install.load_error) {
                    report.notes.push(format!(
                        "claude: could not tell whether the Dev Map plugin registers devmap \
                         ({error}); the user-scope entry was managed as if it does not"
                    ));
                }
            }
            registration
        } else {
            None
        };
        let outcome = merge_user_scope_devmap_doc(
            host,
            &user_path,
            &user_doc,
            exe,
            None,
            plugin_registration.as_deref(),
            false,
            dry_run || check,
        )?;
        report.global_mcp.push(outcome);

        if host == Host::Antigravity {
            let user_assets =
                sync_antigravity_user_assets(&home, exe, dry_run, check, force, report)?;
            plugin_kept |= user_assets.kept;
            skills_check_ok &= user_assets.skills_check_ok;
        }
    }

    for spec in servers {
        report
            .servers
            .push(register_user_server(host, &home, spec, dry_run || check)?);
    }

    let skills_dirty = !report.skills_differing.is_empty() || !report.skills_duplicate.is_empty();
    let mcp_dirty = report
        .global_mcp
        .iter()
        .chain(report.hooks.iter())
        .chain(report.servers.iter())
        .any(|m| m.changed || m.needs_attention);
    report.check_ok = !(skills_dirty || mcp_dirty || !skills_check_ok || plugin_kept);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn integrate_into(
    host: Host,
    scope: IntegrateScope,
    project_root: &Path,
    executable: &Path,
    map: &Value,
    map_rel: &str,
    graph_rel: &str,
    store_rel: &str,
    servers: &[ServerSpec],
    dry_run: bool,
    check: bool,
    hand_written: devmap_query::guides::HandWrittenGuides,
    force: bool,
    retire_duplicates: bool,
    report: &mut IntegrateReport,
) -> anyhow::Result<()> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("project root {}", project_root.display()))?;

    // Every caller server is planned before DevMap writes anything: a
    // document that refuses the caller's entry must not leave DevMap's half
    // applied and the caller's missing.
    for spec in servers {
        register_server(host, &root, spec, true)?;
    }

    // Guides go through the one planner the writer uses, so a `--check` and
    // an apply cannot disagree about what a file's markers mean. A plan
    // reports only what an apply would change or what needs a person; an
    // apply reports every file it considered.
    let pass = if dry_run || check {
        devmap_query::guides::GuidePass::Plan
    } else {
        devmap_query::guides::GuidePass::Write
    };
    let mut guides = devmap_query::guides::agent_guides(
        &root,
        map,
        map_rel,
        graph_rel,
        store_rel,
        hand_written,
        pass,
    )?;
    if pass == devmap_query::guides::GuidePass::Plan {
        guides.retain(|g| g.changed() || g.needs_attention());
    }
    report.guides = guides;

    // A host with no documented project skill directory installs no skills.
    // That is a state, not a malformed request: the installer's 1-16
    // destination bound guards against a caller passing nonsense, and handing
    // it an empty slice to mean "nowhere" tripped that guard instead.
    // Vacuously satisfied where nothing is installed: a check that had no
    // destinations to inspect must not report the same failure as one that
    // inspected a destination and found it wrong.
    // Claude Code's record of the Dev Map plugin, read once: the skills and
    // the server registration below both defer to what it already provides.
    let claude_install = match host {
        Host::Claude => Some(claude::claude_plugin_install(&dirs_home()?)),
        _ => None,
    };

    let mut skills_check_ok = true;
    let plugin_skills = claude_install.as_ref().and_then(claude_plugin_skills);
    if host.skill_destinations().is_empty() {
        report.notes.push(format!(
            "{}: no project skill directory is documented for this host; \
             skills were not installed",
            host.as_str()
        ));
    } else if let Some(plugin_skills) = plugin_skills {
        // An enabled plugin that ships the skills makes a project copy a second
        // listing of each: Claude Code names them `devmap-impact` and
        // `devmap:devmap-impact` and puts both in every session's prompt.
        // Default runs are non-destructive and mark stranded copies as
        // `needs_attention`; `--retire-duplicates` removes receipt-verified
        // unmodified copies and leaves locally modified or unowned ones with a
        // warning.
        report.notes.push(format!(
            "claude: project skills not installed: the enabled Dev Map plugin ships them at {}, \
             and Claude Code would list both copies",
            plugin_skills.display()
        ));
        if retire_duplicates {
            let retire_report =
                skills::retire_plugin_skills(&root, host.skill_destinations(), dry_run || check)?;
            if !retire_report.retired.is_empty() {
                let names: Vec<String> = retire_report
                    .retired
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                if dry_run || check {
                    report.skills_differing.extend(retire_report.retired);
                    report.notes.push(format!(
                        "claude: would retire {} duplicate project skill file(s) beside the \
                         enabled plugin: {}",
                        names.len(),
                        names.join(", ")
                    ));
                } else {
                    report.skills_retired = retire_report.retired;
                    report.notes.push(format!(
                        "claude: retired {} duplicate project skill file(s) beside the enabled \
                         plugin: {}",
                        names.len(),
                        names.join(", ")
                    ));
                }
            }
            if !retire_report.kept.is_empty() {
                let kept_names: Vec<String> = retire_report
                    .kept
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                report.notes.push(format!(
                    "claude: {} duplicate project skill file(s) beside the enabled plugin are \
                     locally modified or unowned (not matching .devcouncil-skills.json) and were \
                     left unchanged by --retire-duplicates; review or delete them by hand: {}",
                    kept_names.len(),
                    kept_names.join(", ")
                ));
                report.skills_duplicate = retire_report.kept;
            }
        } else {
            let earlier = skills::find_duplicate_plugin_skills(&root, host.skill_destinations())?;
            if !earlier.is_empty() {
                let earlier_names: Vec<String> = earlier
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                // Default integrate never removes skills, so an earlier install's
                // copies stay loaded beside the plugin's until retired or deleted.
                report.notes.push(format!(
                    "claude: {} project skill file(s) from an earlier install are still listed \
                     beside the plugin's copies; run `devmap integrate claude \
                     --retire-duplicates` (or `devcouncil integrate claude --apply \
                     --retire-duplicates`), or delete them by hand: {}",
                    earlier.len(),
                    earlier_names.join(", ")
                ));
                report.skills_duplicate = earlier;
            }
        }
        report.skills_withheld = Some(plugin_skills);
    } else if host == Host::Codex && retire_duplicates {
        // Codex's self-contained `.codex-plugin/skills/` ships the same 5 skills;
        // when `--retire-duplicates` is requested, skip writing `.agents/skills`
        // and retire any receipt-verified unmodified copies there.
        let retire_report =
            skills::retire_plugin_skills(&root, host.skill_destinations(), dry_run || check)?;
        if !retire_report.retired.is_empty() {
            let names: Vec<String> = retire_report
                .retired
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            if dry_run || check {
                report.skills_differing.extend(retire_report.retired);
                report.notes.push(format!(
                    "codex: would retire {} duplicate project skill file(s) beside \
                     .codex-plugin/skills: {}",
                    names.len(),
                    names.join(", ")
                ));
            } else {
                report.skills_retired = retire_report.retired;
                report.notes.push(format!(
                    "codex: retired {} duplicate project skill file(s) beside \
                     .codex-plugin/skills: {}",
                    names.len(),
                    names.join(", ")
                ));
            }
        }
        if !retire_report.kept.is_empty() {
            let kept_names: Vec<String> = retire_report
                .kept
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            report.notes.push(format!(
                "codex: {} duplicate project skill file(s) beside .codex-plugin/skills are \
                 locally modified or unowned (not matching .devcouncil-skills.json) and were \
                 left unchanged by --retire-duplicates: {}",
                kept_names.len(),
                kept_names.join(", ")
            ));
            report.skills_duplicate = retire_report.kept;
        }
        report.skills_withheld = Some(root.join(".codex-plugin").join("skills"));
    } else {
        let skill_report =
            skills::install_devmap_skills(&root, host.skill_destinations(), dry_run, check)?;
        report.skills_written = skill_report.written;
        report.skills_differing = skill_report.differing;
        skills_check_ok = skill_report.check_ok;
    }

    // An enabled Dev Map plugin already registers `devmap` for Claude Code. A
    // user- or project-scope entry beside it is a second server for the same
    // host: Claude Code collapses same-named servers only across its own
    // scopes, and drops a plugin server only when another has the same
    // command, which the absolute path these entries carry never matches.
    // Writing either one is what kept bringing the duplicate back.
    let plugin_registration = match &claude_install {
        Some(install) => {
            let registration = claude_plugin_registration(install);
            if registration.is_none() {
                // Unknown is not "no plugin": say the writes rest on it.
                for error in install.record_error.iter().chain(&install.load_error) {
                    report.notes.push(format!(
                        "claude: could not tell whether the Dev Map plugin registers devmap \
                         ({error}); the user- and project-scope entries were managed as if it \
                         does not"
                    ));
                }
            }
            registration
        }
        None => None,
    };

    if scope != IntegrateScope::Project {
        let home = dirs_home()?;
        if let Some((user_path, user_doc)) = host.user_document(&home) {
            let claude_root = (host == Host::Claude).then_some(root.as_path());
            let outcome = merge_user_scope_devmap_doc(
                host,
                &user_path,
                &user_doc,
                executable,
                claude_root,
                plugin_registration.as_deref(),
                retire_duplicates,
                dry_run || check,
            )?;
            report.global_mcp.push(outcome);
        }
    }

    if host == Host::Codex {
        report.notes.push(
            "Codex hooks require trust via `/hooks` after install (hash-based; \
             regenerating hooks re-requires trust)"
                .into(),
        );
    }

    // Hosts whose project document this module owns end-to-end. Cursor and
    // Claude are handled by the `mcpServers` merge further down, which also
    // reaches their user-level files.
    if let Some(outcome) = merge_host_mcp(host, &root, executable, dry_run || check)? {
        report.project_mcp.push(outcome);
    }

    // OpenCode has no hooks document: it loads an ES module named in
    // `opencode.json`. Warp is absent here on purpose — it documents no
    // project hook mechanism.
    if host == Host::OpenCode {
        report
            .hooks
            .extend(merge_opencode_plugin(&root, executable, dry_run || check)?);
    }

    if host == Host::Cursor {
        let path = root.join(".cursor").join("hooks.json");
        let outcome = merge_cursor_hooks(&path, executable, dry_run || check)?;
        report.hooks.push(outcome);
    }

    let mut plugin_kept = false;
    if host == Host::Antigravity {
        let project_sidecar = root
            .join(".agents")
            .join("sidecars")
            .join("devmap")
            .join("sidecar.json");
        let project_assets = write_antigravity_sidecar_manifest(
            &project_sidecar,
            executable,
            Some(&root),
            dry_run || check,
            force,
        )?;
        plugin_kept |= !project_assets.kept.is_empty();
        report.kept.extend(project_assets.kept.iter().cloned());
        report.hooks.extend(project_assets.outcomes);
        for path in &project_assets.kept {
            report.notes.push(format!(
                "antigravity: {} was not generated by DevMap and was left unchanged; \
                 --force saves it beside itself and replaces it",
                path.display()
            ));
        }

        if scope != IntegrateScope::Project {
            let home = dirs_home()?;
            let user_assets =
                sync_antigravity_user_assets(&home, executable, dry_run, check, force, report)?;
            plugin_kept |= user_assets.kept;
            skills_check_ok &= user_assets.skills_check_ok;
        }
    }

    if host == Host::Codex {
        let plugin_dir = root.join(".codex-plugin");
        let hooks_dir = root.join("hooks");
        let assets = write_codex_plugin_assets(
            &plugin_dir,
            &hooks_dir,
            executable,
            dry_run || check,
            force,
        )?;
        plugin_kept |= !assets.kept.is_empty();
        report.kept.extend(assets.kept.iter().cloned());
        report.hooks.extend(assets.outcomes);
        // The Go host records an outcome's note as "unchanged"; report.notes is
        // what it copies into its receipt, so the refusal is said there too.
        for path in &assets.kept {
            report.notes.push(format!(
                "codex: {} was not generated by DevMap and was left unchanged, so DevMap's \
                 Codex plugin is not installed; --force saves it beside itself and replaces it",
                path.display()
            ));
        }
        if !retire_duplicates && assets.kept.is_empty() {
            report.notes.push(
                "codex: .codex-plugin/skills ships the bundled plugin skills beside \
                 .agents/skills; pass --retire-duplicates to retire unmodified .agents/skills \
                 copies if Codex lists duplicate skills"
                    .into(),
            );
        }
    }

    // Clean stale `--db` registrations, then offer `--root` when the project
    // has no DevMap entry. `--root` is insufficient for multi-tab Cursor. A
    // document the host loads is instead kept clear of `devmap` while the
    // enabled plugin registers it.
    for site in project_mcp_sites(host, &root) {
        if let (true, Some(plugin_mcp)) = (site.loaded, &plugin_registration) {
            report.project_mcp.push(retire_beside_plugin(
                &site.path,
                plugin_mcp,
                "project-scope",
                Some(&root),
                retire_duplicates,
                dry_run || check,
            )?);
            continue;
        }
        if let Some(outcome) = clean_project_mcp(&site.path, executable, dry_run || check)? {
            report.project_mcp.push(outcome);
            continue;
        }
        if site.loaded {
            if let Some(outcome) = offer_project_mcp(&site.path, executable, dry_run || check)? {
                report.project_mcp.push(outcome);
            }
        }
    }

    // The caller's servers go into the same project document, through the
    // same per-host table, as DevMap's own entry.
    for spec in servers {
        report
            .servers
            .push(register_server(host, &root, spec, dry_run || check)?);
    }

    let guides_dirty = report
        .guides
        .iter()
        .any(|g| g.changed() || g.needs_attention());
    let skills_dirty = !report.skills_differing.is_empty() || !report.skills_duplicate.is_empty();
    let mcp_dirty = report
        .global_mcp
        .iter()
        .chain(report.project_mcp.iter())
        .chain(report.hooks.iter())
        .chain(report.servers.iter())
        .any(|m| m.changed || m.needs_attention);
    report.check_ok =
        !(guides_dirty || skills_dirty || mcp_dirty || !skills_check_ok || plugin_kept);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_user_scope_devmap_doc(
    host: Host,
    user_path: &Path,
    user_doc: &HostMcpDoc,
    executable: &Path,
    claude_root: Option<&Path>,
    plugin_registration: Option<&Path>,
    retire_duplicates: bool,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    match host {
        Host::Claude => match plugin_registration {
            Some(plugin_mcp) => retire_beside_plugin(
                user_path,
                plugin_mcp,
                "user-scope",
                claude_root,
                retire_duplicates,
                read_only,
            ),
            None => merge_global_mcp_for_project(user_path, executable, claude_root, read_only),
        },
        Host::Cursor => merge_global_mcp(user_path, executable, read_only),
        Host::Antigravity => merge_antigravity_global_mcp(user_path, executable, read_only),
        Host::Codex => merge_codex_mcp(user_path, executable, read_only),
        Host::OpenCode => {
            let standard = claude::mcp_entry(executable, None, None)?;
            let command = standard
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("mcp entry has no command"))?;
            let args = standard
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .cloned();
            let entry = argv_entry(command, args, None);
            merge_user_json_server(user_path, user_doc, MCP_SERVER_NAME, entry, read_only)
        }
        Host::Warp => unreachable!("Host::Warp has no user_document"),
    }
}

/// One per-project `mcpServers` document the merge inspects.
struct ProjectMcpSite {
    path: PathBuf,
    /// Whether the host loads this document. Only a loaded one is offered a
    /// new entry, and only a loaded one duplicates an enabled plugin.
    loaded: bool,
}

fn project_mcp_sites(host: Host, root: &Path) -> Vec<ProjectMcpSite> {
    let site = |path: PathBuf, loaded: bool| ProjectMcpSite { path, loaded };
    match host {
        Host::Cursor => vec![site(root.join(".cursor").join("mcp.json"), true)],
        // Claude Code documents `<root>/.mcp.json` as its only project-scope
        // file. `<root>/.claude/mcp.json` is named nowhere, so creating one
        // left a file no host reads; an entry already there is still cleaned
        // of a stale `--db`, but nothing new is written to it.
        Host::Claude => vec![
            site(root.join(".mcp.json"), true),
            site(root.join(".claude").join("mcp.json"), false),
        ],
        // The three below are written by `host_mcp_document`, which knows each
        // one's container key and entry shape. They are deliberately absent
        // here: this list feeds the `mcpServers` merge, and two of them do not
        // use that key at all.
        Host::Codex | Host::Antigravity | Host::OpenCode | Host::Warp => Vec::new(),
    }
}

/// How a host's project document is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocFormat {
    Json,
    /// Codex. Written by [`merge_toml_server`], which keeps every byte
    /// outside the one table it owns.
    Toml,
}

/// Where one host keeps its project server list, and how that document is
/// shaped.
///
/// This is the one table of per-host documents. DevCouncil's Go host used to
/// carry a copy for the server it registers, pinned to this one by a test that
/// parsed this file; it now hands its server to `devmap integrate
/// --servers-stdin` instead, so both servers are written from here.
///
/// The shapes are load-bearing: Antigravity nests servers under `mcpServers`,
/// OpenCode under `mcp` with argv-array entries, Warp's file *is* the server
/// map, and Codex is TOML under `mcp_servers`.
/// Default localhost Streamable HTTP endpoint served by the Antigravity
/// DevMap sidecar (`antigravity/sidecars/devmap/sidecar.json`).
pub const ANTIGRAVITY_MCP_URL: &str = "http://127.0.0.1:9095/mcp";

const ANTIGRAVITY_SIDECAR_SPEC: &str =
    include_str!("../../../antigravity/sidecars/devmap/sidecar.json");

pub(crate) struct HostMcpDoc {
    /// Path relative to the repository root.
    pub(crate) rel: &'static str,
    pub(crate) format: DocFormat,
    /// Key the server map lives under, or `None` when the document root is it.
    pub(crate) container: Option<&'static str>,
    /// Extra top-level keys to establish when creating the file.
    preamble: &'static [(&'static str, &'static str)],
    /// Whether entries name the program as an argv array (`command: [...]`)
    /// instead of `command` + `args`.
    argv_form: bool,
    /// Whether the host honours a `cwd` key on an entry. Antigravity resolves
    /// relative paths against its own working directory, and Codex documents
    /// `cwd` for stdio servers; the others name no such key.
    accepts_cwd: bool,
    /// Whether [`merge_host_mcp`] writes DevMap's own entry here. Cursor and
    /// Claude carry it through [`offer_project_mcp`], which also withholds it
    /// beside the enabled plugin, and Codex in the user-level config.
    carries_devmap: bool,
    /// Streamable HTTP endpoint URL for hosts backed by a local HTTP sidecar
    /// with stdio fallback (Antigravity).
    http_endpoint: Option<&'static str>,
}

impl Host {
    /// The project-scoped server document this host reads.
    pub(crate) fn project_document(self) -> HostMcpDoc {
        let json = |rel, container| HostMcpDoc {
            rel,
            format: DocFormat::Json,
            container,
            preamble: &[],
            argv_form: false,
            accepts_cwd: false,
            carries_devmap: false,
            http_endpoint: None,
        };
        match self {
            Self::Cursor => json(".cursor/mcp.json", Some("mcpServers")),
            Self::Claude => json(".mcp.json", Some("mcpServers")),
            // Read by Codex for trusted projects only; the user-level
            // `~/.codex/config.toml` is where DevMap's own entry goes.
            Self::Codex => HostMcpDoc {
                format: DocFormat::Toml,
                accepts_cwd: true,
                ..json(".codex/config.toml", Some("mcp_servers"))
            },
            Self::Antigravity => HostMcpDoc {
                accepts_cwd: true,
                carries_devmap: true,
                http_endpoint: Some(ANTIGRAVITY_MCP_URL),
                ..json(".agents/mcp_config.json", Some("mcpServers"))
            },
            Self::OpenCode => HostMcpDoc {
                // OpenCode validates against this schema; a file created
                // without it loses editor completion for every other key.
                preamble: &[("$schema", "https://opencode.ai/config.json")],
                argv_form: true,
                carries_devmap: true,
                ..json("opencode.json", Some("mcp"))
            },
            Self::Warp => HostMcpDoc {
                carries_devmap: true,
                ..json(".devcouncil/integrations/warp-mcp.json", None)
            },
        }
    }

    /// The project document that carries DevMap's own entry, if this host has
    /// one written by [`merge_host_mcp`].
    fn mcp_document(self) -> Option<HostMcpDoc> {
        Some(self.project_document()).filter(|doc| doc.carries_devmap)
    }

    /// The user-level server document this host reads, when it has one.
    pub(crate) fn user_document(self, home: &Path) -> Option<(PathBuf, HostMcpDoc)> {
        let json = |rel, container| HostMcpDoc {
            rel,
            format: DocFormat::Json,
            container,
            preamble: &[],
            argv_form: false,
            accepts_cwd: false,
            carries_devmap: false,
            http_endpoint: None,
        };
        match self {
            Self::Cursor => Some((
                home.join(".cursor").join("mcp.json"),
                json("~/.cursor/mcp.json", Some("mcpServers")),
            )),
            Self::Claude => Some((
                claude::claude_global_config(home),
                json("~/.claude.json", Some("mcpServers")),
            )),
            Self::Codex => Some((
                home.join(".codex").join("config.toml"),
                HostMcpDoc {
                    format: DocFormat::Toml,
                    accepts_cwd: true,
                    ..json("~/.codex/config.toml", Some("mcp_servers"))
                },
            )),
            Self::Antigravity => Some((
                home.join(".gemini").join("config").join("mcp_config.json"),
                HostMcpDoc {
                    accepts_cwd: true,
                    http_endpoint: Some(ANTIGRAVITY_MCP_URL),
                    ..json("~/.gemini/config/mcp_config.json", Some("mcpServers"))
                },
            )),
            Self::OpenCode => Some((
                home.join(".config").join("opencode").join("opencode.json"),
                HostMcpDoc {
                    preamble: &[("$schema", "https://opencode.ai/config.json")],
                    argv_form: true,
                    ..json("~/.config/opencode/opencode.json", Some("mcp"))
                },
            )),
            Self::Warp => None,
        }
    }
}

/// Register `devmap` in one host's project server document.
///
/// The entry is always [`claude::mcp_entry_with_root`]'s shape — the absolute
/// path of the binary that was validated, and `--root <abs>` rather than a
/// pinned `--db`. Both halves matter and both were wrong in the configurations
/// this replaces: a bare `devmap` hands the host whichever build wins on PATH,
/// and a baked store path fixes the state layout as of the day it was written,
/// which is not a property of the binary but of the repository.
///
/// Every other key in the file survives. `opencode.json` in particular is a
/// *user's* configuration that happens to hold a server list, not a file this
/// tool owns, so a write that dropped an unrelated key would be a bug even if
/// the server entry came out right.
pub fn merge_host_mcp(
    host: Host,
    root: &Path,
    executable: &Path,
    dry_run: bool,
) -> anyhow::Result<Option<McpMergeOutcome>> {
    let Some(doc) = host.mcp_document() else {
        return Ok(None);
    };
    let entry = host_mcp_entry(&doc, executable, root)?;
    merge_json_server(&root.join(doc.rel), &doc, MCP_SERVER_NAME, entry, dry_run).map(Some)
}

/// Fold one named server entry into a host's JSON project document.
fn merge_json_server(
    path: &Path,
    doc: &HostMcpDoc,
    name: &str,
    entry: Value,
    dry_run: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let path = path.to_path_buf();
    let mut document = match read_project_doc(&path)? {
        None => empty_map(),
        Some(text) if text.trim().is_empty() => empty_map(),
        Some(text) => serde_json::from_str::<Value>(&text).map_err(|err| {
            // Refuse rather than overwrite: an unparseable config is far more
            // likely to be a file worth keeping than one worth replacing.
            // serde_json reads no comments, so a commented file lands here
            // too rather than losing them in the rewrite.
            anyhow!(
                "{}: not JSON ({err}); refuse to overwrite a host config this \
                 module cannot read",
                path.display()
            )
        })?,
    };
    if !document.is_object() {
        bail!(
            "{}: top level is {}, not a JSON object",
            path.display(),
            kind_of(&document)
        );
    }

    for (key, value) in doc.preamble {
        document
            .as_object_mut()
            .expect("object checked above")
            .entry(key.to_string())
            .or_insert_with(|| json!(value));
    }

    let before = server_of(&document, doc, name).cloned();
    if before.as_ref() == Some(&entry) {
        return Ok(McpMergeOutcome {
            path,
            changed: false,
            removed_stale_db: false,
            needs_attention: false,
            note: format!("{} already current", doc.rel),
        });
    }
    // Reported rather than folded into "changed": replacing a pinned store
    // path is the repair this exists for, and a receipt that does not
    // distinguish it from a first-time write cannot show the repair happened.
    let removed_stale_db =
        name == MCP_SERVER_NAME && before.as_ref().is_some_and(entry_names_a_store);

    servers_mut(&mut document, doc)?.insert(name.to_string(), entry);

    if !dry_run {
        // No `create_dir_all` first: it would follow a linked parent out of
        // the repository. `write_atomic` creates missing directories through
        // pinned handles and refuses a link on the way.
        write_json_pretty(&path, &document)?;
    }
    Ok(McpMergeOutcome {
        path,
        changed: true,
        removed_stale_db,
        needs_attention: false,
        note: if removed_stale_db {
            format!("{}: replaced a pinned --db entry with --root", doc.rel)
        } else {
            format!("{}: registered {name}", doc.rel)
        },
    })
}

/// Read a project document without following a link at any component.
///
/// These files arrive with a clone, and so can a symlink in their place: a
/// read that followed one would copy an outside file's contents into the merged
/// result and then into the repository.
fn read_project_doc(path: &Path) -> anyhow::Result<Option<String>> {
    use devmap_extract::safe_fs::{Access, Creation, SafeFile};
    match SafeFile::open(path, Access::Read, Creation::Never) {
        Ok(mut file) => file
            .read_text(MAX_HOST_CONFIG_BYTES)
            .map(Some)
            .with_context(|| format!("reading {}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow!("{}: {err}", path.display())),
    }
}

/// The devmap entry in this host's spelling.
fn host_mcp_entry(doc: &HostMcpDoc, executable: &Path, root: &Path) -> anyhow::Result<Value> {
    let mut standard = claude::mcp_entry_with_root(executable, root, None)?;
    if let Some(url) = doc.http_endpoint {
        attach_http_with_stdio_fallback(&mut standard, url)?;
    }
    if !doc.argv_form {
        return Ok(standard);
    }
    // OpenCode names the program and its arguments as one argv array. Build it
    // from the standard entry rather than re-deriving the path and flags, so
    // the two spellings cannot disagree about what gets run.
    let command = standard
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("mcp entry has no command"))?;
    let args = standard
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .cloned();
    Ok(argv_entry(command, args, None))
}

fn attach_http_with_stdio_fallback(entry: &mut Value, url: &str) -> anyhow::Result<()> {
    let object = entry
        .as_object_mut()
        .ok_or_else(|| anyhow!("mcp entry is not a JSON object"))?;
    object.remove("type");
    object.insert("url".into(), json!(url));
    object.insert("transport".into(), json!("http"));
    object.insert("fallback_transport".into(), json!("stdio"));
    Ok(())
}

/// OpenCode's entry: one argv array, a declared local type, and its own name
/// for the environment block.
fn argv_entry(
    command: &str,
    args: impl IntoIterator<Item = Value>,
    environment: Option<&BTreeMap<String, String>>,
) -> Value {
    let mut argv = vec![json!(command)];
    argv.extend(args);
    let mut entry = json!({
        "type": "local",
        "command": Value::Array(argv),
        "enabled": true,
        "timeout": 10_000,
    });
    if let Some(environment) = environment.filter(|env| !env.is_empty()) {
        entry["environment"] = json!(environment);
    }
    entry
}

/// The most servers one `--servers-stdin` request may register.
const MAX_REQUESTED_SERVERS: usize = 8;
/// Bound on the request document itself.
pub const MAX_SERVER_REQUEST_BYTES: usize = 64 * 1024;
const MAX_SERVER_ARGS: usize = 64;
const MAX_SERVER_ENV: usize = 64;
const MAX_SERVER_STRING: usize = 4096;

/// A server another tool asks `devmap integrate` to register beside DevMap's
/// own — DevCouncil's `devcouncil` server is the caller this exists for.
///
/// DevMap owns every host's document shape; the caller owns only what its
/// server runs. That split is what lets one table describe each host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    pub name: String,
    /// Absolute path of the program. A bare name would hand the host whichever
    /// build wins on PATH, which is the contract DevMap's own entry refuses.
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Working directory, written only where the host honours one.
    pub cwd: Option<String>,
}

/// Parse and validate `{"servers": [{name, command, args?, env?, cwd?}]}`.
///
/// Unknown keys are refused rather than ignored: a field the caller believes
/// was written and this reader dropped is a silent misconfiguration.
pub fn parse_server_request(bytes: &[u8]) -> anyhow::Result<Vec<ServerSpec>> {
    if bytes.len() > MAX_SERVER_REQUEST_BYTES {
        bail!("server request exceeds {MAX_SERVER_REQUEST_BYTES} bytes");
    }
    let request: Value = serde_json::from_slice(bytes)
        .map_err(|err| anyhow!("server request is not JSON: {err}"))?;
    let object = request
        .as_object()
        .ok_or_else(|| anyhow!("server request must be a JSON object"))?;
    refuse_unknown_keys("server request", object, &["servers"])?;
    let servers = object
        .get("servers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("server request needs a `servers` array"))?;
    if servers.is_empty() || servers.len() > MAX_REQUESTED_SERVERS {
        bail!("server request must name 1–{MAX_REQUESTED_SERVERS} servers");
    }
    let mut specs: Vec<ServerSpec> = Vec::with_capacity(servers.len());
    for server in servers {
        let spec = parse_server_spec(server)?;
        if specs.iter().any(|seen| seen.name == spec.name) {
            bail!("server {:?} is named twice", spec.name);
        }
        specs.push(spec);
    }
    Ok(specs)
}

fn parse_server_spec(value: &Value) -> anyhow::Result<ServerSpec> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("each server must be a JSON object"))?;
    refuse_unknown_keys("server", object, &["name", "command", "args", "env", "cwd"])?;
    let string = |key: &str| -> anyhow::Result<Option<String>> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(checked_string(key, text)?)),
            Some(other) => bail!("server `{key}` is {}, not a string", kind_of(other)),
        }
    };
    let name = string("name")?.ok_or_else(|| anyhow!("server needs a `name`"))?;
    let valid_name = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && name.as_bytes()[0].is_ascii_alphanumeric();
    if !valid_name {
        bail!("server name {name:?} must be 1–64 of [a-z0-9_-], starting alphanumeric");
    }
    if name == MCP_SERVER_NAME {
        bail!("server name {name:?} is DevMap's own entry, which `devmap integrate` writes itself");
    }
    let command = string("command")?.ok_or_else(|| anyhow!("server {name:?} needs a `command`"))?;
    if !Path::new(&command).is_absolute() {
        bail!("server {name:?}: command {command:?} must be an absolute path");
    }
    let cwd = string("cwd")?;
    if let Some(cwd) = &cwd {
        if !Path::new(cwd).is_absolute() {
            bail!("server {name:?}: cwd {cwd:?} must be an absolute path");
        }
    }
    let args = match object.get("args") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_SERVER_ARGS {
                bail!("server {name:?}: more than {MAX_SERVER_ARGS} args");
            }
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => checked_string("args", text),
                    other => bail!(
                        "server {name:?}: an arg is {}, not a string",
                        kind_of(other)
                    ),
                })
                .collect::<anyhow::Result<_>>()?
        }
        Some(other) => bail!(
            "server {name:?}: `args` is {}, not an array",
            kind_of(other)
        ),
    };
    let env = match object.get("env") {
        None => BTreeMap::new(),
        Some(Value::Object(vars)) => {
            if vars.len() > MAX_SERVER_ENV {
                bail!("server {name:?}: more than {MAX_SERVER_ENV} env entries");
            }
            let mut env = BTreeMap::new();
            for (key, value) in vars {
                let valid_key = key.bytes().enumerate().all(|(i, b)| {
                    b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                }) && !key.is_empty();
                if !valid_key {
                    bail!("server {name:?}: env name {key:?} is not an identifier");
                }
                let Value::String(text) = value else {
                    bail!(
                        "server {name:?}: env {key} is {}, not a string",
                        kind_of(value)
                    );
                };
                env.insert(key.clone(), checked_string("env", text)?);
            }
            env
        }
        Some(other) => bail!(
            "server {name:?}: `env` is {}, not an object",
            kind_of(other)
        ),
    };
    Ok(ServerSpec {
        name,
        command,
        args,
        env,
        cwd,
    })
}

fn checked_string(key: &str, text: &str) -> anyhow::Result<String> {
    if text.len() > MAX_SERVER_STRING || text.contains('\0') {
        bail!("server `{key}` value is over {MAX_SERVER_STRING} bytes or contains NUL");
    }
    Ok(text.to_string())
}

fn refuse_unknown_keys(
    what: &str,
    object: &Map<String, Value>,
    known: &[&str],
) -> anyhow::Result<()> {
    match object.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => bail!("{what}: unknown key {key:?}"),
        None => Ok(()),
    }
}

/// Fold one named server entry into a user-level JSON config document.
///
/// Mirrors [`merge_json_server`] while reading via [`read_host_config`] (like
/// [`merge_global_mcp`]), so normal home-directory layouts work cleanly.
fn merge_user_json_server(
    path: &Path,
    doc: &HostMcpDoc,
    name: &str,
    entry: Value,
    dry_run: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let path = path.to_path_buf();
    let mut document = match read_host_config(&path) {
        Ok(text) if text.trim().is_empty() => empty_map(),
        Ok(text) => serde_json::from_str::<Value>(&text).map_err(|err| {
            anyhow!(
                "{}: not JSON ({err}); refuse to overwrite a host config this \
                 module cannot read",
                path.display()
            )
        })?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => empty_map(),
        Err(err) => return Err(anyhow!("{}: {err}", path.display())),
    };
    if !document.is_object() {
        bail!(
            "{}: top level is {}, not a JSON object",
            path.display(),
            kind_of(&document)
        );
    }

    for (key, value) in doc.preamble {
        document
            .as_object_mut()
            .expect("object checked above")
            .entry(key.to_string())
            .or_insert_with(|| json!(value));
    }

    let before = server_of(&document, doc, name).cloned();
    if before.as_ref() == Some(&entry) {
        return Ok(McpMergeOutcome {
            path,
            changed: false,
            removed_stale_db: false,
            needs_attention: false,
            note: format!("{} already current", doc.rel),
        });
    }
    let removed_stale_db =
        name == MCP_SERVER_NAME && before.as_ref().is_some_and(entry_names_a_store);

    servers_mut(&mut document, doc)?.insert(name.to_string(), entry);

    if !dry_run {
        write_json_pretty(&path, &document)?;
    }
    Ok(McpMergeOutcome {
        path,
        changed: true,
        removed_stale_db,
        needs_attention: false,
        note: if removed_stale_db {
            format!("{}: replaced a pinned --db entry", doc.rel)
        } else {
            format!("{}: registered {name}", doc.rel)
        },
    })
}

/// Register a caller's server in `host`'s user-level document.
pub fn register_user_server(
    host: Host,
    home: &Path,
    spec: &ServerSpec,
    dry_run: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let (path, doc) = host.user_document(home).ok_or_else(|| {
        anyhow!(
            "{}: host has no user-level MCP configuration; use --scope project",
            host.as_str()
        )
    })?;
    let cwd = spec.cwd.as_ref().filter(|_| doc.accepts_cwd);
    match doc.format {
        DocFormat::Json => {
            let entry = if doc.argv_form {
                argv_entry(
                    &spec.command,
                    spec.args.iter().map(|a| json!(a)),
                    Some(&spec.env),
                )
            } else {
                let mut entry = json!({"command": spec.command, "args": spec.args});
                if !spec.env.is_empty() {
                    entry["env"] = json!(spec.env);
                }
                if let Some(cwd) = cwd {
                    entry["cwd"] = json!(cwd);
                }
                entry
            };
            merge_user_json_server(&path, &doc, &spec.name, entry, dry_run)
        }
        DocFormat::Toml => {
            let mut entry = toml::Table::new();
            entry.insert("command".into(), toml::Value::String(spec.command.clone()));
            entry.insert(
                "args".into(),
                toml::Value::Array(spec.args.iter().cloned().map(toml::Value::String).collect()),
            );
            if !spec.env.is_empty() {
                let env: toml::Table = spec
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), toml::Value::String(v.clone())))
                    .collect();
                entry.insert("env".into(), toml::Value::Table(env));
            }
            if let Some(cwd) = cwd {
                entry.insert("cwd".into(), toml::Value::String(cwd.clone()));
            }
            let container = doc
                .container
                .ok_or_else(|| anyhow!("{}: a TOML document names its server table", doc.rel))?;
            let text = match read_host_config(&path) {
                Ok(text) => text,
                Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
                Err(err) => return Err(anyhow!("{}: {err}", path.display())),
            };
            let updated = splice_toml_server(&path, &text, container, &spec.name, entry)?;
            let changed = updated.is_some();
            if let (Some(updated), false) = (updated, dry_run) {
                devmap_query::write_atomic(&path, updated.as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
            }
            Ok(McpMergeOutcome {
                path,
                changed,
                removed_stale_db: false,
                needs_attention: false,
                note: if changed {
                    format!("{}: registered {}", doc.rel, spec.name)
                } else {
                    format!("{} already current", doc.rel)
                },
            })
        }
    }
}

/// Register a caller's server in `host`'s project document.
pub fn register_server(
    host: Host,
    root: &Path,
    spec: &ServerSpec,
    dry_run: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let doc = host.project_document();
    let path = root.join(doc.rel);
    let cwd = spec.cwd.as_ref().filter(|_| doc.accepts_cwd);
    match doc.format {
        DocFormat::Json => {
            let entry = if doc.argv_form {
                argv_entry(
                    &spec.command,
                    spec.args.iter().map(|a| json!(a)),
                    Some(&spec.env),
                )
            } else {
                let mut entry = json!({"command": spec.command, "args": spec.args});
                if !spec.env.is_empty() {
                    entry["env"] = json!(spec.env);
                }
                if let Some(cwd) = cwd {
                    entry["cwd"] = json!(cwd);
                }
                entry
            };
            merge_json_server(&path, &doc, &spec.name, entry, dry_run)
        }
        DocFormat::Toml => {
            let mut entry = toml::Table::new();
            entry.insert("command".into(), toml::Value::String(spec.command.clone()));
            entry.insert(
                "args".into(),
                toml::Value::Array(spec.args.iter().cloned().map(toml::Value::String).collect()),
            );
            if !spec.env.is_empty() {
                let env: toml::Table = spec
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), toml::Value::String(v.clone())))
                    .collect();
                entry.insert("env".into(), toml::Value::Table(env));
            }
            if let Some(cwd) = cwd {
                entry.insert("cwd".into(), toml::Value::String(cwd.clone()));
            }
            merge_toml_server(&path, &doc, &spec.name, entry, dry_run)
        }
    }
}

/// Fold one `[<container>.<name>]` table into a TOML document, keeping every
/// byte outside that table.
///
/// The document is the user's: `.codex/config.toml` holds their model, their
/// profiles and their other servers. Re-serialising it would drop comments
/// and reorder what remains, so the table is appended — or, when present,
/// replaced in place along with its own subtables — and the result is parsed
/// back and compared with the original plus our entry. Any difference beyond
/// our table, or a document whose layout keeps our table from being found as
/// one block (an inline `mcp_servers = {…}`, dotted keys), is a refusal.
fn merge_toml_server(
    path: &Path,
    doc: &HostMcpDoc,
    name: &str,
    entry: toml::Table,
    dry_run: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let container = doc
        .container
        .ok_or_else(|| anyhow!("{}: a TOML document names its server table", doc.rel))?;
    let text = read_project_doc(path)?.unwrap_or_default();
    let updated = splice_toml_server(path, &text, container, name, entry)?;
    let changed = updated.is_some();
    if let (Some(updated), false) = (updated, dry_run) {
        devmap_query::write_atomic(path, updated.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(McpMergeOutcome {
        path: path.to_path_buf(),
        changed,
        removed_stale_db: false,
        needs_attention: false,
        note: if changed {
            format!("{}: registered {name}", doc.rel)
        } else {
            format!("{} already current", doc.rel)
        },
    })
}

/// The text of `text` with `[<container>.<name>]` set to `entry`, or `None`
/// when it already is. Pure: nothing is read or written here.
///
/// Every byte outside that table survives. A comment or a key this installer
/// does not set also survives inside the table; a table made only of keys we
/// write is replaced, so a stale subtable of one of those keys does not. The
/// result is parsed back and compared with the original plus our keys, so a
/// document whose layout keeps our table from being found as one block (an
/// inline `mcp_servers = {…}`, dotted keys) is refused rather than rewritten.
/// This is the one TOML editor:
/// the project-level and the user-level Codex documents both go through it,
/// where the user-level one used to parse and re-serialise the whole file and
/// drop the user's comments.
fn splice_toml_server(
    path: &Path,
    text: &str,
    container: &str,
    name: &str,
    entry: toml::Table,
) -> anyhow::Result<Option<String>> {
    let parsed: toml::Table = text
        .parse()
        .map_err(|err| anyhow!("{}: not TOML ({err}); refuse to rewrite it", path.display()))?;
    let current = match parsed.get(container) {
        None => None,
        Some(toml::Value::Table(servers)) => servers.get(name),
        Some(_) => bail!("{}: `{container}` is not a table", path.display()),
    };
    let wanted = toml::Value::Table(entry.clone());
    // Extra keys and comments inside the table are the user's. A match on the
    // keys this installer writes is already current, even when `env` is also set
    // or carries extra user-added variables.
    if let Some(toml::Value::Table(have)) = current {
        if toml_table_matches_owned(have, &entry) {
            return Ok(None);
        }
    } else if current == Some(&wanted) {
        return Ok(None);
    }

    let mut wrapper = toml::Table::new();
    let mut servers = toml::Table::new();
    servers.insert(name.to_string(), wanted);
    wrapper.insert(container.to_string(), toml::Value::Table(servers));
    let block = toml::to_string(&wrapper).map_err(|err| anyhow!("serialize {name}: {err}"))?;

    let mut patched = false;
    let updated = if let Some(current) = current {
        let cannot_retarget = format!(
            "{}: [{container}.{name}] is not one block this command can replace \
             (inline table or dotted keys); edit it by hand",
            path.display()
        );
        // A table whose every key is one we write, and that holds no comment,
        // is replaced whole — including a stale subtable of a key we write.
        // Anything else is patched: a comment or a key we do not set stays.
        let rewritten = if server_has_user_lines(text, container, name, &entry, current) {
            patched = true;
            patch_owned_toml_keys(text, container, name, &entry)
        } else {
            replace_toml_table(text, container, name, &block)
        };
        rewritten.ok_or_else(|| anyhow!(cannot_retarget))?
    } else {
        let mut out = text.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.trim().is_empty() {
            out.push('\n');
        }
        out.push_str(&block);
        out
    };

    let reparsed: toml::Table = updated.parse().map_err(|err| {
        anyhow!(
            "{}: adding [{container}.{name}] would not parse ({err}); refuse to rewrite it",
            path.display()
        )
    })?;
    let mut expected = parsed;
    overlay_server_keys(&mut expected, container, name, &entry, patched)?;
    if reparsed != expected {
        bail!(
            "{}: adding [{container}.{name}] would change other settings; refuse to rewrite it",
            path.display()
        );
    }
    Ok(Some(updated))
}

/// What `integrate --remove` found in one host document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRemoval {
    pub path: PathBuf,
    /// The server names that were registered there (and, unless this is a dry
    /// run or a check, are now gone).
    pub removed: Vec<String>,
    /// Whether the document itself changed (e.g. a server entry or OpenCode
    /// plugin reference was removed).
    pub changed: bool,
    /// The document held nothing but our entries and was deleted.
    pub deleted: bool,
    pub note: String,
}

/// Take `names` back out of the host documents named in `only`.
///
/// This is the undo of [`integrate`]'s server registrations, and it is bounded
/// the way an undo must be: only documents the caller lists (the receipt of the
/// apply that wrote them) are opened, only the named servers leave them, and
/// every other key, comment and table stays. Every document is read and its
/// result computed before the first is written, so a document that refuses
/// (JSON with comments, a TOML layout the editor cannot cut without loss)
/// leaves all of them as they were.
///
/// `devmap` itself is removed only when its entry is one this installer
/// writes; a foreign `devmap` entry is left and said so.
/// Take `names` back out of the host documents named in `only`, scoped to
/// `scope` (`User` needs no `project_root`).
pub fn remove_registered_in_scope(
    host: Host,
    scope: IntegrateScope,
    root: Option<&Path>,
    names: &[String],
    only: &[PathBuf],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<Vec<McpRemoval>> {
    // `(path, format, container, is_user_doc)`
    let mut documents: Vec<(PathBuf, DocFormat, Option<&'static str>, bool)> = Vec::new();
    let mut opencode_plugin: Option<String> = None;
    let raw_root = root;
    if scope != IntegrateScope::User {
        let canon_root = root
            .ok_or_else(|| anyhow!("project root is required for --scope {}", scope.as_str()))?
            .canonicalize()
            .with_context(|| format!("project root {}", root.unwrap().display()))?;
        let project = host.project_document();
        documents.push((
            canon_root.join(project.rel),
            project.format,
            project.container,
            false,
        ));
        if host == Host::OpenCode && names.iter().any(|name| name == MCP_SERVER_NAME) {
            opencode_plugin = Some(opencode_plugin_ref(&canon_root)?);
        }
        for site in project_mcp_sites(host, &canon_root) {
            documents.push((site.path, DocFormat::Json, Some("mcpServers"), false));
        }
    }
    if scope != IntegrateScope::Project {
        let home = dirs_home()?;
        if let Some((path, doc)) = host.user_document(&home) {
            documents.push((path, doc.format, doc.container, true));
        } else if scope == IntegrateScope::User {
            bail!(
                "{}: host has no user-level MCP configuration; use --scope project",
                host.as_str()
            );
        }
    }
    let wanted: Vec<PathBuf> = only
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut planned: Vec<(McpRemoval, Option<String>)> = Vec::new();
    for (path, format, container, is_user_doc) in documents {
        let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
        if !wanted.contains(&identity) || !seen.insert(identity) {
            continue;
        }
        let Some(text) = (if is_user_doc {
            match read_host_config(&path) {
                Ok(text) => Some(text),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(anyhow!("{}: {err}", path.display())),
            }
        } else {
            read_project_doc(&path)?
        }) else {
            continue;
        };
        let plugin_ref = if host == Host::OpenCode && !is_user_doc {
            opencode_plugin.as_deref()
        } else {
            None
        };
        let claude_project_root = if host == Host::Claude && is_user_doc {
            raw_root
        } else {
            None
        };
        let (updated, removed, note) = match format {
            DocFormat::Json => cut_json_servers(
                &path,
                &text,
                container,
                names,
                plugin_ref,
                claude_project_root,
            )?,
            DocFormat::Toml => cut_toml_servers(
                &path,
                &text,
                container.ok_or_else(|| anyhow!("{}: no server table", path.display()))?,
                names,
            )?,
        };
        let changed = updated.is_some();
        if !changed && removed.is_empty() && note.is_none() {
            continue;
        }
        planned.push((
            McpRemoval {
                path,
                changed,
                deleted: matches!(&updated, Some(t) if t.trim().is_empty() && format == DocFormat::Toml),
                removed,
                note: note.unwrap_or_default(),
            },
            updated,
        ));
    }
    if !dry_run && !check {
        for (removal, updated) in &planned {
            let Some(updated) = updated else { continue };
            if removal.deleted {
                fs::remove_file(&removal.path)
                    .with_context(|| format!("removing {}", removal.path.display()))?;
            } else {
                devmap_query::write_atomic(&removal.path, updated.as_bytes())
                    .with_context(|| format!("writing {}", removal.path.display()))?;
            }
        }
    }
    Ok(planned.into_iter().map(|(removal, _)| removal).collect())
}

type Cut = (Option<String>, Vec<String>, Option<String>);

/// `text` with `names` removed from a JSON document's server map (and, for
/// Claude Code's global `~/.claude.json` when `claude_project_root` is
/// supplied, from matching `projects.<root>.mcpServers` maps). The document
/// is re-serialised (as every JSON merge here is), so it is the keys and values
/// that are preserved, not the whitespace.
fn cut_json_servers(
    path: &Path,
    text: &str,
    container: Option<&str>,
    names: &[String],
    opencode_plugin: Option<&str>,
    claude_project_root: Option<&Path>,
) -> anyhow::Result<Cut> {
    if text.trim().is_empty() {
        return Ok((None, Vec::new(), None));
    }
    let mut document: Value = serde_json::from_str(text).map_err(|err| {
        anyhow!(
            "{}: not strict JSON ({err}); JSON-with-comments is refused rather than rewritten",
            path.display()
        )
    })?;
    let mut removed = Vec::new();
    let mut notes = Vec::new();
    let servers = match container {
        None => document.as_object_mut(),
        Some(key) => document.get_mut(key).and_then(Value::as_object_mut),
    };
    if let Some(servers) = servers {
        for name in names {
            match servers.get(name) {
                None => {}
                Some(entry) if name == MCP_SERVER_NAME && !is_owned_devmap_entry(entry) => {
                    notes.push(format!(
                        "{}: a `devmap` entry this installer did not write was left in place",
                        path.display()
                    ));
                }
                Some(_) => {
                    servers.remove(name);
                    removed.push(name.clone());
                }
            }
        }
    }
    if let Some(project_root) = claude_project_root {
        let project_keys = claude::config_scope::matching_project_keys(&document, project_root);
        for project_key in project_keys {
            if let Some(servers) =
                claude::config_scope::project_mcp_servers_mut(&mut document, &project_key)
            {
                for name in names {
                    match servers.get(name) {
                        None => {}
                        Some(entry) if name == MCP_SERVER_NAME && !is_owned_devmap_entry(entry) => {
                            let label =
                                claude::config_scope::McpScope::Project(project_key.clone())
                                    .label_for(&path.display().to_string());
                            notes.push(format!(
                                "{label}: a `devmap` entry this installer did not write was left in place"
                            ));
                        }
                        Some(_) => {
                            servers.remove(name);
                            if !removed.contains(name) {
                                removed.push(name.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    let mut plugin_removed = false;
    if let (Some(ours), Some(object)) = (opencode_plugin, document.as_object_mut()) {
        match object.get_mut("plugin") {
            Some(Value::String(one)) if is_our_plugin_ref(one, ours) => {
                object.remove("plugin");
                plugin_removed = true;
            }
            Some(Value::Array(many)) => {
                let before = many.len();
                many.retain(|entry| {
                    !entry
                        .as_str()
                        .is_some_and(|text| is_our_plugin_ref(text, ours))
                });
                if many.len() != before {
                    plugin_removed = true;
                    if many.is_empty() {
                        object.remove("plugin");
                    }
                }
            }
            _ => {}
        }
    }
    if removed.is_empty() && !plugin_removed {
        return Ok((None, removed, note));
    }
    let mut updated = serde_json::to_string_pretty(&document)?;
    updated.push('\n');
    Ok((Some(updated), removed, note))
}

/// `text` with `names` cut out of a TOML document's `[<container>.<name>]`
/// blocks, every other byte kept. Re-parsed and compared with the original
/// minus those entries; a layout this cannot cut as a block (inline table,
/// dotted keys) is refused.
fn cut_toml_servers(
    path: &Path,
    text: &str,
    container: &str,
    names: &[String],
) -> anyhow::Result<Cut> {
    let parsed: toml::Table = text
        .parse()
        .map_err(|err| anyhow!("{}: not TOML ({err}); refuse to rewrite it", path.display()))?;
    let mut expected = parsed.clone();
    let mut current = text.to_string();
    let mut removed = Vec::new();
    let mut note = None;
    for name in names {
        let Some(toml::Value::Table(servers)) = parsed.get(container) else {
            continue;
        };
        let Some(entry) = servers.get(name) else {
            continue;
        };
        if name == MCP_SERVER_NAME {
            let owned = entry
                .get("args")
                .and_then(toml::Value::as_array)
                .and_then(|args| args.last())
                .and_then(toml::Value::as_str)
                == Some("mcp");
            if !owned {
                note = Some(format!(
                    "{}: a `devmap` entry this installer did not write was left in place",
                    path.display()
                ));
                continue;
            }
        }
        current = cut_toml_table(&current, container, name).ok_or_else(|| {
            anyhow!(
                "{}: [{container}.{name}] is not one block this command can remove \
                 (inline table or dotted keys); edit it by hand",
                path.display()
            )
        })?;
        if let Some(toml::Value::Table(servers)) = expected.get_mut(container) {
            servers.remove(name);
        }
        removed.push(name.clone());
    }
    if removed.is_empty() {
        return Ok((None, removed, note));
    }
    let reparsed: toml::Table = current.parse().map_err(|err| {
        anyhow!(
            "{}: removing the entries would not parse ({err}); refuse to rewrite it",
            path.display()
        )
    })?;
    // An emptied container is the same document whether or not its (now
    // headerless) table is spelled out.
    let without_empty = |mut table: toml::Table| {
        if matches!(table.get(container), Some(toml::Value::Table(t)) if t.is_empty()) {
            table.remove(container);
        }
        table
    };
    if without_empty(reparsed) != without_empty(expected) {
        bail!(
            "{}: removing the entries would change other settings; refuse to rewrite it",
            path.display()
        );
    }
    Ok((Some(current), removed, note))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TomlStringState {
    #[default]
    Normal,
    MultiBasic,
    MultiLiteral,
}

#[derive(Debug, Clone, Copy)]
struct TomlLineScan {
    started_in_string: bool,
    comment_start: Option<usize>,
    bracket_delta: i32,
    brace_delta: i32,
}

/// Scan one TOML line while tracking basic (`"..."`), literal (`'...'`),
/// multiline basic (`"""..."""`), and multiline literal (`'''...'''`) strings.
/// Locates the first `#` comment outside strings and tracks `[`/`]`/`{`/`}`
/// depth outside strings.
fn scan_toml_line(line: &str, state: &mut TomlStringState) -> TomlLineScan {
    let bytes = line.as_bytes();
    let started_in_string = *state != TomlStringState::Normal;
    let mut comment_start = None;
    let mut bracket_delta = 0i32;
    let mut brace_delta = 0i32;
    let mut i = 0usize;

    while i < bytes.len() {
        match *state {
            TomlStringState::Normal => match bytes[i] {
                b'#' => {
                    comment_start = Some(i);
                    break;
                }
                b'"' => {
                    if bytes[i..].starts_with(b"\"\"\"") {
                        *state = TomlStringState::MultiBasic;
                        i += 3;
                    } else {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\\' {
                                i = (i + 2).min(bytes.len());
                            } else if bytes[i] == b'"' {
                                i += 1;
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
                b'\'' => {
                    if bytes[i..].starts_with(b"'''") {
                        *state = TomlStringState::MultiLiteral;
                        i += 3;
                    } else {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\'' {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                }
                b'[' => {
                    bracket_delta += 1;
                    i += 1;
                }
                b']' => {
                    bracket_delta -= 1;
                    i += 1;
                }
                b'{' => {
                    brace_delta += 1;
                    i += 1;
                }
                b'}' => {
                    brace_delta -= 1;
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            },
            TomlStringState::MultiBasic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i..].starts_with(b"\"\"\"") {
                    let mut run = 0usize;
                    while i + run < bytes.len() && bytes[i + run] == b'"' {
                        run += 1;
                    }
                    i += run.min(5);
                    *state = TomlStringState::Normal;
                } else {
                    i += 1;
                }
            }
            TomlStringState::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    let mut run = 0usize;
                    while i + run < bytes.len() && bytes[i + run] == b'\'' {
                        run += 1;
                    }
                    i += run.min(5);
                    *state = TomlStringState::Normal;
                } else {
                    i += 1;
                }
            }
        }
    }

    TomlLineScan {
        started_in_string,
        comment_start,
        bracket_delta,
        brace_delta,
    }
}

fn parse_toml_header(code_before_comment: &str) -> Option<(bool, String)> {
    let trimmed = code_before_comment.trim();
    let (array, inner) = if let Some(rest) = trimmed.strip_prefix("[[") {
        (true, rest.strip_suffix("]]")?)
    } else {
        (false, trimmed.strip_prefix('[')?.strip_suffix(']')?)
    };
    let key = inner
        .split('.')
        .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
        .collect::<Vec<_>>()
        .join(".");
    Some((array, key))
}

fn line_ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

fn extract_trailing_comment(line: &str, comment_start: Option<usize>) -> &str {
    let Some(pos) = comment_start else {
        return "";
    };
    let before = &line[..pos];
    let ws_start = before.trim_end_matches([' ', '\t']).len();
    line[ws_start..].trim_end_matches(['\r', '\n'])
}

fn toml_table_matches_owned(have: &toml::Table, owned: &toml::Table) -> bool {
    owned
        .iter()
        .all(|(key, value)| match (have.get(key), value) {
            (Some(toml::Value::Table(sub_have)), toml::Value::Table(sub_owned)) => {
                toml_table_matches_owned(sub_have, sub_owned)
            }
            (Some(existing), expected) => existing == expected,
            (None, _) => false,
        })
}

/// Line range `[start, end)` of the `[<container>.<name>]` block and its
/// subtables, or `None` when the header is not found exactly once. The caller
/// re-parses whatever it builds from this, so a layout it misreads is refused
/// rather than written.
fn locate_toml_table(lines: &[&str], container: &str, name: &str) -> Option<(usize, usize)> {
    let own = format!("{container}.{name}");
    let nested = format!("{own}.");
    let mut state = TomlStringState::Normal;
    let mut headers: Vec<(usize, bool, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let scan = scan_toml_line(line, &mut state);
        if !scan.started_in_string {
            let code = match scan.comment_start {
                Some(pos) => &line[..pos],
                None => line,
            };
            if let Some((array, key)) = parse_toml_header(code) {
                headers.push((index, array, key));
            }
        }
    }
    let starts: Vec<usize> = headers
        .iter()
        .filter(|(_, array, key)| !array && *key == own)
        .map(|(index, _, _)| *index)
        .collect();
    let [start] = starts.as_slice() else {
        return None;
    };
    let end = headers
        .iter()
        .find(|(index, _, key)| *index > *start && !key.starts_with(&nested))
        .map_or(lines.len(), |(index, _, _)| *index);
    Some((*start, end))
}

/// Replace the `[<container>.<name>]` block and its subtables with `block`.
fn replace_toml_table(text: &str, container: &str, name: &str, block: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (start, end) = locate_toml_table(&lines, container, name)?;
    let mut out: String = lines[..start].concat();
    out.push_str(block);
    if end < lines.len() {
        out.push('\n');
    }
    out.push_str(&lines[end..].concat());
    Some(out)
}

/// True when the table holds a comment (full-line or inline) or a key `owned`
/// does not set. Those lines are the user's; a whole-block replace would
/// delete them.
fn server_has_user_lines(
    text: &str,
    container: &str,
    name: &str,
    owned: &toml::Table,
    current: &toml::Value,
) -> bool {
    if let toml::Value::Table(table) = current {
        if table.keys().any(|key| !owned.contains_key(key)) {
            return true;
        }
    } else {
        return true;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((start, end)) = locate_toml_table(&lines, container, name) else {
        return true;
    };
    let mut state = TomlStringState::Normal;
    lines[start..end]
        .iter()
        .any(|line| scan_toml_line(line, &mut state).comment_start.is_some())
}

struct TomlSubtableSection {
    header_key: String,
    header_line: String,
    missing: Vec<String>,
    body: Vec<String>,
}

/// Find the `[idx, span_end)` line span of an assignment to `key` in `body`,
/// tracking multiline strings and `[`/`]`/`{`/`}` nesting.
fn find_key_assignment_span(body: &[String], key: &str) -> Option<(usize, usize, Option<usize>)> {
    let mut state = TomlStringState::Normal;
    let mut idx = 0usize;
    while idx < body.len() {
        let scan = scan_toml_line(&body[idx], &mut state);
        if !scan.started_in_string {
            let code = match scan.comment_start {
                Some(pos) => &body[idx][..pos],
                None => body[idx].as_str(),
            };
            if assigns_key(code, key) {
                let mut bracket_depth = scan.bracket_delta;
                let mut brace_depth = scan.brace_delta;
                let mut last_comment = scan.comment_start;
                let mut span_end = idx + 1;
                while (bracket_depth > 0 || brace_depth > 0 || state != TomlStringState::Normal)
                    && span_end < body.len()
                {
                    let next_scan = scan_toml_line(&body[span_end], &mut state);
                    bracket_depth += next_scan.bracket_delta;
                    brace_depth += next_scan.brace_delta;
                    last_comment = next_scan.comment_start;
                    span_end += 1;
                }
                if bracket_depth != 0 || brace_depth != 0 || state != TomlStringState::Normal {
                    return None;
                }
                return Some((idx, span_end, last_comment));
            }
        }
        idx += 1;
    }
    None
}

/// Patch non-table owned keys inside one TOML table body, preserving trailing
/// inline comments and replacing the full span of multiline values.
fn patch_scalar_or_array_key(
    body: &mut Vec<String>,
    missing: &mut Vec<String>,
    key: &str,
    value: &toml::Value,
) -> Option<()> {
    let rendered = render_assignment(key, value)?;
    if let Some((idx, span_end, last_comment)) = find_key_assignment_span(body, key) {
        let closing_line = &body[span_end - 1];
        let comment = extract_trailing_comment(closing_line, last_comment);
        let newline = line_ending(closing_line);
        let replacement = format!("{rendered}{comment}{newline}");
        body.splice(idx..span_end, [replacement]);
    } else {
        missing.push(format!("{rendered}\n"));
    }
    Some(())
}

/// Rewrite only `owned` keys inside `[<container>.<name>]` (and its owned
/// nested tables such as `env`). Comments, inline comments, every other key,
/// and user-added subtable keys stay on their original lines. `None` when the
/// table is not one header this editor can find, or a value cannot be rendered.
fn patch_owned_toml_keys(
    text: &str,
    container: &str,
    name: &str,
    owned: &toml::Table,
) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (start, end) = locate_toml_table(&lines, container, name)?;
    let nested = format!("{container}.{name}.");

    let mut state = TomlStringState::Normal;
    let mut sub_headers: Vec<(usize, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate().take(end).skip(start + 1) {
        let scan = scan_toml_line(line, &mut state);
        if !scan.started_in_string {
            let code = match scan.comment_start {
                Some(pos) => &line[..pos],
                None => line,
            };
            if let Some((false, key)) = parse_toml_header(code) {
                if key.starts_with(&nested) {
                    sub_headers.push((index, key));
                }
            }
        }
    }

    let direct_end = sub_headers.first().map_or(end, |(index, _)| *index);
    let mut direct_body: Vec<String> = lines[start + 1..direct_end]
        .iter()
        .map(|line| (*line).to_string())
        .collect();
    let mut direct_missing: Vec<String> = Vec::new();

    let mut subtables: Vec<TomlSubtableSection> = Vec::new();
    for (pos, (hdr_idx, hdr_key)) in sub_headers.iter().enumerate() {
        let next_idx = sub_headers.get(pos + 1).map_or(end, |(index, _)| *index);
        subtables.push(TomlSubtableSection {
            header_key: hdr_key.clone(),
            header_line: lines[*hdr_idx].to_string(),
            missing: Vec::new(),
            body: lines[hdr_idx + 1..next_idx]
                .iter()
                .map(|line| (*line).to_string())
                .collect(),
        });
    }
    let mut appended_subtables: Vec<String> = Vec::new();

    for (key, value) in owned {
        if let toml::Value::Table(sub_owned) = value {
            let sub_header_key = format!("{container}.{name}.{key}");
            if let Some((idx, span_end, last_comment)) = find_key_assignment_span(&direct_body, key)
            {
                let snippet: String = direct_body[idx..span_end].concat();
                let mut parsed_inline: toml::Table = snippet.parse().ok()?;
                let Some(toml::Value::Table(mut merged_inline)) = parsed_inline.remove(key) else {
                    return None;
                };
                for (sk, sv) in sub_owned {
                    merged_inline.insert(sk.clone(), sv.clone());
                }
                let rendered = render_inline_table_assignment(key, &merged_inline)?;
                let closing_line = &direct_body[span_end - 1];
                let comment = extract_trailing_comment(closing_line, last_comment);
                let newline = line_ending(closing_line);
                let replacement = format!("{rendered}{comment}{newline}");
                direct_body.splice(idx..span_end, [replacement]);
            } else {
                let matching: Vec<usize> = subtables
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.header_key == sub_header_key)
                    .map(|(i, _)| i)
                    .collect();
                match matching.as_slice() {
                    [sub_idx] => {
                        let section = &mut subtables[*sub_idx];
                        for (sk, sv) in sub_owned {
                            if matches!(sv, toml::Value::Table(_)) {
                                return None;
                            }
                            patch_scalar_or_array_key(
                                &mut section.body,
                                &mut section.missing,
                                sk,
                                sv,
                            )?;
                        }
                    }
                    [] => {
                        let mut leaf = toml::Table::new();
                        leaf.insert(key.clone(), toml::Value::Table(sub_owned.clone()));
                        let mut server = toml::Table::new();
                        server.insert(name.to_string(), toml::Value::Table(leaf));
                        let mut wrapper = toml::Table::new();
                        wrapper.insert(container.to_string(), toml::Value::Table(server));
                        let sub_block = toml::to_string(&wrapper).ok()?;
                        appended_subtables.push(sub_block);
                    }
                    _ => return None,
                }
            }
        } else {
            patch_scalar_or_array_key(&mut direct_body, &mut direct_missing, key, value)?;
        }
    }

    let mut out = lines[..start + 1].concat();
    if (!direct_missing.is_empty() || !direct_body.is_empty()) && !out.ends_with('\n') {
        out.push('\n');
    }
    for line in &direct_missing {
        out.push_str(line);
    }
    for line in &direct_body {
        out.push_str(line);
    }
    for section in &subtables {
        out.push_str(&section.header_line);
        if (!section.missing.is_empty() || !section.body.is_empty()) && !out.ends_with('\n') {
            out.push('\n');
        }
        for line in &section.missing {
            out.push_str(line);
        }
        for line in &section.body {
            out.push_str(line);
        }
    }
    for sub_block in &appended_subtables {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(sub_block);
    }
    if !appended_subtables.is_empty() && end < lines.len() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(&lines[end..].concat());
    Some(out)
}

fn assigns_key(code_before_comment: &str, key: &str) -> bool {
    let trimmed = code_before_comment.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((left, _)) = trimmed.split_once('=') else {
        return false;
    };
    let lhs = left.trim();
    lhs == key
        || lhs.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(key)
        || lhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) == Some(key)
}

fn render_assignment(key: &str, value: &toml::Value) -> Option<String> {
    let mut table = toml::Table::new();
    table.insert(key.to_string(), value.clone());
    let text = toml::to_string(&table).ok()?;
    let line = text.trim_end();
    if line.contains('\n') || line.is_empty() {
        return None;
    }
    Some(line.to_string())
}

fn render_inline_table_assignment(key: &str, table: &toml::Table) -> Option<String> {
    if table.is_empty() {
        return Some(format!("{key} = {{}}"));
    }
    let mut pairs = Vec::with_capacity(table.len());
    for (k, v) in table {
        let rendered = if let toml::Value::Table(nested) = v {
            render_inline_table_assignment(k, nested)?
        } else {
            render_assignment(k, v)?
        };
        pairs.push(rendered);
    }
    Some(format!("{key} = {{ {} }}", pairs.join(", ")))
}

fn merge_toml_table_keys(target: &mut toml::Table, owned: &toml::Table) {
    for (key, value) in owned {
        match (target.get_mut(key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(sub_owned)) => {
                merge_toml_table_keys(existing, sub_owned);
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Set `owned` on `[container.name]`, leaving every other key in that table.
/// When `merge_nested` is true (in-place patching), nested `Table` values such
/// as `env` are merged so user-added keys survive.
fn overlay_server_keys(
    document: &mut toml::Table,
    container: &str,
    name: &str,
    owned: &toml::Table,
    merge_nested: bool,
) -> anyhow::Result<()> {
    let slot = document
        .entry(container.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(servers) = slot else {
        bail!("`{container}` is not a table");
    };
    let server = servers
        .entry(name.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(table) = server else {
        bail!("`{container}.{name}` is not a table");
    };
    if merge_nested {
        merge_toml_table_keys(table, owned);
    } else {
        for (key, value) in owned {
            table.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

/// `text` without the `[<container>.<name>]` block and its subtables. Undoes
/// the append [`splice_toml_server`] makes: when the block was last, the blank
/// line that separated it from what came before goes with it.
fn cut_toml_table(text: &str, container: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (start, end) = locate_toml_table(&lines, container, name)?;
    let mut out: String = lines[..start].concat();
    out.push_str(&lines[end..].concat());
    if end == lines.len() && out.ends_with("\n\n") {
        out.pop();
    }
    Some(out)
}

/// True when an existing entry pins a store path, in either spelling.
fn entry_names_a_store(entry: &Value) -> bool {
    if entry_has_db_arg(entry) {
        return true;
    }
    entry
        .get("command")
        .and_then(Value::as_array)
        .is_some_and(|argv| argv.iter().any(|a| a.as_str() == Some("--db")))
}

fn server_of<'a>(document: &'a Value, doc: &HostMcpDoc, name: &str) -> Option<&'a Value> {
    match doc.container {
        None => document.get(name),
        Some(key) => document.get(key).and_then(|map| map.get(name)),
    }
}

fn servers_mut<'a>(
    document: &'a mut Value,
    doc: &HostMcpDoc,
) -> anyhow::Result<&'a mut Map<String, Value>> {
    let Some(key) = doc.container else {
        return document
            .as_object_mut()
            .ok_or_else(|| anyhow!("document root is not an object"));
    };
    let root = document
        .as_object_mut()
        .ok_or_else(|| anyhow!("document root is not an object"))?;
    let slot = root.entry(key.to_string()).or_insert_with(empty_map);
    if !slot.is_object() {
        bail!("`{key}` is {}, not a JSON object", kind_of(slot));
    }
    slot.as_object_mut()
        .ok_or_else(|| anyhow!("`{key}` is not an object"))
}

fn kind_of(value: &Value) -> &'static str {
    devmap_query::json_value_kind_article(value)
}

/// OpenCode reaches hooks through an ES module named in `opencode.json`'s
/// `plugin` key, not through a hooks document.
///
/// The module name is DevMap's claim on that file: a plugin the user wrote
/// keeps its own name and is left alone.
const OPENCODE_PLUGIN_FILE: &str = "opencode_devmap_plugin.mjs";

/// The one event with evidence behind it.
///
/// The retired DevCouncil plugin this shape is recovered from registered
/// `tool.execute.after` and nothing else. Session start and end are not
/// emitted here — not because a refresh at those moments would be useless, but
/// because no handler name for them is documented, and a listener registered
/// under a guessed key is a file the host silently never calls.
const OPENCODE_AFTER_TOOL: &str = "tool.execute.after";

/// The plugin body. `devmap hook post-tool-use` returns within its own budget
/// and detaches the rebuild itself, so a synchronous spawn here does not hold
/// the agent's tool loop open — that bound is the reason the native dispatch
/// exists.
pub(crate) fn opencode_plugin_source(executable: &Path) -> anyhow::Result<String> {
    let exe = serde_json::to_string(&claude::utf8_path(
        "the devmap executable path",
        &claude::absolute_executable(executable)?,
    )?)?;
    Ok(format!(
        r#"// Written by `devmap integrate opencode`. Edits here are overwritten.
//
// Refreshes the DevMap index after a write tool runs, so the next question is
// answered against the current tree rather than the tree as it was at session
// start. `hook post-tool-use` returns immediately and detaches the rebuild.
import {{ spawnSync }} from "node:child_process";

const WRITE_TOOLS = new Set([
  "write",
  "edit",
  "multiedit",
  "patch",
  "apply_patch",
  "notebookedit",
  "bash",
  "shell",
  "create_file",
  "write_to_file",
  "replace_file_content",
  "multi_replace_file_content",
]);

function resolveToolName(input) {{
  const raw = input?.tool ?? input?.tool_name ?? input?.toolName ?? input?.name;
  return typeof raw === "string" && raw.trim() ? raw.trim() : null;
}}

function resolveToolInput(input, output) {{
  const args = input?.args ?? input?.tool_input ?? {{}};
  const filePath =
    args?.filePath ??
    args?.file_path ??
    args?.path ??
    input?.filePath ??
    input?.file_path ??
    output?.metadata?.filePath ??
    output?.metadata?.file_path;
  const command = args?.command ?? input?.command;
  const toolInput = {{}};
  if (typeof filePath === "string" && filePath) {{
    toolInput.file_path = filePath;
  }}
  if (typeof command === "string" && command) {{
    toolInput.command = command;
  }}
  return toolInput;
}}

export const DevMapOpenCodeHook = async (ctx = {{}}) => {{
  const projectRoot =
    ctx?.directory ||
    ctx?.worktree ||
    process.env.DEVMAP_PROJECT_ROOT ||
    process.cwd();

  return {{
    "{event}": async (input, output) => {{
      const toolName = resolveToolName(input);
      if (!toolName || !WRITE_TOOLS.has(toolName.toLowerCase())) {{
        return;
      }}
      const toolInput = resolveToolInput(input, output);
      spawnSync({exe}, ["--root", projectRoot, "hook", "post-tool-use"], {{
        input: JSON.stringify({{
          cwd: projectRoot,
          tool_name: toolName,
          tool_input: toolInput,
        }}),
        encoding: "utf-8",
      }});
    }},
  }};
}};
"#,
        event = OPENCODE_AFTER_TOOL,
        exe = exe,
    ))
}

fn opencode_plugin_ref(root: &Path) -> anyhow::Result<String> {
    let plugin_abs = devmap_extract::paths::state_dir(root)
        .join("integrations")
        .join(OPENCODE_PLUGIN_FILE);
    // Listed relative to the repository root: `opencode.json` is committed in
    // some projects, and an absolute path there names one developer's machine.
    let plugin_rel = plugin_abs
        .strip_prefix(root)
        .map(|rel| rel.to_path_buf())
        .unwrap_or_else(|_| plugin_abs.clone());
    Ok(claude::utf8_path("the opencode plugin path", &plugin_rel)?.replace('\\', "/"))
}

/// Install the OpenCode plugin and list it in `opencode.json`.
///
/// Two files, and both must agree: the module on disk, and the `plugin` entry
/// that makes OpenCode load it. Writing one without the other yields either a
/// module nothing calls or a reference to a file that is not there.
pub fn merge_opencode_plugin(
    root: &Path,
    executable: &Path,
    dry_run: bool,
) -> anyhow::Result<Vec<McpMergeOutcome>> {
    let mut outcomes = Vec::new();
    let plugin_abs = devmap_extract::paths::state_dir(root)
        .join("integrations")
        .join(OPENCODE_PLUGIN_FILE);
    let plugin_ref = opencode_plugin_ref(root)?;

    let source = opencode_plugin_source(executable)?;
    // Plan pass included: a linked `integrations` directory (or a linked
    // `opencode.json`) is refused before anything is written, not discovered
    // half-way through the apply.
    preflight_repo_write(&plugin_abs)?;
    preflight_repo_write(&root.join("opencode.json"))?;
    // A read error other than "not found" is an error: `.ok()` made a module
    // this process could not open look absent, and it was then overwritten.
    let current = match fs::read_to_string(&plugin_abs) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => bail!(
            "{}: {err}; not replacing a module that could not be read",
            plugin_abs.display()
        ),
    };
    let module_changed = current.as_deref() != Some(source.as_str());
    if module_changed && !dry_run {
        devmap_query::write_atomic(&plugin_abs, source.as_bytes())
            .with_context(|| format!("writing {}", plugin_abs.display()))?;
    }
    outcomes.push(McpMergeOutcome {
        path: plugin_abs,
        changed: module_changed,
        removed_stale_db: false,
        needs_attention: false,
        note: if module_changed {
            format!("wrote {plugin_ref}")
        } else {
            format!("{plugin_ref} already current")
        },
    });

    // Now the reference. `plugin` is a string in some configs and an array in
    // others; both are read, and an array is what gets written back.
    let config = root.join("opencode.json");
    let mut document = match read_host_config(&config) {
        Ok(text) if text.trim().is_empty() => empty_map(),
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|err| anyhow!("{}: not JSON ({err})", config.display()))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => empty_map(),
        Err(err) => return Err(anyhow!("{}: {err}", config.display())),
    };
    let object = document
        .as_object_mut()
        .ok_or_else(|| anyhow!("{}: top level is not a JSON object", config.display()))?;

    let mut entries: Vec<Value> = match object.get("plugin") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(one)) => vec![json!(one)],
        Some(Value::Array(many)) => many.clone(),
        Some(other) => bail!(
            "{}: `plugin` is {}, not a string or array",
            config.display(),
            kind_of(other)
        ),
    };
    let already = entries.iter().any(|entry| {
        entry
            .as_str()
            .is_some_and(|text| is_our_plugin_ref(text, &plugin_ref))
    });
    let reference_changed = !already;
    if reference_changed {
        entries.push(json!(plugin_ref));
        object.insert("plugin".into(), Value::Array(entries));
        if !dry_run {
            write_json_pretty(&config, &document)?;
        }
    }
    outcomes.push(McpMergeOutcome {
        path: config,
        changed: reference_changed,
        removed_stale_db: false,
        needs_attention: false,
        note: if reference_changed {
            "opencode.json: listed the DevMap plugin".into()
        } else {
            "opencode.json: plugin already listed".into()
        },
    });
    Ok(outcomes)
}

/// Whether an existing `plugin` entry already names our module.
///
/// Accepts the spellings the host tolerates — a `file:` URI, a `./` prefix,
/// backslashes — so a second run appends nothing. Matching on the file name
/// alone would be wrong: another project's plugin may share it.
fn is_our_plugin_ref(entry: &str, ours: &str) -> bool {
    let normalize = |text: &str| {
        let text = text.replace('\\', "/");
        let text = text.trim_prefix("file://").to_string();
        let text = text.trim_prefix("./").to_string();
        text.trim_start_matches('/').to_string()
    };
    normalize(entry) == normalize(ours)
}

#[cfg(test)]
std::thread_local! {
    static TEST_HOME_OVERRIDE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn dirs_home() -> anyhow::Result<PathBuf> {
    #[cfg(test)]
    if let Some(home) = TEST_HOME_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return Ok(home);
    }
    crate::installation::user_home_dir().ok_or_else(|| {
        anyhow!("HOME and USERPROFILE are both unset or empty; cannot find the user home directory")
    })
}

/// Merge `devmap mcp` (no `--db`) into a global host config without clobbering
/// unrelated servers.
pub fn merge_global_mcp(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    merge_global_mcp_for_project(path, executable, None, read_only)
}

/// Merge Antigravity's HTTP-with-stdio-fallback `devmap` entry into its global
/// `~/.gemini/config/mcp_config.json`.
fn merge_antigravity_global_mcp(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let mut entry = claude::mcp_entry(executable, None, None)?;
    attach_http_with_stdio_fallback(&mut entry, ANTIGRAVITY_MCP_URL)?;
    merge_global_mcp_entry(path, entry, None, read_only)
}

/// Merge `devmap mcp` (no `--db`) into a global host config without clobbering
/// unrelated servers, and when `project_root` is supplied (Claude Code), also
/// update owned local-scope `projects.<root>.mcpServers.devmap` entries (such
/// as stale `--db` or missing binary paths) while flagging foreign local-scope
/// entries as needing attention.
pub fn merge_global_mcp_for_project(
    path: &Path,
    executable: &Path,
    project_root: Option<&Path>,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let entry = claude::mcp_entry(executable, None, None)?;
    merge_global_mcp_entry(path, entry, project_root, read_only)
}

fn merge_global_mcp_entry(
    path: &Path,
    entry: Value,
    project_root: Option<&Path>,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let mut document = read_json_object(path)?;
    let mut removed_stale_db = false;
    let mut top_changed = false;
    let mut top_foreign = false;

    {
        let servers = mcp_servers_mut(&mut document)?;
        match servers.get(MCP_SERVER_NAME) {
            Some(existing) if existing == &entry => {}
            Some(existing) if is_owned_devmap_entry(existing) => {
                // Replace our stale `--db` form (or older absolute-path args).
                if entry_has_db_arg(existing) {
                    removed_stale_db = true;
                }
                if !read_only {
                    servers.insert(MCP_SERVER_NAME.to_string(), entry.clone());
                }
                top_changed = true;
            }
            Some(_) => {
                // Foreign `devmap` entry — leave it, report.
                top_foreign = true;
            }
            None => {
                if !read_only {
                    servers.insert(MCP_SERVER_NAME.to_string(), entry.clone());
                }
                top_changed = true;
            }
        }
    }

    let mut updated_projects = Vec::new();
    let mut foreign_projects = Vec::new();
    if let Some(root) = project_root {
        let project_keys = claude::config_scope::matching_project_keys(&document, root);
        for project_key in project_keys {
            let Some(servers) =
                claude::config_scope::project_mcp_servers_mut(&mut document, &project_key)
            else {
                continue;
            };
            match servers.get(MCP_SERVER_NAME) {
                None => {}
                Some(existing) if existing == &entry => {}
                Some(existing) if is_owned_devmap_entry(existing) => {
                    if entry_has_db_arg(existing) {
                        removed_stale_db = true;
                    }
                    if !read_only {
                        servers.insert(MCP_SERVER_NAME.to_string(), entry.clone());
                    }
                    updated_projects.push(project_key);
                }
                Some(_) => {
                    foreign_projects.push(project_key);
                }
            }
        }
    }

    let changed = top_changed || !updated_projects.is_empty();
    let needs_attention = !foreign_projects.is_empty();
    if changed && !read_only {
        write_json_pretty(path, &document)?;
    }

    let mut parts = Vec::new();
    if top_foreign {
        parts.push("devmap entry present but not owned by this installer; left unchanged".into());
    } else if top_changed {
        if removed_stale_db && updated_projects.is_empty() {
            parts.push(
                "registered global devmap mcp without --db (replaced stale --db entry)".into(),
            );
        } else {
            parts.push("registered global devmap mcp without --db".into());
        }
    } else if updated_projects.is_empty() && foreign_projects.is_empty() {
        parts.push("global devmap mcp already current".into());
    }

    if !updated_projects.is_empty() {
        let verb = if read_only { "would update" } else { "updated" };
        let scopes: Vec<String> = updated_projects
            .iter()
            .map(|k| format!("[project: {k}]"))
            .collect();
        parts.push(format!(
            "{verb} local-scope devmap mcp for {}",
            scopes.join(", ")
        ));
    }
    if !foreign_projects.is_empty() {
        let scopes: Vec<String> = foreign_projects
            .iter()
            .map(|k| format!("[project: {k}]"))
            .collect();
        parts.push(format!(
            "local-scope devmap entry for {} not owned by this installer; left unchanged",
            scopes.join(", ")
        ));
    }

    Ok(McpMergeOutcome {
        path: path.to_path_buf(),
        changed,
        removed_stale_db,
        needs_attention,
        note: parts.join("; "),
    })
}

/// The `.mcp.json` of the Dev Map plugin Claude Code loads, when the plugin is
/// enabled and that file registers `devmap`.
///
/// Read through the same resolution `devmap doctor` uses, so integrate and the
/// duplicate check agree on which copy is loaded. A plugin that is installed
/// but whose loaded copy registers no `devmap` server leaves the user-scope
/// entry as the only registration, and it is still written.
fn claude_plugin_registration(install: &claude::ClaudePluginInstall) -> Option<PathBuf> {
    if install.enabled != Some(true) {
        return None;
    }
    install
        .loaded
        .iter()
        .map(|plugin| plugin.dir.join(".mcp.json"))
        .find(|mcp| {
            read_host_config(mcp)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|document| {
                    document
                        .get("mcpServers")
                        .and_then(|servers| servers.get(MCP_SERVER_NAME))
                        .is_some()
                })
        })
}

/// The skills directory of the Dev Map plugin Claude Code loads, when the
/// plugin is enabled and that copy ships every DevMap skill.
///
/// The same resolution as [`claude_plugin_registration`], so the skills and
/// the server defer to the same copy. A loaded plugin missing any one skill is
/// not a substitute: the project copy is installed then.
pub(crate) fn claude_plugin_skills(install: &claude::ClaudePluginInstall) -> Option<PathBuf> {
    if install.enabled != Some(true) {
        return None;
    }
    install
        .loaded
        .iter()
        .map(|plugin| plugin.dir.join("skills"))
        .find(|skills| {
            claude::PLUGIN_SKILLS
                .iter()
                .all(|(name, _)| skills.join(name).join("SKILL.md").is_file())
        })
}

/// Keep a Claude Code config at `path` — user-scope `~/.claude.json` or a
/// project `.mcp.json`, named by `scope` in the notes — from registering
/// `devmap` a second time beside the enabled plugin's registration at
/// `plugin_mcp`.
///
/// Removes an unpinned entry this installer writes. When `retire_duplicates` is
/// true and `self_root` is `Some(root)`, also removes a self-owned
/// `--root <root>` project entry. Custom `--db` pins, foreign `--root` pins,
/// non-owned entries, or pinned entries when `retire_duplicates` is false are
/// left untouched and marked `needs_attention: true`. Every other key in the
/// file survives.
pub fn retire_beside_plugin(
    path: &Path,
    plugin_mcp: &Path,
    scope: &str,
    self_root: Option<&Path>,
    retire_duplicates: bool,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    if scope == "project-scope" && self_root.is_some() {
        preflight_repo_write(path)?;
    }
    let outcome = |changed: bool, needs_attention: bool, note: String| McpMergeOutcome {
        path: path.to_path_buf(),
        changed,
        removed_stale_db: false,
        needs_attention,
        note,
    };
    let plugin = plugin_mcp.display();
    let skipped = || {
        outcome(
            false,
            false,
            format!(
                "not registered here: the enabled Dev Map plugin registers devmap for Claude \
                 Code at {plugin}, and a {scope} entry would load a second server beside it"
            ),
        )
    };
    if !path.exists() {
        return Ok(skipped());
    }
    let mut document = read_json_object(path)?;
    let filter = if scope == "user-scope" {
        match self_root {
            Some(root) => claude::config_scope::ProjectFilter::Matching(root),
            None => claude::config_scope::ProjectFilter::None,
        }
    } else {
        claude::config_scope::ProjectFilter::None
    };

    let entries: Vec<(claude::config_scope::McpScope, Value)> =
        claude::config_scope::server_entries(&document, MCP_SERVER_NAME, filter)
            .into_iter()
            .map(|scoped| (scoped.scope, scoped.entry.clone()))
            .collect();
    if entries.is_empty() {
        return Ok(skipped());
    }

    let path_str = path.display().to_string();
    let mut to_remove: Vec<claude::config_scope::McpScope> = Vec::new();
    let mut attention_notes: Vec<String> = Vec::new();
    for (entry_scope, existing) in &entries {
        let loc = entry_scope.label_for(&path_str);
        if !is_owned_devmap_entry(existing) {
            attention_notes.push(format!(
                "{loc}: devmap entry present but not owned by this installer; left unchanged, \
                 though the enabled Dev Map plugin also registers devmap at {plugin}; remove one"
            ));
            continue;
        }
        if entry_is_pinned(existing) {
            let is_self_pin = entry_is_self_root_pin(existing, self_root);
            if !(retire_duplicates && is_self_pin) {
                let remediation = if is_self_pin {
                    "run `devmap integrate claude --retire-duplicates` (or `devcouncil integrate \
                     claude --apply --retire-duplicates`) to retire it"
                } else {
                    "remove one by hand (custom --db or foreign --root pins are not auto-retired \
                     by `devmap integrate claude --retire-duplicates`)"
                };
                attention_notes.push(format!(
                    "{loc}: pinned (--root/--db) devmap entry left unchanged, but Claude Code can \
                     load it as a second server beside the enabled Dev Map plugin's at {plugin}; \
                     {remediation}"
                ));
                continue;
            }
        }
        to_remove.push(entry_scope.clone());
    }

    let changed = !to_remove.is_empty();
    let needs_attention = !attention_notes.is_empty();
    if changed && !read_only {
        for remove_scope in &to_remove {
            match remove_scope {
                claude::config_scope::McpScope::User => {
                    mcp_servers_mut(&mut document)?.remove(MCP_SERVER_NAME);
                }
                claude::config_scope::McpScope::Project(project_key) => {
                    if let Some(servers) =
                        claude::config_scope::project_mcp_servers_mut(&mut document, project_key)
                    {
                        servers.remove(MCP_SERVER_NAME);
                    }
                }
            }
        }
        write_json_pretty(path, &document)?;
    }

    let mut notes = Vec::new();
    if changed {
        let verb = if read_only { "would remove" } else { "removed" };
        let scope_desc = if to_remove.len() == 1
            && matches!(to_remove[0], claude::config_scope::McpScope::User)
        {
            scope.to_string()
        } else {
            to_remove
                .iter()
                .map(|s| match s {
                    claude::config_scope::McpScope::User => scope.to_string(),
                    claude::config_scope::McpScope::Project(key) => {
                        format!("local-scope [project: {key}]")
                    }
                })
                .collect::<Vec<_>>()
                .join(" and ")
        };
        notes.push(format!(
            "{verb} the {scope_desc} devmap entry: the enabled Dev Map plugin registers devmap at \
             {plugin}, and Claude Code would load both"
        ));
    }
    notes.extend(attention_notes);

    Ok(outcome(changed, needs_attention, notes.join("; ")))
}

/// Rewrite a per-project owned `devmap` entry to `devmap --root <abs> mcp`.
///
/// Covers stale `--db` and the belt-and-braces `["mcp"]` form. `--root` is
/// insufficient for multi-tab Cursor; callers must still pass `repo_path`.
pub fn clean_project_mcp(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<Option<McpMergeOutcome>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut document = read_json_object(path)?;
    let Some(servers) = document
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
    else {
        return Ok(None);
    };
    let Some(existing) = servers.get(MCP_SERVER_NAME) else {
        return Ok(None);
    };
    if !is_owned_devmap_entry(existing) {
        return Ok(None);
    }
    let project_root = project_root_from_mcp_path(path)?;
    let replacement = claude::mcp_entry_with_root(executable, &project_root, None)?;
    if existing == &replacement {
        return Ok(None);
    }
    let removed_stale_db = entry_has_db_arg(existing);
    if !read_only {
        servers.insert(MCP_SERVER_NAME.to_string(), replacement);
        write_json_pretty(path, &document)?;
    }
    Ok(Some(McpMergeOutcome {
        path: path.to_path_buf(),
        changed: true,
        removed_stale_db,
        needs_attention: false,
        note: format!(
            "replaced per-project DevMap entry with `--root {}`; `--root` is insufficient for \
multi-tab Cursor (one shared MCP process) — always pass repo_path",
            project_root.display()
        ),
    }))
}

/// Belt-and-braces: write `devmap --root <abs> mcp` when the project has no
/// DevMap entry. Insufficient for multi-tab Cursor — that host shares one
/// process, so callers must still pass `repo_path`.
pub fn offer_project_mcp(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<Option<McpMergeOutcome>> {
    preflight_repo_write(path)?;
    let existed = path.is_file();
    let mut document = if existed {
        read_json_object(path)?
    } else {
        json!({"mcpServers": {}})
    };
    {
        let servers = match document.get("mcpServers").and_then(Value::as_object) {
            Some(servers) => servers,
            None => return Ok(None),
        };
        if servers.get(MCP_SERVER_NAME).is_some() {
            return Ok(None);
        }
    }
    let project_root = project_root_from_mcp_path(path)?;
    let replacement = claude::mcp_entry_with_root(executable, &project_root, None)?;
    if !read_only {
        let servers = mcp_servers_mut(&mut document)?;
        servers.insert(MCP_SERVER_NAME.to_string(), replacement);
        write_json_pretty(path, &document)?;
    }
    Ok(Some(McpMergeOutcome {
        path: path.to_path_buf(),
        changed: true,
        removed_stale_db: false,
        needs_attention: false,
        note: format!(
            "wrote per-project `--root {}`; `--root` is insufficient for multi-tab Cursor \
(one shared MCP process) — always pass repo_path",
            project_root.display()
        ),
    }))
}

fn is_owned_devmap_entry(entry: &Value) -> bool {
    if let Some(args) = entry.get("args").and_then(Value::as_array) {
        // Owned shapes: `["mcp"]` or `["--db", <path>, "mcp"]` with optional type/command.
        return args.last().and_then(Value::as_str) == Some("mcp");
    }
    if let Some(command) = entry.get("command").and_then(Value::as_array) {
        // Owned argv-form shapes (OpenCode): `[<bin>, ..., "mcp"]`.
        return command.len() >= 2 && command.last().and_then(Value::as_str) == Some("mcp");
    }
    false
}

fn project_root_from_mcp_path(path: &Path) -> anyhow::Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        anyhow!(
            "{}: cannot infer project root from mcp.json path",
            path.display()
        )
    })?;
    let config_dir = parent
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let root = if matches!(config_dir, ".cursor" | ".claude") {
        parent.parent().ok_or_else(|| {
            anyhow!(
                "{}: cannot infer project root from mcp.json path",
                path.display()
            )
        })?
    } else {
        parent
    };
    Ok(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
}

fn entry_has_db_arg(entry: &Value) -> bool {
    entry
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| args.iter().any(|a| a.as_str() == Some("--db")))
}

/// Whether a `devmap` server entry is pinned to one repository or store by
/// `--root` or `--db`. Doctor counts pinned entries apart from the unpinned
/// server, which is the one a second registration duplicates.
pub fn entry_is_pinned(entry: &Value) -> bool {
    entry
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .any(|a| a == "--root" || a == "--db")
        })
}

/// Whether `entry` is the exact self-owned `["--root", <this_root>, "mcp"]`
/// shape written by [`offer_project_mcp`] for `expected_root` (never matching
/// `--db` or cross-repo `--root` pins).
fn entry_is_self_root_pin(entry: &Value, expected_root: Option<&Path>) -> bool {
    let Some(expected_root) = expected_root else {
        return false;
    };
    if entry_has_db_arg(entry) {
        return false;
    }
    let Some(args) = entry.get("args").and_then(Value::as_array) else {
        return false;
    };
    let strings: Option<Vec<&str>> = args.iter().map(Value::as_str).collect();
    let Some(strings) = strings else {
        return false;
    };
    let ["--root", pinned, "mcp"] = strings.as_slice() else {
        return false;
    };
    let pinned_path = Path::new(pinned);
    if pinned_path == expected_root {
        return true;
    }
    matches!(
        (pinned_path.canonicalize(), expected_root.canonicalize()),
        (Ok(a), Ok(b)) if a == b
    )
}

/// The most a host config this module inspects may weigh.
///
/// Matches the Go host's `maxHostConfigBytes`: these are settings files, and a
/// file that large is a wedged or hostile one, not a config to merge into.
const MAX_HOST_CONFIG_BYTES: u64 = 1 << 20;

/// Read one host config with a bound and a file-type check.
///
/// Every read of an existing config in this module goes through here. A plain
/// `read_to_string` had no ceiling and no notion of what it opened, so a
/// character device or an oversized file at a known config name was read until
/// it stopped or the process did.
pub(crate) fn read_host_config(path: &Path) -> io::Result<String> {
    // Typed by `stat` before it is opened: opening a FIFO with no writer
    // blocks until one appears, so the file-type check below would never run.
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: not a regular file", path.display()),
        ));
    }
    // The `stat` above and this open are two lookups of one name, so a regular
    // file swapped for a FIFO between them would block a plain open. O_NONBLOCK
    // makes the open return at once for a FIFO, and the type is then judged on
    // the opened handle (fstat), which cannot be swapped.
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_HOST_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: {} bytes exceeds the {MAX_HOST_CONFIG_BYTES}-byte host config bound",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut text = String::new();
    // Bounded independently of the stat above: the file can grow between them.
    file.take(MAX_HOST_CONFIG_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_HOST_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: grew past the {MAX_HOST_CONFIG_BYTES}-byte host config bound",
                path.display()
            ),
        ));
    }
    Ok(text)
}

fn read_json_object(path: &Path) -> anyhow::Result<Value> {
    if !path.exists() {
        return Ok(json!({"mcpServers": {}}));
    }
    let text = read_host_config(path).with_context(|| format!("reading {}", path.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|err| {
        anyhow!(
            "{}: not strict JSON ({err}); JSON-with-comments is refused rather than rewritten",
            path.display()
        )
    })?;
    if !value.is_object() {
        bail!("{}: top-level JSON must be an object", path.display());
    }
    Ok(value)
}

fn mcp_servers_mut(document: &mut Value) -> anyhow::Result<&mut Map<String, Value>> {
    if document.get("mcpServers").is_none() {
        document
            .as_object_mut()
            .unwrap()
            .insert("mcpServers".into(), json!({}));
    }
    document
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("mcpServers must be an object"))
}

/// Refuse a repository path whose directories or final component are links,
/// before the apply writes to it. `write_atomic` refuses the same paths at
/// write time; this is the plan pass asking first, so a refusal leaves nothing
/// half-applied.
fn preflight_repo_write(path: &Path) -> anyhow::Result<()> {
    devmap_extract::safe_fs::preflight_write(path)
        .with_context(|| format!("refusing to write through {}", path.display()))
}

fn write_json_pretty(path: &Path, value: &Value) -> anyhow::Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    Ok(devmap_query::write_atomic(path, text.as_bytes()).map(|_| ())?)
}

/// Marker-owned Cursor `.cursor/hooks.json` merge.
pub fn merge_cursor_hooks(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    let expected = claude::cursor_hooks_document(executable)?;
    preflight_repo_write(path)?;
    if path.is_file() {
        let existing_text = read_host_config(path)?;
        let existing: Value = serde_json::from_str(&existing_text).map_err(|err| {
            anyhow!(
                "{}: not JSON ({err}); refuse to overwrite a broken hooks file",
                path.display()
            )
        })?;
        if existing.get("generatedBy").and_then(Value::as_str) != Some(CURSOR_HOOKS_MARKER) {
            return Ok(McpMergeOutcome {
                path: path.to_path_buf(),
                changed: false,
                removed_stale_db: false,
                needs_attention: false,
                note: "hooks.json present but not owned by DevMap; left unchanged".into(),
            });
        }
        if existing == expected {
            return Ok(McpMergeOutcome {
                path: path.to_path_buf(),
                changed: false,
                removed_stale_db: false,
                needs_attention: false,
                note: "cursor hooks already current".into(),
            });
        }
    }
    if !read_only {
        write_json_pretty(path, &expected)?;
    }
    Ok(McpMergeOutcome {
        path: path.to_path_buf(),
        changed: true,
        removed_stale_db: false,
        needs_attention: false,
        note: "wrote marker-owned .cursor/hooks.json (sessionStart, postToolUse, afterFileEdit, sessionEnd)"
            .into(),
    })
}

/// Merge `[mcp_servers.devmap]` into `~/.codex/config.toml` without touching
/// other servers.
pub fn merge_codex_mcp(
    path: &Path,
    executable: &Path,
    read_only: bool,
) -> anyhow::Result<McpMergeOutcome> {
    // This writer does not go through `mcp_entry`. The same refusal applies,
    // before the file is read, so a test-binary path cannot create or rewrite it.
    claude::refuse_hashed_test_binary(executable)?;
    let command = claude::absolute_executable(executable)?;
    let command = command
        .to_str()
        .ok_or_else(|| anyhow!("executable path is not UTF-8"))?;

    let existing = if path.is_file() {
        read_host_config(path).with_context(|| format!("reading {}", path.display()))?
    } else {
        String::new()
    };

    let mut entry = toml::Table::new();
    entry.insert("command".into(), toml::Value::String(command.to_string()));
    entry.insert(
        "args".into(),
        toml::Value::Array(vec![toml::Value::String("mcp".into())]),
    );
    let updated = splice_toml_server(path, &existing, "mcp_servers", "devmap", entry)?;
    let changed = updated.is_some();
    if let (Some(updated), false) = (updated, read_only) {
        // The JSON configs next door publish through safe_fs; a plain
        // `fs::write` here truncated whatever the name resolved to, link or
        // not, and left a half-written config behind on a failed write.
        devmap_query::write_atomic(path, updated.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }

    Ok(McpMergeOutcome {
        path: path.to_path_buf(),
        changed,
        removed_stale_db: false,
        needs_attention: false,
        note: if changed {
            "merged [mcp_servers.devmap] into Codex config.toml".into()
        } else {
            "Codex mcp_servers.devmap already current".into()
        },
    })
}

/// What [`write_codex_plugin_assets`] did: the outcomes to report, and the
/// files it left alone because this installer did not generate them. A kept file
/// means DevMap's plugin is not installed, so `--check` must not call it clean.
#[derive(Debug, Default)]
pub struct PluginAssets {
    pub outcomes: Vec<McpMergeOutcome>,
    pub kept: Vec<PathBuf>,
}

/// Write `.codex-plugin/plugin.json` and `.codex-plugin/hooks/hooks.json`.
///
/// Both files sit at a path a person may already use for their own Codex
/// plugin, so neither is replaced on the strength of "the bytes differ":
///
/// - A read error other than "not found" is an error. It was an empty document
///   before, which made a file this module could not open look absent and then
///   overwrote it.
/// - A file this installer did not generate ([`generated_manifest`],
///   [`generated_hooks`]) is left byte-identical and listed in
///   [`PluginAssets::kept`]. With `force` it must be a regular file (a link
///   is refused before anything is saved), is saved beside itself under the
///   `<name>.devcouncil-backup-<id>` name the Go side's `backupBeside` uses, and
///   is then replaced; if the replacement fails the backup is removed again.
/// - A file this installer did generate, from an older release, is updated in
///   place with no backup.
pub fn write_codex_plugin_assets(
    plugin_dir: &Path,
    _hooks_dir: &Path,
    executable: &Path,
    read_only: bool,
    force: bool,
) -> anyhow::Result<PluginAssets> {
    let mut assets = PluginAssets::default();
    let version = env!("CARGO_PKG_VERSION");
    let manifest = claude::codex_plugin_manifest(Some(version))?;
    let manifest_path = plugin_dir.join("plugin.json");
    let hooks = claude::codex_hooks_block(executable, &["hook".to_string()])?;
    let hooks_path = plugin_dir.join("hooks").join("hooks.json");
    let mcp = claude::plugin_mcp_config(executable, Path::new(""))?;
    let mcp_path = plugin_dir.join(".mcp.json");

    let skill_targets: Vec<(PathBuf, &str, String)> = claude::PLUGIN_SKILLS
        .iter()
        .map(|(name, body)| {
            let mut text = (*body).to_string();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            (
                plugin_dir.join("skills").join(name).join("SKILL.md"),
                *name,
                text,
            )
        })
        .collect();

    for target in [&manifest_path, &hooks_path, &mcp_path]
        .into_iter()
        .chain(skill_targets.iter().map(|(path, _, _)| path))
    {
        devmap_extract::safe_fs::preflight_write(target).with_context(|| {
            format!(
                "refusing to write through {}; move it aside to let DevMap write its own",
                target.display()
            )
        })?;
    }
    type Generated = fn(&Value) -> bool;
    let documents: [(&PathBuf, &Value, &str, Generated); 3] = [
        (
            &manifest_path,
            &manifest,
            "wrote .codex-plugin/plugin.json",
            generated_manifest,
        ),
        (
            &hooks_path,
            &hooks,
            "wrote .codex-plugin/hooks/hooks.json",
            generated_hooks,
        ),
        (
            &mcp_path,
            &mcp,
            "wrote .codex-plugin/.mcp.json",
            generated_plugin_mcp,
        ),
    ];
    for (path, value, note, generated) in documents {
        let pretty = {
            let mut text = serde_json::to_string_pretty(value)?;
            text.push('\n');
            text
        };
        let mut replaced: Option<Vec<u8>> = None;
        match read_host_config(path) {
            Ok(existing) if existing == pretty => continue,
            Ok(existing) => {
                let ours = serde_json::from_str::<Value>(&existing)
                    .map(|document| generated(&document))
                    .unwrap_or(false);
                if !ours {
                    if !force {
                        assets.kept.push(path.to_path_buf());
                        assets.outcomes.push(McpMergeOutcome {
                            path: path.to_path_buf(),
                            changed: false,
                            removed_stale_db: false,
                            needs_attention: false,
                            note: format!(
                                "{} present but not generated by DevMap; left unchanged, so DevMap's \
                                 Codex plugin is not installed (--force saves it beside itself and \
                                 replaces it)",
                                path.display()
                            ),
                        });
                        continue;
                    }
                    // Before anything is saved: a link or a device cannot be
                    // replaced by the writer, and a backup made first would be
                    // left behind by every refused run.
                    devmap_extract::safe_fs::inspect_regular(path).map_err(|err| {
                        anyhow!(
                            "{}: {err}; --force replaces only a regular file, so move it aside",
                            path.display()
                        )
                    })?;
                    replaced = Some(existing.into_bytes());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                bail!(
                    "{}: {err}; not replacing a document this installer could not read \
                     (move it aside to let DevMap write its own)",
                    path.display()
                );
            }
        }
        let note = match (&replaced, read_only) {
            (None, _) => note.to_string(),
            (Some(_), true) => format!(
                "would back up {0} to {0}.devcouncil-backup-<id> and replace it",
                path.display()
            ),
            (Some(previous), false) => {
                let saved = backup_beside(path, previous)
                    .with_context(|| format!("backing up {}", path.display()))?;
                if let Err(err) = write_json_pretty(path, value) {
                    let _ = fs::remove_file(&saved);
                    return Err(err);
                }
                format!("{note}; the previous file is saved as {}", saved.display())
            }
        };
        if replaced.is_none() && !read_only {
            write_json_pretty(path, value)?;
        }
        assets.outcomes.push(McpMergeOutcome {
            path: path.to_path_buf(),
            changed: true,
            removed_stale_db: false,
            needs_attention: false,
            note,
        });
    }

    for (path, name, expected) in &skill_targets {
        let mut replaced: Option<Vec<u8>> = None;
        match read_host_config(path) {
            Ok(existing) if existing == *expected => continue,
            Ok(existing) => {
                if !generated_plugin_skill(name, &existing) {
                    if !force {
                        assets.kept.push(path.clone());
                        assets.outcomes.push(McpMergeOutcome {
                            path: path.clone(),
                            changed: false,
                            removed_stale_db: false,
                            needs_attention: false,
                            note: format!(
                                "{} present but not generated by DevMap; left unchanged, so DevMap's \
                                 Codex plugin is not installed (--force saves it beside itself and \
                                 replaces it)",
                                path.display()
                            ),
                        });
                        continue;
                    }
                    devmap_extract::safe_fs::inspect_regular(path).map_err(|err| {
                        anyhow!(
                            "{}: {err}; --force replaces only a regular file, so move it aside",
                            path.display()
                        )
                    })?;
                    replaced = Some(existing.into_bytes());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                bail!(
                    "{}: {err}; not replacing a document this installer could not read \
                     (move it aside to let DevMap write its own)",
                    path.display()
                );
            }
        }
        let base_note = format!("wrote .codex-plugin/skills/{name}/SKILL.md");
        let note = match (&replaced, read_only) {
            (None, _) => base_note,
            (Some(_), true) => format!(
                "would back up {0} to {0}.devcouncil-backup-<id> and replace it",
                path.display()
            ),
            (Some(previous), false) => {
                let saved = backup_beside(path, previous)
                    .with_context(|| format!("backing up {}", path.display()))?;
                if let Err(err) = devmap_query::write_atomic(path, expected.as_bytes()) {
                    let _ = fs::remove_file(&saved);
                    return Err(err.into());
                }
                format!(
                    "{base_note}; the previous file is saved as {}",
                    saved.display()
                )
            }
        };
        if replaced.is_none() && !read_only {
            devmap_query::write_atomic(path, expected.as_bytes())?;
        }
        assets.outcomes.push(McpMergeOutcome {
            path: path.clone(),
            changed: true,
            removed_stale_db: false,
            needs_attention: false,
            note,
        });
    }

    Ok(assets)
}

/// True when `document` is a `{"mcpServers": {"devmap": <owned>}}` plugin MCP
/// config generated by DevMap.
fn generated_plugin_mcp(document: &Value) -> bool {
    let Some(object) = document.as_object() else {
        return false;
    };
    if object.len() != 1 {
        return false;
    }
    let Some(servers) = object.get("mcpServers").and_then(Value::as_object) else {
        return false;
    };
    servers.len() == 1
        && servers
            .get(MCP_SERVER_NAME)
            .is_some_and(is_owned_devmap_entry)
}

/// True when `existing` looks like a DevMap-generated `SKILL.md` for `name`.
fn generated_plugin_skill(name: &str, existing: &str) -> bool {
    let normalized = existing.replace("\r\n", "\n");
    normalized.starts_with(&format!("---\nname: {name}\n"))
        && normalized.contains("devmap gap-record")
}

/// Render the Antigravity DevMap sidecar manifest from
/// `antigravity/sidecars/devmap/sidecar.json` with `command` set to the
/// validated executable path and, when `project_root` is provided, `--root`
/// prepended to `args` so project sidecars resolve the repository store even
/// when started outside the repository directory.
fn antigravity_sidecar_document(
    executable: &Path,
    project_root: Option<&Path>,
) -> anyhow::Result<Value> {
    let mut doc: Value = serde_json::from_str(ANTIGRAVITY_SIDECAR_SPEC)
        .context("parsing embedded antigravity/sidecars/devmap/sidecar.json")?;
    let exe_str = executable.to_str().ok_or_else(|| {
        anyhow!(
            "executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?;
    let object = doc
        .as_object_mut()
        .ok_or_else(|| anyhow!("antigravity sidecar spec is not a JSON object"))?;
    object.insert("command".into(), json!(exe_str));
    if let Some(root) = project_root {
        let root_str = root
            .to_str()
            .ok_or_else(|| anyhow!("project root is not valid UTF-8: {}", root.display()))?;
        let args = object
            .get_mut("args")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| anyhow!("antigravity sidecar spec has no args array"))?;
        args.splice(0..0, [json!("--root"), json!(root_str)]);
    }
    Ok(doc)
}

struct AntigravityUserAssetsOutcome {
    kept: bool,
    skills_check_ok: bool,
}

fn sync_antigravity_user_assets(
    home: &Path,
    executable: &Path,
    dry_run: bool,
    check: bool,
    force: bool,
    report: &mut IntegrateReport,
) -> anyhow::Result<AntigravityUserAssetsOutcome> {
    let user_sidecar = home
        .join(".gemini")
        .join("antigravity")
        .join("sidecars")
        .join("devmap")
        .join("sidecar.json");
    let user_assets = write_antigravity_sidecar_manifest(
        &user_sidecar,
        executable,
        None,
        dry_run || check,
        force,
    )?;
    let kept = !user_assets.kept.is_empty();
    report.kept.extend(user_assets.kept.iter().cloned());
    report.hooks.extend(user_assets.outcomes);
    for path in &user_assets.kept {
        report.notes.push(format!(
            "antigravity: {} was not generated by DevMap and was left unchanged; \
             --force saves it beside itself and replaces it",
            path.display()
        ));
    }

    let user_skills = sync_antigravity_user_skills(home, dry_run, check)?;
    report.skills_written.extend(user_skills.written);
    report.skills_differing.extend(user_skills.differing);
    for path in &user_skills.kept {
        report.notes.push(format!(
            "antigravity: {} is unmanaged, locally modified or behind a symlink and was left \
             unchanged, so DevMap's copy of this skill is not installed; move it (or the \
             symlink) aside to install it",
            path.display()
        ));
    }
    report.kept.extend(user_skills.kept);
    Ok(AntigravityUserAssetsOutcome {
        kept,
        skills_check_ok: user_skills.check_ok,
    })
}

fn generated_antigravity_sidecar(document: &Value) -> bool {
    let Some(object) = document.as_object() else {
        return false;
    };
    object.get("display_name").and_then(Value::as_str) == Some("DevMap Code Graph Explorer")
        && object
            .get("args")
            .and_then(Value::as_array)
            .is_some_and(|args| args.iter().any(|a| a.as_str() == Some("mcp")))
}

fn write_antigravity_sidecar_manifest(
    path: &Path,
    executable: &Path,
    project_root: Option<&Path>,
    read_only: bool,
    force: bool,
) -> anyhow::Result<PluginAssets> {
    let mut assets = PluginAssets::default();
    let doc = antigravity_sidecar_document(executable, project_root)?;
    let pretty = {
        let mut text = serde_json::to_string_pretty(&doc)?;
        text.push('\n');
        text
    };
    let mut replaced: Option<Vec<u8>> = None;
    match read_host_config(path) {
        Ok(existing) if existing == pretty => return Ok(assets),
        Ok(existing) => {
            let ours = serde_json::from_str::<Value>(&existing)
                .map(|document| generated_antigravity_sidecar(&document))
                .unwrap_or(false);
            if !ours {
                if !force {
                    assets.kept.push(path.to_path_buf());
                    assets.outcomes.push(McpMergeOutcome {
                        path: path.to_path_buf(),
                        changed: false,
                        removed_stale_db: false,
                        needs_attention: false,
                        note: format!(
                            "{} present but not generated by DevMap; left unchanged \
                             (--force saves it beside itself and replaces it)",
                            path.display()
                        ),
                    });
                    return Ok(assets);
                }
                devmap_extract::safe_fs::inspect_regular(path).map_err(|err| {
                    anyhow!(
                        "{}: {err}; --force replaces only a regular file, so move it aside",
                        path.display()
                    )
                })?;
                replaced = Some(existing.into_bytes());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            bail!(
                "{}: {err}; not replacing a document this installer could not read \
                 (move it aside to let DevMap write its own)",
                path.display()
            );
        }
    }
    let base_note = format!("wrote {}", path.display());
    let note = match (&replaced, read_only) {
        (None, _) => base_note,
        (Some(_), true) => format!(
            "would back up {0} to {0}.devcouncil-backup-<id> and replace it",
            path.display()
        ),
        (Some(previous), false) => {
            let saved = backup_beside(path, previous)
                .with_context(|| format!("backing up {}", path.display()))?;
            if let Err(err) = write_json_pretty(path, &doc) {
                let _ = fs::remove_file(&saved);
                return Err(err);
            }
            format!(
                "{base_note}; the previous file is saved as {}",
                saved.display()
            )
        }
    };
    if replaced.is_none() && !read_only {
        write_json_pretty(path, &doc)?;
    }
    assets.outcomes.push(McpMergeOutcome {
        path: path.to_path_buf(),
        changed: true,
        removed_stale_db: false,
        needs_attention: false,
        note,
    });
    Ok(assets)
}

/// Sync the 5 embedded DevMap skills into `~/.gemini/antigravity/skills`,
/// leaving an unmanaged or edited one as it is.
fn sync_antigravity_user_skills(
    home: &Path,
    dry_run: bool,
    check: bool,
) -> anyhow::Result<skills::SkillInstallReport> {
    let antigravity_dir = home.join(".gemini").join("antigravity");
    if !antigravity_dir.exists() {
        if dry_run || check {
            let differing: Vec<PathBuf> = claude::PLUGIN_SKILLS
                .iter()
                .map(|(name, _)| antigravity_dir.join("skills").join(name).join("SKILL.md"))
                .collect();
            return Ok(skills::SkillInstallReport {
                check_ok: false,
                matched: differing.len(),
                differing,
                written: Vec::new(),
                kept: Vec::new(),
                receipt: antigravity_dir.join(skills::RECEIPT_REL),
                notes: Vec::new(),
            });
        }
        fs::create_dir_all(&antigravity_dir)
            .with_context(|| format!("creating {}", antigravity_dir.display()))?;
    }
    skills::install_devmap_skills_keeping_foreign(&antigravity_dir, &["skills"], dry_run, check)
}

/// True when `document` has the shape [`claude::codex_plugin_manifest`] emits,
/// whatever release wrote it: the keys that function sets and no others, under
/// this installer's plugin name. A manifest with an extra key, or another
/// name, is somebody's own.
fn generated_manifest(document: &Value) -> bool {
    let Some(object) = document.as_object() else {
        return false;
    };
    object.get("name").and_then(Value::as_str) == Some(claude::PLUGIN_NAME)
        && object.get("hooks").and_then(Value::as_str) == Some("./hooks/hooks.json")
        && object.keys().all(|key| {
            matches!(
                key.as_str(),
                "name" | "description" | "version" | "hooks" | "mcpServers" | "skills"
            )
        })
}

/// True when `document` is a `{"hooks": {...}}` block whose every handler is
/// one `claude::codex_hooks_block` writes ([`is_devmap_hook_command`]). One
/// handler of anybody else's makes the whole file theirs.
fn generated_hooks(document: &Value) -> bool {
    let Some(object) = document.as_object() else {
        return false;
    };
    if object.len() != 1 {
        return false;
    }
    let Some(events) = object.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    let mut handlers = 0usize;
    for groups in events.values() {
        let Some(groups) = groups.as_array() else {
            return false;
        };
        for group in groups {
            let Some(group_handlers) = group.get("hooks").and_then(Value::as_array) else {
                return false;
            };
            for handler in group_handlers {
                let ours = handler.get("type").and_then(Value::as_str) == Some("command")
                    && handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_devmap_hook_command);
                if !ours {
                    return false;
                }
                handlers += 1;
            }
        }
    }
    handlers > 0
}

/// True for `<exe> hook <event>`, where `<exe>` is what DevMap writes or wrote
/// for its own binary: a quoted absolute path to an executable named `devmap`,
/// or the bare name `devmap` ([`claude::plugin_command`] emits it when `devmap`
/// on `PATH` is this binary). `'…'` is the form written now
/// (`shell_single_quote`, with `'\''` for an apostrophe), `"…"` an earlier
/// release's. The event must be one DevMap installs a handler for. `dev hook
/// pre-tool-use` and `npx husky hook stop` are other tools' hooks.
fn is_devmap_hook_command(command: &str) -> bool {
    let Some((executable, tail)) = split_quoted_word(command) else {
        return false;
    };
    let is_devmap = executable == claude::PLUGIN_NAME
        || (Path::new(&executable).is_absolute()
            && Path::new(&executable).file_name().is_some_and(|name| {
                // Exactly `devmap`, or `devmap.exe` (any case, on every platform):
                // `devmap.sh` or `devmap.py` is somebody's wrapper, not this binary.
                name == claude::PLUGIN_NAME
                    || name
                        .to_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case("devmap.exe"))
            }));
    is_devmap
        && tail
            .strip_prefix(" hook ")
            .is_some_and(|event| claude::DEVMAP_HOOKS.iter().any(|h| h.hook_event == event))
}

/// Split the shell word at the start of `command` into its value and the rest.
/// Understands only what DevMap writes: a bare word, a `"…"` word (`WindowsCmd`
/// or earlier releases), the `'…'` form `shell_single_quote` produces
/// (`PosixSh`, where an apostrophe inside is spelled `'\''`), and PowerShell's
/// `& '…'` form (`WindowsPowerShell`, where an apostrophe inside is spelled
/// `''`). Anything else is not a word this module wrote.
fn split_quoted_word(command: &str) -> Option<(String, &str)> {
    if let Some(after_amp) = command.strip_prefix('&') {
        if let Some(mut rest) = after_amp.trim_start().strip_prefix('\'') {
            let mut value = String::new();
            loop {
                let end = rest.find('\'')?;
                value.push_str(&rest[..end]);
                rest = &rest[end + 1..];
                match rest.strip_prefix('\'') {
                    Some(after) => {
                        value.push('\'');
                        rest = after;
                    }
                    None => return Some((value, rest)),
                }
            }
        }
    }
    match command.chars().next()? {
        '"' => {
            let rest = &command[1..];
            let end = rest.find('"')?;
            Some((rest[..end].to_string(), &rest[end + 1..]))
        }
        '\'' => {
            let mut value = String::new();
            let mut rest = &command[1..];
            loop {
                let end = rest.find('\'')?;
                value.push_str(&rest[..end]);
                rest = &rest[end + 1..];
                match rest.strip_prefix("\\''") {
                    Some(after) => {
                        value.push('\'');
                        rest = after;
                    }
                    None => return Some((value, rest)),
                }
            }
        }
        _ => {
            let end = command.find(' ').unwrap_or(command.len());
            Some((command[..end].to_string(), &command[end..]))
        }
    }
}

/// Save `content` beside `path` as `<name>.devcouncil-backup-<id>` through a
/// pinned parent directory, created exclusively so an earlier backup is never
/// overwritten, and return where it went. A backup that could not be written in
/// full is removed rather than left looking like a copy.
fn backup_beside(path: &Path, content: &[u8]) -> io::Result<PathBuf> {
    use devmap_extract::safe_fs::{Access, Creation, PinnedDir};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "document has no file name"))?;
    let parent = PinnedDir::open(path.parent().unwrap_or(Path::new(".")), false)?;
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let mut leaf = name.to_os_string();
        leaf.push(format!(
            ".devcouncil-backup-{:x}{:x}{:x}",
            std::process::id(),
            nanos,
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match parent.open_file(&leaf, Access::ReadWrite, Creation::New) {
            Ok(mut file) => {
                if let Err(err) = file.rewrite(content) {
                    drop(file);
                    let _ = parent.remove_child(&leaf);
                    return Err(err);
                }
                return Ok(path.with_file_name(leaf));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no unused backup name after 16 tries",
    ))
}

#[cfg(test)]
mod plugin_asset_tests {
    use super::*;

    /// Absolute on the platform under test (see `claude::absolute_fixture_slashed`).
    const EXE: &str = if cfg!(windows) {
        "C:/opt/devmap/bin/devmap"
    } else {
        "/opt/devmap/bin/devmap"
    };
    /// The drive a fixture path needs to be absolute here: none on Unix.
    const DRIVE: &str = if cfg!(windows) { "C:" } else { "" };

    fn scratch(label: &str) -> PathBuf {
        crate::testdir::create(&format!("plugin-assets-{label}"))
    }

    fn plan_assets(plugin: &Path, read_only: bool, force: bool) -> anyhow::Result<PluginAssets> {
        write_codex_plugin_assets(
            plugin,
            &plugin.join("hooks"),
            Path::new(EXE),
            read_only,
            force,
        )
    }

    fn write_assets(
        plugin: &Path,
        read_only: bool,
        force: bool,
    ) -> anyhow::Result<Vec<McpMergeOutcome>> {
        plan_assets(plugin, read_only, force).map(|assets| assets.outcomes)
    }

    fn backups_of(dir: &Path, name: &str) -> Vec<PathBuf> {
        let prefix = format!("{name}.devcouncil-backup-");
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|leaf| leaf.to_str())
                    .is_some_and(|leaf| leaf.starts_with(&prefix))
            })
            .collect()
    }

    const FOREIGN_MANIFEST: &str =
        "{\n  \"name\": \"my-own-plugin\",\n  \"skills\": \"./skills\"\n}\n";

    #[test]
    fn a_foreign_plugin_manifest_is_left_byte_identical_without_force() {
        let dir = scratch("foreign");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.json"), FOREIGN_MANIFEST).unwrap();
        let outcomes = write_assets(&plugin, false, false).unwrap();
        assert_eq!(
            fs::read_to_string(plugin.join("plugin.json")).unwrap(),
            FOREIGN_MANIFEST
        );
        assert!(backups_of(&plugin, "plugin.json").is_empty());
        let kept = outcomes
            .iter()
            .find(|o| o.path.ends_with("plugin.json"))
            .expect("the kept manifest is reported");
        assert!(!kept.changed, "{kept:?}");
        assert!(kept.note.contains("not generated by DevMap"), "{kept:?}");
        // The hooks file beside it is still this installer's to write.
        assert!(plugin.join("hooks").join("hooks.json").is_file());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn force_saves_a_foreign_manifest_beside_itself_then_replaces_it() {
        let dir = scratch("force");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.json"), FOREIGN_MANIFEST).unwrap();
        let outcomes = write_assets(&plugin, false, true).unwrap();
        let saved = backups_of(&plugin, "plugin.json");
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert_eq!(fs::read_to_string(&saved[0]).unwrap(), FOREIGN_MANIFEST);
        let written: Value =
            serde_json::from_str(&fs::read_to_string(plugin.join("plugin.json")).unwrap()).unwrap();
        assert_eq!(written["name"], claude::PLUGIN_NAME);
        let note = &outcomes
            .iter()
            .find(|o| o.path.ends_with("plugin.json"))
            .unwrap()
            .note;
        assert!(note.contains(&saved[0].display().to_string()), "{note}");
        // A second forced run finds its own file: nothing to save again.
        write_assets(&plugin, false, true).unwrap();
        assert_eq!(backups_of(&plugin, "plugin.json").len(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_dry_run_with_force_neither_writes_nor_saves() {
        let dir = scratch("force-dry");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.json"), FOREIGN_MANIFEST).unwrap();
        let outcomes = write_assets(&plugin, true, true).unwrap();
        assert!(outcomes
            .iter()
            .any(|o| o.path.ends_with("plugin.json") && o.changed));
        assert_eq!(
            fs::read_to_string(plugin.join("plugin.json")).unwrap(),
            FOREIGN_MANIFEST
        );
        assert!(backups_of(&plugin, "plugin.json").is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unreadable_manifest_refuses_instead_of_reading_as_empty() {
        let dir = scratch("unreadable");
        let plugin = dir.join(".codex-plugin");
        // A directory at the manifest path: it opens, and is not a file.
        fs::create_dir_all(plugin.join("plugin.json")).unwrap();
        for force in [false, true] {
            let err = write_assets(&plugin, false, force).unwrap_err();
            assert!(err.to_string().contains("plugin.json"), "{err}");
            assert!(plugin.join("plugin.json").is_dir(), "force={force}");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_permission_denied_manifest_refuses_instead_of_being_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("denied");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        let path = plugin.join("plugin.json");
        fs::write(&path, FOREIGN_MANIFEST).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
        if fs::File::open(&path).is_ok() {
            // A user that bypasses file modes: the case cannot arise.
            fs::remove_dir_all(&dir).ok();
            return;
        }
        let err = write_assets(&plugin, false, false).unwrap_err();
        assert!(err.to_string().contains("plugin.json"), "{err}");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), FOREIGN_MANIFEST);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_manifest_an_earlier_release_generated_is_still_updated_in_place() {
        let dir = scratch("generated");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("plugin.json"),
            "{\n  \"name\": \"devmap\",\n  \"description\": \"an older description\",\n  \"version\": \"0.0.1\",\n  \"hooks\": \"./hooks/hooks.json\"\n}\n",
        )
        .unwrap();
        let outcomes = write_assets(&plugin, false, false).unwrap();
        let written: Value =
            serde_json::from_str(&fs::read_to_string(plugin.join("plugin.json")).unwrap()).unwrap();
        assert_eq!(written["version"], env!("CARGO_PKG_VERSION"));
        assert!(outcomes
            .iter()
            .any(|o| o.path.ends_with("plugin.json") && o.changed));
        assert!(backups_of(&plugin, "plugin.json").is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_hooks_file_with_a_handler_of_the_users_is_kept_without_force() {
        let dir = scratch("foreign-hooks");
        let plugin = dir.join(".codex-plugin");
        let hooks = plugin.join("hooks").join("hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let theirs = "{\"hooks\":{\"PostToolUse\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"./lint.sh\"}]}]}}";
        fs::write(&hooks, theirs).unwrap();
        write_assets(&plugin, false, false).unwrap();
        assert_eq!(fs::read_to_string(&hooks).unwrap(), theirs);
        write_assets(&plugin, false, true).unwrap();
        assert_eq!(
            fs::read_to_string(&backups_of(hooks.parent().unwrap(), "hooks.json")[0]).unwrap(),
            theirs
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_opencode_module_refuses_instead_of_reading_as_absent() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("opencode-module");
        let module = devmap_extract::paths::state_dir(&root)
            .join("integrations")
            .join(OPENCODE_PLUGIN_FILE);
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::write(&module, "// the user's own module\n").unwrap();
        fs::set_permissions(&module, fs::Permissions::from_mode(0o200)).unwrap();
        if fs::File::open(&module).is_ok() {
            // A user that bypasses file modes: the case cannot arise.
            fs::remove_dir_all(&root).ok();
            return;
        }
        let err = merge_opencode_plugin(&root, Path::new(EXE), false).unwrap_err();
        assert!(err.to_string().contains(OPENCODE_PLUGIN_FILE), "{err}");
        fs::set_permissions(&module, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::read_to_string(&module).unwrap(),
            "// the user's own module\n"
        );
        fs::remove_dir_all(&root).ok();
    }
    #[test]
    fn another_tools_hook_commands_are_not_devmaps() {
        let dir = scratch("other-hooks");
        let plugin = dir.join(".codex-plugin");
        let hooks = plugin.join("hooks").join("hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let theirs = "{\"hooks\":{\"PreToolUse\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"dev hook pre-tool-use\"}]}],\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"npx husky hook stop\"}]}]}}";
        fs::write(&hooks, theirs).unwrap();
        let assets = plan_assets(&plugin, false, false).unwrap();
        assert_eq!(fs::read_to_string(&hooks).unwrap(), theirs);
        assert!(assets.kept.iter().any(|p| p.ends_with("hooks.json")));
        assert!(backups_of(hooks.parent().unwrap(), "hooks.json").is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    /// The earlier form is the quoting this platform no longer writes: `"…"`
    /// on Unix. On Windows `"…"` is the current `cmd.exe` form, and releases
    /// before the shell dialects wrote `'…'` there.
    #[test]
    fn a_hooks_file_in_the_earlier_double_quoted_form_is_still_updated() {
        let dir = scratch("old-quoting");
        let plugin = dir.join(".codex-plugin");
        let hooks = plugin.join("hooks").join("hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        write_assets(&plugin, false, false).unwrap();
        let current = fs::read_to_string(&hooks).unwrap();
        let (single, double) = (format!("'{EXE}'"), format!("\\\"{EXE}\\\""));
        let old = if cfg!(windows) {
            current.replace(&double, &single)
        } else {
            current.replace(&single, &double)
        };
        assert_ne!(old, current, "the fixture must change the quoting");
        fs::write(&hooks, &old).unwrap();
        let assets = plan_assets(&plugin, false, false).unwrap();
        assert!(assets.kept.is_empty(), "{:?}", assets.kept);
        assert_eq!(fs::read_to_string(&hooks).unwrap(), current);
        assert!(backups_of(hooks.parent().unwrap(), "hooks.json").is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_kept_foreign_manifest_is_listed_for_the_caller_to_report() {
        let dir = scratch("kept-listed");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.json"), FOREIGN_MANIFEST).unwrap();
        let assets = plan_assets(&plugin, true, false).unwrap();
        assert_eq!(assets.kept, [plugin.join("plugin.json")]);
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn force_refuses_a_linked_manifest_before_saving_anything() {
        let dir = scratch("linked");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        let elsewhere = dir.join("mine.json");
        fs::write(&elsewhere, FOREIGN_MANIFEST).unwrap();
        std::os::unix::fs::symlink(&elsewhere, plugin.join("plugin.json")).unwrap();
        for read_only in [true, false, false] {
            let err = plan_assets(&plugin, read_only, true).unwrap_err();
            assert!(err.to_string().contains("plugin.json"), "{err}");
            assert!(err.to_string().contains("move it aside"), "{err}");
            assert!(backups_of(&plugin, "plugin.json").is_empty());
        }
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), FOREIGN_MANIFEST);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_dry_run_with_force_says_it_would_back_up_and_replace() {
        let dir = scratch("force-plan-note");
        let plugin = dir.join(".codex-plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.json"), FOREIGN_MANIFEST).unwrap();
        let outcomes = write_assets(&plugin, true, true).unwrap();
        let note = &outcomes
            .iter()
            .find(|o| o.path.ends_with("plugin.json"))
            .unwrap()
            .note;
        assert!(note.contains("would back up"), "{note}");
        assert!(note.contains(".devcouncil-backup-"), "{note}");
        assert!(!note.starts_with("wrote"), "{note}");
        fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn hooks_written_for_a_bare_executable_name_are_devmaps() {
        // New hook emission refuses relative/bare executables (a7452dcb);
        // ownership recognition still identifies bare-name hooks written by
        // earlier releases.
        assert!(claude::codex_hooks_block(Path::new("devmap"), &["hook".to_string()]).is_err());
        let bare = serde_json::json!({"hooks": {"SessionStart": [{"hooks": [
            {"type": "command", "command": "devmap hook session-start"}]}]}});
        assert!(is_devmap_hook_command("devmap hook session-start"));
        assert!(generated_hooks(&bare), "{bare}");
        // The double-quoted bare form of an earlier release, with an event
        // Codex no longer gets (case L).
        let old = serde_json::json!({"hooks": {"PostToolUseFailure": [{"hooks": [
            {"type": "command", "command": "\"devmap\" hook post-tool-use"}]}]}});
        assert!(is_devmap_hook_command("\"devmap\" hook post-tool-use"));
        assert!(generated_hooks(&old), "{old}");
        assert!(!is_devmap_hook_command("devmapper hook stop"));
        assert!(!is_devmap_hook_command("'devmap' hookx stop"));
    }

    #[test]
    fn a_path_with_an_apostrophe_in_it_is_still_devmaps() {
        let exe = &PathBuf::from(format!("{DRIVE}/opt/it's/devmap"));
        let hooks = claude::codex_hooks_block(exe, &["hook".to_string()]).unwrap();
        let command = hooks["hooks"].as_object().unwrap().values().next().unwrap()[0]["hooks"][0]
            ["command"]
            .as_str()
            .unwrap();
        let expected_prefix = if cfg!(windows) {
            format!("\"{DRIVE}/opt/it's/devmap\" hook ")
        } else {
            format!("'{DRIVE}/opt/it'\\''s/devmap' hook ")
        };
        assert!(command.starts_with(&expected_prefix), "{command}");
        assert!(generated_hooks(&hooks), "{hooks}");
        assert!(!is_devmap_hook_command("'/opt/it'\\''s/other' hook stop"));
    }

    #[test]
    fn all_three_shell_dialects_round_trip_through_is_devmap_hook_command() {
        use crate::hook::HookShellDialect;

        assert_eq!(
            split_quoted_word(r"& 'C:\Users\100%dev\O''Brien\devmap.exe' hook session-start"),
            Some((
                r"C:\Users\100%dev\O'Brien\devmap.exe".to_string(),
                " hook session-start"
            ))
        );
        assert_eq!(
            split_quoted_word(r#""C:\Users\R&D\devmap.exe" hook post-tool-use"#),
            Some((
                r"C:\Users\R&D\devmap.exe".to_string(),
                " hook post-tool-use"
            ))
        );

        let exe = PathBuf::from(format!("{DRIVE}/opt/R&D/O'Brien/devmap"));
        for dialect in [
            HookShellDialect::PosixSh,
            HookShellDialect::WindowsCmd,
            HookShellDialect::WindowsPowerShell,
        ] {
            let block = claude::hooks_block_with_dialect(&exe, &["hook".to_string()], dialect)
                .unwrap_or_else(|err| panic!("{dialect:?}: {err}"));
            assert!(generated_hooks(&block), "{dialect:?}: {block}");
        }

        // PowerShell form with `%` in path also round-trips.
        let pct_exe = PathBuf::from(format!("{DRIVE}/opt/100%dev/O'Brien/devmap.exe"));
        let ps_block = claude::hooks_block_with_dialect(
            &pct_exe,
            &["hook".to_string()],
            HookShellDialect::WindowsPowerShell,
        )
        .unwrap();
        assert!(generated_hooks(&ps_block), "{ps_block}");

        // Relative or non-DevMap PowerShell commands are rejected.
        assert!(!is_devmap_hook_command("& './devmap' hook session-start"));
        assert!(!is_devmap_hook_command(&format!(
            "& '{DRIVE}/opt/O''Brien/other.exe' hook stop"
        )));
        assert!(!is_devmap_hook_command(&format!(
            "& '{DRIVE}/opt/devmap.sh' hook session-start"
        )));
        assert!(!is_devmap_hook_command("& 'devmap' hookx stop"));
    }
    #[test]
    fn only_a_file_named_devmap_is_devmaps_executable() {
        assert!(!is_devmap_hook_command(
            "'/opt/devmap.sh' hook session-start"
        ));
        assert!(!is_devmap_hook_command(
            "'/opt/devmap.py' hook session-start"
        ));
        assert!(is_devmap_hook_command(&format!(
            "'{DRIVE}/opt/devmap' hook session-start"
        )));
        assert!(is_devmap_hook_command(&format!(
            "'{DRIVE}/opt/devmap.exe' hook session-start"
        )));
        #[cfg(windows)]
        assert!(is_devmap_hook_command(
            "'C:\\x\\devmap.exe' hook session-start"
        ));
    }
}

/// Build a minimal map value for integrate when the store is unavailable.
pub fn empty_map() -> Value {
    json!({})
}

/// The `command` of the `devmap` server that the host document at `path`
/// registers, read as the integrator itself reads it.
///
/// `project_scope` is true for a document in `report.project_mcp` and false for
/// one in `report.global_mcp`. A project document is read without following a
/// link ([`read_project_doc`]); a user-level one is read through
/// [`read_host_config`], because dotfile symlinks are normal there. The shape
/// (container key, JSON or TOML, argv form) is the host's own
/// [`Host::project_document`] when `path` is that document, Codex's user-level
/// `config.toml` included, and the `mcpServers` shape otherwise. `None` when
/// the document is missing, unreadable, unparsable or has no `devmap` command.
pub(crate) fn registered_devmap_command(
    host: Host,
    path: &Path,
    project_scope: bool,
) -> Option<String> {
    let own = host.project_document();
    let own_shape = (project_scope && path.ends_with(own.rel))
        || (!project_scope && matches!(host, Host::Codex | Host::OpenCode));
    let doc = if own_shape {
        own
    } else {
        Host::Claude.project_document()
    };
    let text = if project_scope {
        read_project_doc(path).ok().flatten()?
    } else {
        read_host_config(path).ok()?
    };
    let document: Value = match doc.format {
        DocFormat::Json => serde_json::from_str(&text).ok()?,
        DocFormat::Toml => serde_json::to_value(text.parse::<toml::Table>().ok()?).ok()?,
    };
    let command = server_of(&document, &doc, MCP_SERVER_NAME)?.get("command")?;
    command
        .as_str()
        .or_else(|| command.as_array()?.first()?.as_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    /// An executable path that is absolute on the platform under test.
    fn fixture_exe(unix_path: &str) -> PathBuf {
        PathBuf::from(claude::absolute_fixture_slashed(unix_path))
    }

    fn scratch(label: &str) -> PathBuf {
        crate::testdir::create(&format!("integrate-{label}"))
    }

    /// The name clap accepts for a host and the name this code prints for it
    /// are the same string, for every host.
    ///
    /// Iterating `value_variants()` rather than a list written here is the
    /// point: clap derives that list from the enum, so a host added tomorrow is
    /// checked by this test without anyone remembering to add it. A variant
    /// whose clap spelling drifts from `as_str` — `OpenCode` renaming itself to
    /// `open-code`, say — would make `devmap integrate opencode` refuse a name
    /// the rest of this file, the Go integrator and the receipts all use.
    #[test]
    fn clap_and_as_str_spell_every_host_the_same_way() {
        for host in <Host as clap::ValueEnum>::value_variants() {
            let possible = host
                .to_possible_value()
                .expect("every host is selectable on the command line");
            assert_eq!(
                possible.get_name(),
                host.as_str(),
                "{host:?} is typed one way and printed another"
            );
            assert_eq!(
                Host::parse(host.as_str()).unwrap(),
                *host,
                "{host:?} does not survive a round trip through its own name"
            );
        }
    }

    /// The refusal names every host the parser actually accepts.
    ///
    /// This is the check the old hand-written message could not pass: it
    /// promised six names from a `match` that was free to accept a different
    /// set. Built from `value_variants()`, the two cannot disagree.
    #[test]
    fn an_unknown_host_is_refused_by_naming_the_real_ones() {
        let error = Host::parse("banana")
            .expect_err("banana is not a host")
            .to_string();
        assert!(error.contains("banana"), "{error}");
        for host in <Host as clap::ValueEnum>::value_variants() {
            assert!(
                error.contains(host.as_str()),
                "refusal does not name {}: {error}",
                host.as_str()
            );
        }
    }

    /// Case is not a spelling this accepts.
    ///
    /// `Host::parse` is the string door into the same values clap parses, and
    /// clap is case-sensitive here; a door that quietly took `CURSOR` would
    /// write receipts under a name the CLI would then refuse.
    #[test]
    fn a_host_name_is_matched_exactly() {
        for name in ["Cursor", "CURSOR", "open-code", " cursor", ""] {
            assert!(
                Host::parse(name).is_err(),
                "{name:?} was accepted as a host name"
            );
        }
    }

    #[test]
    fn merge_registers_without_db_and_preserves_neighbors() {
        let dir = scratch("merge");
        let path = dir.join("mcp.json");
        fs::write(
            &path,
            r#"{"mcpServers":{"other":{"type":"stdio","command":"x","args":[]}}}"#,
        )
        .unwrap();
        let exe = fixture_exe("/tmp/fake-devmap-bin");
        let outcome = merge_global_mcp(&path, &exe, false).unwrap();
        assert!(outcome.changed);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["mcpServers"]["other"].is_object());
        assert_eq!(value["mcpServers"]["devmap"]["args"], json!(["mcp"]));
        assert!(value["mcpServers"]["devmap"]
            .get("args")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a.as_str() != Some("--db")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_replaces_owned_stale_db_entry() {
        let dir = scratch("stale-db");
        let path = dir.join("mcp.json");
        fs::write(
            &path,
            r#"{"mcpServers":{"devmap":{"type":"stdio","command":"/old/devmap","args":["--db","/repo/.devcouncil/codeintel/devmap.sqlite","mcp"]}}}"#,
        )
        .unwrap();
        let exe = fixture_exe("/tmp/new-devmap");
        let outcome = merge_global_mcp(&path, &exe, false).unwrap();
        assert!(outcome.changed);
        assert!(outcome.removed_stale_db);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["devmap"]["args"], json!(["mcp"]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_project_rewrites_stale_db() {
        let dir = scratch("project-db");
        let path = dir.join(".cursor").join("mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"mcpServers":{"devmap":{"type":"stdio","command":"/x","args":["--db","y","mcp"]},"keep":{"type":"stdio","command":"z","args":[]}}}"#,
        )
        .unwrap();
        let outcome = clean_project_mcp(&path, &fixture_exe("/x"), false)
            .unwrap()
            .unwrap();
        assert!(outcome.removed_stale_db);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["mcpServers"]["keep"].is_object());
        let args = value["mcpServers"]["devmap"]["args"]
            .as_array()
            .expect("args");
        assert_eq!(args[0], "--root", "{value}");
        assert_eq!(args[2], "mcp", "{value}");
        let root = Path::new(args[1].as_str().unwrap());
        assert!(
            root.is_absolute(),
            "project --root must be absolute: {root:?}"
        );
        assert!(
            outcome.note.to_lowercase().contains("multi-tab")
                || outcome.note.to_lowercase().contains("insufficient"),
            "must document that --root is insufficient for multi-tab: {}",
            outcome.note
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offer_project_mcp_creates_root_entry_when_missing() {
        let dir = scratch("offer-mcp");
        let path = dir.join(".cursor").join("mcp.json");
        let outcome = offer_project_mcp(&path, &fixture_exe("/x"), false)
            .unwrap()
            .unwrap();
        assert!(outcome.changed);
        assert!(!outcome.removed_stale_db);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let args = value["mcpServers"]["devmap"]["args"]
            .as_array()
            .expect("args");
        assert_eq!(args[0], "--root", "{value}");
        assert_eq!(args[2], "mcp", "{value}");
        assert!(
            outcome.note.to_lowercase().contains("multi-tab")
                || outcome.note.to_lowercase().contains("insufficient"),
            "must document that --root is insufficient for multi-tab: {}",
            outcome.note
        );
        assert!(offer_project_mcp(&path, &fixture_exe("/x"), false)
            .unwrap()
            .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn owned_bare_mcp_project_entry_is_rewritten_to_root() {
        let dir = scratch("bare-mcp");
        let path = dir.join(".cursor").join("mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"mcpServers":{"devmap":{"type":"stdio","command":"/x","args":["mcp"]},"keep":{"type":"stdio","command":"z","args":[]}}}"#,
        )
        .unwrap();
        let outcome = clean_project_mcp(&path, &fixture_exe("/x"), false)
            .unwrap()
            .expect("owned [\"mcp\"] project entry must become --root");
        assert!(outcome.changed);
        assert!(!outcome.removed_stale_db);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["mcpServers"]["keep"].is_object());
        let args = value["mcpServers"]["devmap"]["args"]
            .as_array()
            .expect("args");
        assert_eq!(args[0], "--root", "{value}");
        assert_eq!(args[2], "mcp", "{value}");
        assert!(
            outcome.note.to_lowercase().contains("multi-tab")
                || outcome.note.to_lowercase().contains("insufficient"),
            "must document that --root is insufficient for multi-tab: {}",
            outcome.note
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- project server documents for antigravity / opencode / warp --------
    //
    // These three configurations existed on disk before this module wrote
    // them, left behind by the retired Python installer, and both of the
    // registrations it produced violated the contract this module enforces
    // everywhere else: a bare `devmap` (whichever build wins on PATH) and a
    // pinned `--db` (a store layout frozen on the day it was written).

    fn read(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn devmap_entry(host: Host, root: &Path) -> Value {
        let doc = host.mcp_document().expect("host writes a document");
        let file = read(&root.join(doc.rel));
        match doc.container {
            None => file.get("devmap").cloned().unwrap(),
            Some(key) => file.get(key).unwrap().get("devmap").cloned().unwrap(),
        }
    }

    /// No `--db` anywhere, and the program is an absolute path.
    fn assert_contract(entry: &Value, exe: &Path) {
        let text = entry.to_string();
        assert!(!text.contains("--db"), "still pins a store: {text}");
        assert!(text.contains("--root"), "does not scope by root: {text}");
        let program = entry
            .get("command")
            .and_then(|c| match c {
                Value::String(s) => Some(s.clone()),
                Value::Array(a) => a.first().and_then(Value::as_str).map(str::to_string),
                _ => None,
            })
            .expect("an entry names a program");
        assert_eq!(
            Path::new(&program),
            exe,
            "program is not the validated absolute path"
        );
    }

    // ---- OpenCode plugin -------------------------------------------------
    //
    // OpenCode has no hooks document: it loads an ES module listed in
    // `opencode.json`. Two artifacts must agree — the module on disk and the
    // reference that makes the host load it — so every test here checks both.

    fn plugin_list(root: &Path) -> Vec<String> {
        read(&root.join("opencode.json"))
            .get("plugin")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn plugin_module(root: &Path) -> String {
        fs::read_to_string(root.join(".devmap/integrations/opencode_devmap_plugin.mjs"))
            .or_else(|_| {
                fs::read_to_string(root.join(".devcouncil/integrations/opencode_devmap_plugin.mjs"))
            })
            .expect("the plugin module was written")
    }

    #[test]
    fn the_opencode_plugin_is_written_and_listed() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("oc-plugin");
        merge_opencode_plugin(&root, &exe, false).unwrap();

        let source = plugin_module(&root);
        // The native dispatch, not a legacy subcommand: a plugin calling
        // `devmap build` directly would bypass the coalescing and the budget
        // that make a post-write refresh safe to run on every tool call.
        assert!(source.contains("hook"), "{source}");
        assert!(source.contains("post-tool-use"), "{source}");
        assert!(
            !source.contains("\"build\""),
            "calls build directly: {source}"
        );
        assert!(source.contains("DevMapOpenCodeHook"), "{source}");
        assert!(source.contains("tool.execute.after"), "{source}");
        assert!(source.contains("/opt/devmap/bin/devmap"), "{source}");

        let listed = plugin_list(&root);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(
            listed[0].ends_with("opencode_devmap_plugin.mjs"),
            "{listed:?}"
        );
        // Relative to the repository: `opencode.json` is committed in some
        // projects, and an absolute path there names one developer's machine.
        assert!(
            !listed[0].starts_with('/'),
            "absolute path listed: {listed:?}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_second_run_adds_no_duplicate_plugin_entry() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("oc-idem");
        merge_opencode_plugin(&root, &exe, false).unwrap();
        let outcomes = merge_opencode_plugin(&root, &exe, false).unwrap();
        assert!(
            outcomes.iter().all(|o| !o.changed),
            "second run reported a change: {:?}",
            outcomes.iter().map(|o| &o.note).collect::<Vec<_>>()
        );
        assert_eq!(plugin_list(&root).len(), 1);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn another_projects_plugins_are_kept_in_every_spelling() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        // `plugin` is a bare string in some configs and an array in others.
        for existing in [
            json!("./theirs.mjs"),
            json!(["./theirs.mjs", "file:///abs/other.mjs"]),
        ] {
            let root = scratch("oc-keep");
            fs::write(
                root.join("opencode.json"),
                serde_json::to_string(&json!({"plugin": existing, "theme": "dark"})).unwrap(),
            )
            .unwrap();
            merge_opencode_plugin(&root, &exe, false).unwrap();
            let listed = plugin_list(&root);
            assert!(
                listed.iter().any(|p| p.contains("theirs.mjs")),
                "dropped a user plugin: {listed:?}"
            );
            assert!(
                listed
                    .iter()
                    .any(|p| p.ends_with("opencode_devmap_plugin.mjs")),
                "{listed:?}"
            );
            assert_eq!(read(&root.join("opencode.json"))["theme"], json!("dark"));
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn our_entry_is_recognised_however_it_is_spelled() {
        // A config hand-edited to a `file:` URI or a `./` prefix still names
        // our module; appending a second reference would load it twice.
        let ours = ".devmap/integrations/opencode_devmap_plugin.mjs";
        for spelling in [
            ".devmap/integrations/opencode_devmap_plugin.mjs",
            "./.devmap/integrations/opencode_devmap_plugin.mjs",
            ".devmap\\integrations\\opencode_devmap_plugin.mjs",
        ] {
            assert!(is_our_plugin_ref(spelling, ours), "{spelling}");
        }
        assert!(!is_our_plugin_ref("other/opencode_devmap_plugin.mjs", ours));
        assert!(!is_our_plugin_ref("./theirs.mjs", ours));
    }

    #[test]
    fn a_wrongly_shaped_plugin_key_is_refused_not_replaced() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("oc-bad");
        let body = r#"{"plugin": {"not": "a list"}}"#;
        fs::write(root.join("opencode.json"), body).unwrap();
        assert!(merge_opencode_plugin(&root, &exe, false).is_err());
        assert_eq!(
            fs::read_to_string(root.join("opencode.json")).unwrap(),
            body
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_opencode_dry_run_writes_neither_artifact() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("oc-dry");
        let outcomes = merge_opencode_plugin(&root, &exe, true).unwrap();
        assert!(outcomes.iter().any(|o| o.changed), "dry run reports intent");
        assert!(!root.join("opencode.json").exists(), "wrote the config");
        assert!(
            !root
                .join(".devmap/integrations/opencode_devmap_plugin.mjs")
                .exists()
                && !root
                    .join(".devcouncil/integrations/opencode_devmap_plugin.mjs")
                    .exists(),
            "wrote the module"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_module_is_rewritten_when_the_binary_moves() {
        // The executable path is baked into the module. An install that moved
        // must refresh it, or the plugin spawns a binary that is gone.
        let root = scratch("oc-move");
        merge_opencode_plugin(&root, &fixture_exe("/old/devmap"), false).unwrap();
        assert!(plugin_module(&root).contains("/old/devmap"));
        let outcomes = merge_opencode_plugin(&root, &fixture_exe("/new/devmap"), false).unwrap();
        assert!(
            outcomes.iter().any(|o| o.changed),
            "module was not refreshed"
        );
        let source = plugin_module(&root);
        assert!(source.contains("/new/devmap"), "{source}");
        assert!(!source.contains("/old/devmap"), "{source}");
        // The reference does not change, so it must not be appended twice.
        assert_eq!(plugin_list(&root).len(), 1);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn opencode_plugin_filters_writes_and_forwards_context() {
        let root = scratch("oc-filter");
        let log_path = root.join("invocations.jsonl");
        let stub_path = root.join("fake-devmap.mjs");
        fs::write(
            &stub_path,
            format!(
                "#!/usr/bin/env node\n\
                 import fs from 'node:fs';\n\
                 const stdin = fs.readFileSync(0, 'utf8');\n\
                 fs.appendFileSync({}, JSON.stringify({{ argv: process.argv.slice(2), stdin: stdin ? JSON.parse(stdin) : null }}) + '\\n');\n",
                serde_json::to_string(&log_path.to_string_lossy()).unwrap(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&stub_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&stub_path, perms).unwrap();
        }

        let source = opencode_plugin_source(&stub_path).unwrap();
        // Static contract checks (cross-platform).
        assert!(
            source.contains("tool_name"),
            "OpenCode plugin must forward tool_name:\n{source}"
        );
        assert!(
            source.contains("file_path"),
            "OpenCode plugin must forward tool_input.file_path:\n{source}"
        );
        assert!(
            source.contains("directory"),
            "OpenCode plugin must read OpenCode plugin directory context:\n{source}"
        );

        // Live Node execution check when node is available.
        let plugin_file = root.join("opencode_devmap_plugin.mjs");
        fs::write(&plugin_file, &source).unwrap();
        let project_dir = root.join("target-repo");
        fs::create_dir_all(&project_dir).unwrap();

        // The installed binary is a native executable; the stub is a script.
        // Windows starts only the former, so there the driver does what the
        // `#!` line does elsewhere: run the stub, and nothing else, with node.
        let driver = format!(
            "import {{ pathToFileURL }} from 'node:url';\n\
             import childProcess from 'node:child_process';\n\
             import {{ syncBuiltinESMExports }} from 'node:module';\n\
             if (process.platform === 'win32') {{\n\
               const spawnSync = childProcess.spawnSync;\n\
               childProcess.spawnSync = (file, args, options) => file === {stub}\n\
                 ? spawnSync(process.execPath, [file, ...args], options)\n\
                 : spawnSync(file, args, options);\n\
               syncBuiltinESMExports();\n\
             }}\n\
             const mod = await import(pathToFileURL({plugin}).href);\n\
             const hooks = await mod.DevMapOpenCodeHook({{ directory: {proj} }});\n\
             const after = hooks['tool.execute.after'];\n\
             await after({{ tool: 'read', args: {{ filePath: '/repo/src/lib.rs' }} }}, {{}});\n\
             await after({{ tool: 'glob', args: {{ pattern: '**/*.rs' }} }}, {{}});\n\
             await after({{ tool: 'grep', args: {{ pattern: 'foo' }} }}, {{}});\n\
             await after({{ tool: 'devmap_search', args: {{ query: 'foo' }} }}, {{}});\n\
             await after({{ tool: 'edit', args: {{ filePath: '/repo/src/lib.rs' }} }}, {{}});\n\
             await after({{ tool: 'write', args: {{ file_path: '/repo/src/new.rs' }} }}, {{}});\n\
             await after({{ tool: 'bash', args: {{ command: 'cargo fmt' }} }}, {{}});\n",
            stub = serde_json::to_string(&stub_path.to_string_lossy()).unwrap(),
            plugin = serde_json::to_string(&plugin_file.to_string_lossy()).unwrap(),
            proj = serde_json::to_string(&project_dir.to_string_lossy()).unwrap(),
        );
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            let output = std::process::Command::new("node")
                .args(["--input-type=module", "-e", &driver])
                .current_dir(&root)
                .env_remove("DEVMAP_PROJECT_ROOT")
                .output()
                .expect("run node OpenCode plugin harness");
            assert!(
                output.status.success(),
                "node harness failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let raw = fs::read_to_string(&log_path).unwrap_or_default();
            let calls: Vec<Value> = raw
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(
                calls.len(),
                3,
                "expected 3 write-tool invocations and 0 read-only invocations, got {}: {calls:#?}",
                calls.len()
            );
            let proj_str = project_dir.to_string_lossy();
            assert_eq!(
                calls[0]["argv"],
                json!(["--root", proj_str.as_ref(), "hook", "post-tool-use"])
            );
            assert_eq!(calls[0]["stdin"]["cwd"], json!(proj_str.as_ref()));
            assert_eq!(calls[0]["stdin"]["tool_name"], json!("edit"));
            assert_eq!(
                calls[0]["stdin"]["tool_input"]["file_path"],
                json!("/repo/src/lib.rs")
            );
            assert_eq!(calls[1]["stdin"]["tool_name"], json!("write"));
            assert_eq!(
                calls[1]["stdin"]["tool_input"]["file_path"],
                json!("/repo/src/new.rs")
            );
            assert_eq!(calls[2]["stdin"]["tool_name"], json!("bash"));
            assert_eq!(
                calls[2]["stdin"]["tool_input"]["command"],
                json!("cargo fmt")
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_pinned_db_registration_is_repaired_for_every_host() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        for (host, rel, stale) in [
            (
                Host::Antigravity,
                ".agents/mcp_config.json",
                json!({"mcpServers": {
                    "devcouncil": {"command": "devcouncil", "args": ["mcp-server"]},
                    "devmap": {"command": "devmap", "args": ["--db", "/old/devmap.sqlite", "mcp"]},
                }}),
            ),
            (
                Host::OpenCode,
                "opencode.json",
                json!({
                    "$schema": "https://opencode.ai/config.json",
                    "theme": "tokyonight",
                    "mcp": {
                        "devcouncil": {"type": "local", "command": ["devcouncil", "mcp-server"]},
                        "devmap": {"type": "local",
                                   "command": ["devmap", "--db", "/old/devmap.sqlite", "mcp"]},
                    },
                }),
            ),
            (
                Host::Warp,
                ".devcouncil/integrations/warp-mcp.json",
                json!({"devcouncil": {"command": "devcouncil", "args": ["mcp-server"]}}),
            ),
        ] {
            let root = scratch(host.as_str());
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, serde_json::to_string_pretty(&stale).unwrap()).unwrap();

            let outcome = merge_host_mcp(host, &root, &exe, false)
                .unwrap()
                .expect("this host writes a document");
            assert!(outcome.changed, "{host:?} reported no change");
            assert_contract(&devmap_entry(host, &root), &exe);

            // The other server in the file is not ours to touch.
            let after = read(&path);
            let servers = match host.mcp_document().unwrap().container {
                None => after.clone(),
                Some(key) => after.get(key).cloned().unwrap(),
            };
            assert!(
                servers.get("devcouncil").is_some(),
                "{host:?} dropped the devcouncil server: {after}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn only_the_two_hosts_that_pinned_a_store_report_that_repair() {
        // Warp carried no devmap entry at all, so registering one is a first
        // write, not a repair. A receipt that called both the same could not
        // show that the stale registrations were actually replaced.
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("warp-fresh");
        let outcome = merge_host_mcp(Host::Warp, &root, &exe, false)
            .unwrap()
            .unwrap();
        assert!(outcome.changed);
        assert!(!outcome.removed_stale_db, "{}", outcome.note);
        assert!(
            outcome.note.contains("registered devmap"),
            "{}",
            outcome.note
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_opencode_file_keeps_every_key_that_is_not_ours() {
        // `opencode.json` is a user's configuration that happens to hold a
        // server list. Losing an unrelated key is a bug even when the server
        // entry comes out right.
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("opencode-keys");
        fs::write(
            root.join("opencode.json"),
            serde_json::to_string_pretty(&json!({
                "$schema": "https://opencode.ai/config.json",
                "theme": "tokyonight",
                "model": "anthropic/claude-opus-5",
                "keybinds": {"leader": "ctrl+x"},
            }))
            .unwrap(),
        )
        .unwrap();
        merge_host_mcp(Host::OpenCode, &root, &exe, false).unwrap();
        let after = read(&root.join("opencode.json"));
        assert_eq!(after["theme"], json!("tokyonight"));
        assert_eq!(after["model"], json!("anthropic/claude-opus-5"));
        assert_eq!(after["keybinds"]["leader"], json!("ctrl+x"));
        assert_eq!(after["$schema"], json!("https://opencode.ai/config.json"));
        // argv form, not command+args.
        assert!(after["mcp"]["devmap"]["command"].is_array());
        assert_eq!(after["mcp"]["devmap"]["type"], json!("local"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        for host in [Host::Antigravity, Host::OpenCode, Host::Warp] {
            let root = scratch(&format!("idem-{}", host.as_str()));
            merge_host_mcp(host, &root, &exe, false).unwrap();
            let first = read(&root.join(host.mcp_document().unwrap().rel));
            let again = merge_host_mcp(host, &root, &exe, false).unwrap().unwrap();
            assert!(!again.changed, "{host:?} rewrote an identical file");
            assert!(again.note.contains("already current"), "{}", again.note);
            assert_eq!(
                first,
                read(&root.join(host.mcp_document().unwrap().rel)),
                "{host:?} changed bytes while reporting no change"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("dry");
        let outcome = merge_host_mcp(Host::Warp, &root, &exe, true)
            .unwrap()
            .unwrap();
        assert!(outcome.changed, "a dry run still reports what it would do");
        assert!(
            !root.join(".devcouncil/integrations/warp-mcp.json").exists(),
            "dry run created the file"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_unreadable_or_wrongly_shaped_config_is_refused_not_overwritten() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        for (label, body) in [
            ("not-json", "{ this is not json"),
            ("top-level-array", "[1, 2, 3]"),
            ("top-level-string", "\"hello\""),
            ("container-is-a-string", "{\"mcp\": \"not an object\"}"),
        ] {
            let root = scratch(label);
            let path = root.join("opencode.json");
            fs::write(&path, body).unwrap();
            let result = merge_host_mcp(Host::OpenCode, &root, &exe, false);
            assert!(result.is_err(), "{label} was accepted");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                body,
                "{label} was overwritten despite being refused"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn an_empty_file_is_treated_as_an_empty_document() {
        // A zero-byte config is what an interrupted write leaves behind. It
        // carries no user keys to lose, so it is filled in rather than refused.
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("empty");
        fs::write(root.join("opencode.json"), "   \n").unwrap();
        merge_host_mcp(Host::OpenCode, &root, &exe, false).unwrap();
        let after = read(&root.join("opencode.json"));
        assert_eq!(after["$schema"], json!("https://opencode.ai/config.json"));
        assert!(after["mcp"]["devmap"]["command"].is_array());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_hosts_without_their_own_document_are_left_to_the_existing_merge() {
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let root = scratch("nodoc");
        for host in [Host::Cursor, Host::Claude, Host::Codex] {
            assert!(
                merge_host_mcp(host, &root, &exe, false).unwrap().is_none(),
                "{host:?} must keep going through offer_project_mcp"
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cursor_hooks_are_marker_owned_camel_case() {
        let dir = scratch("cursor-hooks");
        let path = dir.join(".cursor").join("hooks.json");
        let outcome = merge_cursor_hooks(
            &path,
            &crate::claude::absolute_fixture("/tmp/fake-devmap"),
            false,
        )
        .unwrap();
        assert!(outcome.changed);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["generatedBy"], "devmap");
        assert_eq!(value["version"], 1);
        assert!(value["hooks"]["sessionStart"].is_array());
        assert!(value["hooks"]["afterFileEdit"].is_array());
        assert!(value["hooks"]["sessionEnd"].is_array());
        let cmd = value["hooks"]["sessionStart"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.contains("hook session-start"), "{cmd}");
        assert!(!cmd.contains("\"args\""), "{cmd}");
        // Second merge is a no-op.
        let again = merge_cursor_hooks(
            &path,
            &crate::claude::absolute_fixture("/tmp/fake-devmap"),
            false,
        )
        .unwrap();
        assert!(!again.changed);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Cursor `preToolUse` / `beforeReadFile` are permission hooks: a schema
    /// mismatch blocks the tool. The first-nav nudge therefore lives on
    /// `postToolUse`, whose documented output is `additional_context`.
    #[test]
    fn cursor_hooks_inject_first_navigation_on_post_tool_use_never_on_permission_events() {
        let dir = scratch("cursor-nav-hooks");
        let path = dir.join(".cursor").join("hooks.json");
        merge_cursor_hooks(
            &path,
            &crate::claude::absolute_fixture("/tmp/fake-devmap"),
            false,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for forbidden in [
            "preToolUse",
            "beforeReadFile",
            "beforeShellExecution",
            "beforeMCPExecution",
            "beforeTabFileRead",
            "subagentStart",
        ] {
            assert!(
                value["hooks"].get(forbidden).is_none(),
                "{forbidden} is a permission hook; installing there can block the agent"
            );
        }
        let nav = &value["hooks"]["postToolUse"][0];
        let cmd = nav["command"].as_str().unwrap();
        assert!(
            cmd.contains("hook pre-tool-use"),
            "first-nav must run the existing pre-tool-use handler: {cmd}"
        );
        assert_eq!(nav["matcher"], "Read|Grep");
        assert!(
            value.get("failClosed").is_none() && nav.get("failClosed").is_none(),
            "failClosed would turn a crash into a blocked Read: {value}"
        );
        // `afterFileEdit` never fires for a shell write, so Cursor's terminal tool
        // ("Shell") gets the refresh handler on its own postToolUse entry.
        let shell = &value["hooks"]["postToolUse"][1];
        assert_eq!(shell["matcher"], "Shell");
        let shell_cmd = shell["command"].as_str().unwrap();
        assert!(shell_cmd.contains("hook post-tool-use"), "{shell_cmd}");
        assert_eq!(value["hooks"]["postToolUse"].as_array().unwrap().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `merge_global_mcp` and `merge_codex_mcp` are the writers that put a
    /// command into a host file. A hashed test binary must fail before either
    /// write, including when the file already holds a durable entry.
    #[test]
    fn a_test_binary_is_not_written_into_a_host_mcp_config() {
        let dir = scratch("test-bin-refuse");
        let stale = Path::new(
            "/gone/DevCouncil-verify-staged/rust/target/devcouncil-testbin/devmap-73b18311b815cc4f/devmap",
        );

        let json_path = dir.join("mcp.json");
        let original_json = r#"{"mcpServers":{"devmap":{"type":"stdio","command":"devmap","args":["mcp"]},"other":{"command":"x"}}}"#;
        fs::write(&json_path, original_json).unwrap();
        let err = merge_global_mcp(&json_path, stale, false)
            .expect_err("global merge must refuse a test binary");
        assert!(err.to_string().contains("devcouncil-testbin"), "{err}");
        assert_eq!(fs::read_to_string(&json_path).unwrap(), original_json);

        let toml_path = dir.join("config.toml");
        let original_toml = "[mcp_servers.other]\ncommand = \"x\"\nargs = []\n";
        fs::write(&toml_path, original_toml).unwrap();
        let err = merge_codex_mcp(&toml_path, stale, false)
            .expect_err("codex merge must refuse a test binary");
        assert!(err.to_string().contains("devcouncil-testbin"), "{err}");
        assert_eq!(fs::read_to_string(&toml_path).unwrap(), original_toml);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_mcp_merge_preserves_other_servers() {
        let dir = scratch("codex-mcp");
        let path = dir.join("config.toml");
        fs::write(&path, "[mcp_servers.other]\ncommand = \"x\"\nargs = []\n").unwrap();
        let outcome = merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap();
        assert!(outcome.changed);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("mcp_servers"));
        assert!(text.contains("devmap"));
        assert!(text.contains("other"));
        assert!(text.contains("mcp"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_level_codex_merge_keeps_every_original_line() {
        let dir = scratch("codex-user-bytes");
        let path = dir.join("config.toml");
        let original = "# my codex config\nmodel = \"o5\"   # trailing comment\n\n\
                        [profiles.fast]   # inline\nmodel = \"o5-mini\"\n\n\
                        [mcp_servers.other]\ncommand = \"x\"   # theirs\nargs = []\n";
        fs::write(&path, original).unwrap();
        let outcome = merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap();
        assert!(outcome.changed);
        let after = fs::read_to_string(&path).unwrap();
        assert!(
            after.starts_with(original),
            "every original byte must survive, in place:\n{after}"
        );
        let parsed: toml::Table = after.parse().unwrap();
        assert_eq!(
            parsed["mcp_servers"]["devmap"]["args"][0].as_str(),
            Some("mcp")
        );

        // A second merge is a no-op, byte for byte.
        let again = merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap();
        assert!(!again.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), after);

        // A stale devmap entry is replaced in place and the rest kept.
        let stale = after.replace("/tmp/fake-devmap", "/old/devmap");
        fs::write(&path, &stale).unwrap();
        merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap();
        let healed = fs::read_to_string(&path).unwrap();
        assert!(healed.starts_with(original), "{healed}");
        assert!(!healed.contains("/old/devmap"), "{healed}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A comment and an env table inside `[mcp_servers.devmap]` are the user's.
    /// Replacing the whole block with command and args used to delete both.
    #[test]
    fn user_level_codex_merge_keeps_lines_inside_the_owned_table() {
        let dir = scratch("codex-owned-lines");
        let path = dir.join("config.toml");
        let original = "\
# my codex config\n\
model = \"o5\"\n\
\n\
[mcp_servers.devmap]\n\
# user note inside the table\n\
command = \"/old/devmap\"\n\
args = [\"mcp\"]\n\
env = { FOO = \"bar\" }\n\
\n\
[mcp_servers.other]\n\
command = \"x\"\n";
        fs::write(&path, original).unwrap();
        merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap();
        let after = fs::read_to_string(&path).unwrap();
        for line in [
            "# my codex config",
            "# user note inside the table",
            "env = { FOO = \"bar\" }",
            "[mcp_servers.other]",
            "command = \"x\"",
        ] {
            assert!(after.contains(line), "lost {line:?} from:\n{after}");
        }
        assert!(after.contains("/tmp/fake-devmap"), "{after}");
        assert!(!after.contains("/old/devmap"), "{after}");
        let parsed: toml::Table = after.parse().unwrap();
        assert_eq!(
            parsed["mcp_servers"]["devmap"]["env"]["FOO"].as_str(),
            Some("bar")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_level_codex_merge_refuses_a_layout_it_cannot_edit_without_loss() {
        let dir = scratch("codex-user-inline");
        let path = dir.join("config.toml");
        let original =
            "# keep\nmcp_servers = { devmap = { command = \"old\", args = [\"mcp\"] } }\n";
        fs::write(&path, original).unwrap();
        let err = merge_codex_mcp(&path, &fixture_exe("/tmp/fake-devmap"), false).unwrap_err();
        assert!(err.to_string().contains("edit it by hand"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_plugin_assets_are_written() {
        let dir = scratch("codex-plugin");
        let plugin = dir.join(".codex-plugin");
        let hooks = dir.join("hooks");
        let outcomes = write_codex_plugin_assets(
            &plugin,
            &hooks,
            &crate::claude::absolute_fixture("/tmp/fake-devmap"),
            false,
            false,
        )
        .unwrap()
        .outcomes;
        assert!(!outcomes.is_empty());
        assert!(plugin.join("plugin.json").is_file());
        assert!(plugin.join("hooks").join("hooks.json").is_file());
        let hooks_doc: Value = serde_json::from_str(
            &fs::read_to_string(plugin.join("hooks").join("hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(hooks_doc["hooks"]["PostToolUse"].is_array());
        assert!(hooks_doc["hooks"].get("PostToolUseFailure").is_none());
        assert!(hooks_doc["hooks"].get("UserPromptSubmit").is_none());
        for event in hooks_doc["hooks"].as_object().unwrap().keys() {
            assert!(
                crate::claude::CODEX_DOCUMENTED_EVENTS.contains(&event.as_str()),
                "Codex hooks.json carries {event}, which Codex does not document"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    // --- Servers a caller registers (`--servers-stdin`) -------------------
    //
    // These carry the contracts DevCouncil's Go integrator held for its own
    // `devcouncil` entry before that entry moved here: the neighbours in a
    // host's document survive, each host gets its own spelling, a file this
    // module cannot read is kept, and a link is never followed.

    fn every_host() -> Vec<Host> {
        <Host as clap::ValueEnum>::value_variants().to_vec()
    }

    fn devcouncil_spec(root: &Path) -> ServerSpec {
        let root = root.to_str().unwrap().to_string();
        ServerSpec {
            name: "devcouncil".into(),
            command: "/opt/devcouncil/bin/devcouncil".into(),
            args: vec!["mcp".into()],
            env: BTreeMap::from([("DEVCOUNCIL_PROJECT_ROOT".into(), root.clone())]),
            cwd: Some(root),
        }
    }

    /// The registered entry, read back through the host's own document shape.
    fn registered(host: Host, root: &Path, name: &str) -> Option<Value> {
        let doc = host.project_document();
        let text = fs::read_to_string(root.join(doc.rel)).ok()?;
        let document: Value = match doc.format {
            DocFormat::Json => serde_json::from_str(&text).unwrap(),
            DocFormat::Toml => {
                let table: toml::Table = text.parse().unwrap();
                serde_json::to_value(table).unwrap()
            }
        };
        match doc.container {
            None => document.get(name).cloned(),
            Some(key) => document.get(key)?.get(name).cloned(),
        }
    }

    /// Each host's skills land where that host reads them. DevCouncil's Go
    /// integrator kept its own copy of this map, which sent Codex, OpenCode and
    /// Warp DevMap's three defaults; the one map is here.
    #[test]
    fn each_host_installs_skills_where_it_reads_them() {
        for (host, want) in [
            (Host::Cursor, &[".cursor/skills"][..]),
            (Host::Claude, &[".claude/skills"][..]),
            (Host::Codex, &[".agents/skills"][..]),
            (Host::Antigravity, &[".agents/skills"][..]),
            (Host::OpenCode, &[".opencode/skills"][..]),
            (Host::Warp, &[".agents/skills"][..]),
        ] {
            assert_eq!(host.skill_destinations(), want, "{host:?}");
            for dest in host.skill_destinations() {
                assert!(
                    !dest.starts_with('/'),
                    "{host:?}: {dest} is not project-relative"
                );
            }
        }
    }

    #[test]
    fn every_host_has_one_project_document_and_no_two_share_a_path() {
        let mut seen = std::collections::BTreeMap::new();
        for host in every_host() {
            let doc = host.project_document();
            if let Some(other) = seen.insert(doc.rel, host) {
                panic!("{host:?} and {other:?} both write {}", doc.rel);
            }
            assert_eq!(
                doc.format == DocFormat::Toml,
                doc.rel.ends_with(".toml"),
                "{host:?}: format disagrees with the file name {}",
                doc.rel
            );
        }
        // DevMap's own entry reaches Cursor and Claude through the plugin-aware
        // merge and Codex through the user-level config; only these three
        // carry it in the project document.
        let carrying: Vec<Host> = every_host()
            .into_iter()
            .filter(|host| host.mcp_document().is_some())
            .collect();
        assert_eq!(carrying, [Host::Antigravity, Host::OpenCode, Host::Warp]);
    }

    #[test]
    fn a_registered_server_keeps_every_neighbour_on_every_host() {
        for host in every_host() {
            let root = scratch(&format!("neighbours-{}", host.as_str()));
            let doc = host.project_document();
            let path = root.join(doc.rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let before = match (doc.format, doc.container) {
                (DocFormat::Toml, _) => "model = \"o3\" # keep this comment\n\n\
                    [mcp_servers.theirs]\ncommand = \"/opt/theirs\"\n"
                    .to_string(),
                (DocFormat::Json, Some(key)) => json!({
                    key: {"theirs": {"command": "/opt/theirs"}},
                    "unrelated": "keep me",
                })
                .to_string(),
                (DocFormat::Json, None) => {
                    json!({"theirs": {"command": "/opt/theirs"}}).to_string()
                }
            };
            fs::write(&path, &before).unwrap();

            let outcome = register_server(host, &root, &devcouncil_spec(&root), false).unwrap();
            assert!(outcome.changed, "{host:?}: reported no change");
            assert!(
                registered(host, &root, "devcouncil").is_some(),
                "{host:?}: our server is missing"
            );
            assert!(
                registered(host, &root, "theirs").is_some(),
                "{host:?}: dropped a neighbouring server"
            );
            let after = fs::read_to_string(&path).unwrap();
            match doc.format {
                // Byte-for-byte: comments and layout are the user's.
                DocFormat::Toml => assert!(
                    after.starts_with(&before),
                    "{host:?}: rewrote the user's TOML:\n{after}"
                ),
                DocFormat::Json if doc.container.is_some() => assert_eq!(
                    serde_json::from_str::<Value>(&after).unwrap()["unrelated"],
                    "keep me",
                    "{host:?}: dropped an unrelated top-level key"
                ),
                DocFormat::Json => {}
            }
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn a_registered_server_is_spelled_the_way_each_host_reads_it() {
        for host in every_host() {
            let root = scratch(&format!("shape-{}", host.as_str()));
            let spec = devcouncil_spec(&root);
            register_server(host, &root, &spec, false).unwrap();
            let entry = registered(host, &root, "devcouncil").unwrap();
            let doc = host.project_document();
            if doc.argv_form {
                assert_eq!(entry["type"], "local", "{host:?}: {entry}");
                assert_eq!(entry["command"], json!([spec.command, "mcp"]), "{host:?}");
                assert_eq!(entry["environment"], json!(spec.env), "{host:?}");
                assert!(entry.get("env").is_none(), "{host:?}: {entry}");
            } else {
                assert_eq!(entry["command"], spec.command, "{host:?}");
                assert_eq!(entry["args"], json!(["mcp"]), "{host:?}");
                assert_eq!(entry["env"], json!(spec.env), "{host:?}");
            }
            assert_eq!(
                entry.get("cwd").is_some(),
                doc.accepts_cwd,
                "{host:?}: cwd written where the host does not read it, or missing where it does: {entry}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn a_second_registration_changes_nothing_and_a_check_agrees() {
        for host in every_host() {
            let root = scratch(&format!("idempotent-{}", host.as_str()));
            let spec = devcouncil_spec(&root);
            register_server(host, &root, &spec, false).unwrap();
            let path = root.join(host.project_document().rel);
            let first = fs::read(&path).unwrap();
            assert!(
                !register_server(host, &root, &spec, false).unwrap().changed,
                "{host:?}: a second apply reported a change"
            );
            assert_eq!(fs::read(&path).unwrap(), first, "{host:?}: bytes moved");
            assert!(
                !register_server(host, &root, &spec, true).unwrap().changed,
                "{host:?}: a check reported drift on a current file"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn a_dry_run_registration_writes_nothing() {
        for host in every_host() {
            let root = scratch(&format!("dry-{}", host.as_str()));
            let outcome = register_server(host, &root, &devcouncil_spec(&root), true).unwrap();
            assert!(outcome.changed, "{host:?}: a missing entry is a change");
            assert_eq!(
                fs::read_dir(&root).unwrap().count(),
                0,
                "{host:?}: dry run wrote into the tree"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn opencode_preamble_is_established_not_imposed() {
        let root = scratch("preamble");
        fs::write(
            root.join("opencode.json"),
            r#"{"$schema":"https://opencode.ai/config-v2.json"}"#,
        )
        .unwrap();
        register_server(Host::OpenCode, &root, &devcouncil_spec(&root), false).unwrap();
        assert_eq!(
            read(&root.join("opencode.json"))["$schema"],
            "https://opencode.ai/config-v2.json"
        );
        let fresh = scratch("preamble-fresh");
        register_server(Host::OpenCode, &fresh, &devcouncil_spec(&fresh), false).unwrap();
        assert_eq!(
            read(&fresh.join("opencode.json"))["$schema"],
            "https://opencode.ai/config.json"
        );
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&fresh).ok();
    }

    #[test]
    fn a_document_this_module_cannot_read_is_kept_not_replaced() {
        for (host, body) in [
            (Host::OpenCode, "{ this is not json"),
            (Host::OpenCode, r#"{"mcp": "not an object"}"#),
            (
                Host::OpenCode,
                "{\n  // a comment a rewrite would drop\n  \"mcp\": {}\n}",
            ),
            (Host::Claude, "[]"),
            (Host::Codex, "this is = = not toml"),
            // An inline server map cannot take a `[mcp_servers.devcouncil]`
            // table beside it; the append would not parse.
            (
                Host::Codex,
                "mcp_servers = { theirs = { command = \"/opt/theirs\" } }\n",
            ),
            (Host::Codex, "mcp_servers = 3\n"),
        ] {
            let root = scratch(&format!("unreadable-{}", host.as_str()));
            let path = root.join(host.project_document().rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            assert!(
                register_server(host, &root, &devcouncil_spec(&root), false).is_err(),
                "{host:?}: accepted {body:?}"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                body,
                "{host:?}: rewrote {body:?}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn codex_replaces_only_its_own_table_and_keeps_every_other_byte() {
        let root = scratch("codex-replace");
        let path = root.join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let head = "# my settings\nmodel = \"o3\"\n\n";
        let ours_stale =
            "[mcp_servers.devcouncil]\ncommand = \"/old/devcouncil\"\nargs = [\"mcp\"]\n\n\
                          [mcp_servers.devcouncil.env]\nSTALE = \"1\"\n\n";
        let tail = "[mcp_servers.theirs] # keep\ncommand = \"/opt/theirs\"\n";
        fs::write(&path, format!("{head}{ours_stale}{tail}")).unwrap();

        let spec = devcouncil_spec(&root);
        assert!(
            register_server(Host::Codex, &root, &spec, false)
                .unwrap()
                .changed
        );
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(head), "lost the head:\n{after}");
        assert!(after.ends_with(tail), "lost the tail:\n{after}");
        assert!(!after.contains("STALE"), "kept a stale subtable:\n{after}");
        let entry = registered(Host::Codex, &root, "devcouncil").unwrap();
        assert_eq!(entry["command"], spec.command);
        assert_eq!(entry["env"], json!(spec.env));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn codex_patches_commented_devcouncil_table_with_env_subtable_and_user_env_keys() {
        let root = scratch("codex-patch-env-subtable");
        let path = root.join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "\
# top comment\n\
model = \"o3\"\n\
\n\
[mcp_servers.devcouncil]\n\
# user note on devcouncil\n\
command = \"/old/devcouncil\"\n\
args = [\"mcp\"]\n\
startup_timeout_sec = 30\n\
\n\
[mcp_servers.devcouncil.env]\n\
# user env comment\n\
USER_TOKEN = \"keep-me\"\n\
DEVCOUNCIL_PROJECT_ROOT = \"/old/root\" # pin root\n\
\n\
[mcp_servers.theirs]\n\
command = \"/opt/theirs\"\n";
        fs::write(&path, original).unwrap();

        let spec = devcouncil_spec(&root);
        let outcome = register_server(Host::Codex, &root, &spec, false).unwrap();
        assert!(outcome.changed);
        let after = fs::read_to_string(&path).unwrap();
        for keep in [
            "# top comment",
            "# user note on devcouncil",
            "startup_timeout_sec = 30",
            "# user env comment",
            "USER_TOKEN = \"keep-me\"",
            "# pin root",
            "[mcp_servers.theirs]",
            "command = \"/opt/theirs\"",
        ] {
            assert!(after.contains(keep), "lost {keep:?} in:\n{after}");
        }
        assert!(!after.contains("/old/devcouncil"), "{after}");
        assert!(!after.contains("/old/root"), "{after}");
        let entry = registered(Host::Codex, &root, "devcouncil").unwrap();
        assert_eq!(entry["command"], spec.command);
        assert_eq!(entry["args"], json!(["mcp"]));
        assert_eq!(entry["startup_timeout_sec"], 30);
        assert_eq!(entry["env"]["USER_TOKEN"], "keep-me");
        assert_eq!(
            entry["env"]["DEVCOUNCIL_PROJECT_ROOT"],
            spec.env["DEVCOUNCIL_PROJECT_ROOT"]
        );

        // Once current, a second call is a no-op even with extra user env keys.
        let second = register_server(Host::Codex, &root, &spec, false).unwrap();
        assert!(
            !second.changed,
            "extra user env key caused rewrite:\n{after}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), after);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn codex_patches_inline_env_and_appends_missing_env_subtable() {
        // Case 1: inline env table updated in place while preserving user keys and inline comment.
        let root = scratch("codex-patch-inline-env");
        let path = root.join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "\
[mcp_servers.devcouncil]\n\
# keep this\n\
command = \"/old/devcouncil\"\n\
args = [\"mcp\"]\n\
env = { USER_FLAG = \"1\", DEVCOUNCIL_PROJECT_ROOT = \"/old/root\" } # inline env\n";
        fs::write(&path, original).unwrap();

        let spec = devcouncil_spec(&root);
        assert!(
            register_server(Host::Codex, &root, &spec, false)
                .unwrap()
                .changed
        );
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("# keep this"), "{after}");
        assert!(after.contains("# inline env"), "{after}");
        assert!(after.contains("USER_FLAG = \"1\""), "{after}");
        let entry = registered(Host::Codex, &root, "devcouncil").unwrap();
        assert_eq!(entry["env"]["USER_FLAG"], "1");
        assert_eq!(
            entry["env"]["DEVCOUNCIL_PROJECT_ROOT"],
            spec.env["DEVCOUNCIL_PROJECT_ROOT"]
        );
        assert!(
            !register_server(Host::Codex, &root, &spec, true)
                .unwrap()
                .changed
        );
        fs::remove_dir_all(&root).ok();

        // Case 2: commented table missing env altogether appends a new subtable.
        let root2 = scratch("codex-append-env-subtable");
        let path2 = root2.join(".codex/config.toml");
        fs::create_dir_all(path2.parent().unwrap()).unwrap();
        let original2 = "\
[mcp_servers.devcouncil]\n\
# keep comment\n\
command = \"/old/devcouncil\"\n\
args = [\"mcp\"]\n\
\n\
[mcp_servers.theirs]\n\
command = \"/opt/theirs\"\n";
        fs::write(&path2, original2).unwrap();

        let spec2 = devcouncil_spec(&root2);
        assert!(
            register_server(Host::Codex, &root2, &spec2, false)
                .unwrap()
                .changed
        );
        let after2 = fs::read_to_string(&path2).unwrap();
        assert!(after2.contains("# keep comment"), "{after2}");
        assert!(after2.contains("[mcp_servers.devcouncil.env]"), "{after2}");
        assert!(after2.contains("[mcp_servers.theirs]"), "{after2}");
        let entry2 = registered(Host::Codex, &root2, "devcouncil").unwrap();
        assert_eq!(entry2["command"], spec2.command);
        assert_eq!(entry2["env"], json!(spec2.env));
        fs::remove_dir_all(&root2).ok();
    }

    #[test]
    fn codex_preserves_inline_comments_and_replaces_multiline_args_span() {
        let root = scratch("codex-inline-comments-multiline-args");
        let path = root.join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "\
[mcp_servers.devcouncil]\n\
command = \"/old/devcouncil\"   # local binary\n\
args = [\n\
  \"old-subcommand\",\n\
  \"--flag\",\n\
] # keep args comment\n";
        fs::write(&path, original).unwrap();

        let spec = devcouncil_spec(&root);
        assert!(
            register_server(Host::Codex, &root, &spec, false)
                .unwrap()
                .changed
        );
        let after = fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("   # local binary"),
            "lost command comment:\n{after}"
        );
        assert!(
            after.contains(" # keep args comment"),
            "lost args comment:\n{after}"
        );
        assert!(
            !after.contains("old-subcommand"),
            "left stale multiline arg:\n{after}"
        );
        assert!(
            !after.contains("--flag"),
            "left stale multiline arg:\n{after}"
        );
        let entry = registered(Host::Codex, &root, "devcouncil").unwrap();
        assert_eq!(entry["command"], spec.command);
        assert_eq!(entry["args"], json!(["mcp"]));
        assert_eq!(entry["env"], json!(spec.env));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn codex_ignores_table_headers_inside_multiline_strings() {
        let root = scratch("codex-multiline-strings");
        let path = root.join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "\
note = \"\"\"\n\
[mcp_servers.devcouncil]\n\
command = \"fake\"\n\
\"\"\"\n\
\n\
[mcp_servers.devcouncil]\n\
command = \"/old/devcouncil\"\n\
args = [\"mcp\"]\n\
user_doc = '''\n\
[mcp_servers.other]\n\
command = \"also-fake\"\n\
'''\n\
\n\
[mcp_servers.theirs]\n\
command = \"/opt/theirs\"\n";
        fs::write(&path, original).unwrap();

        let spec = devcouncil_spec(&root);
        assert!(
            register_server(Host::Codex, &root, &spec, false)
                .unwrap()
                .changed
        );
        let after = fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("command = \"fake\""),
            "touched multiline basic string:\n{after}"
        );
        assert!(
            after.contains("command = \"also-fake\""),
            "touched multiline literal string:\n{after}"
        );
        let entry = registered(Host::Codex, &root, "devcouncil").unwrap();
        assert_eq!(entry["command"], spec.command);
        assert_eq!(entry["args"], json!(["mcp"]));
        assert_eq!(entry["env"], json!(spec.env));
        assert_eq!(
            entry["user_doc"],
            "[mcp_servers.other]\ncommand = \"also-fake\"\n"
        );
        let theirs = registered(Host::Codex, &root, "theirs").unwrap();
        assert_eq!(theirs["command"], "/opt/theirs");
        fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_document_or_parent_is_refused_and_nothing_lands_outside() {
        use std::os::unix::fs::symlink;
        for host in every_host() {
            let doc = host.project_document();
            // A linked leaf: the outside file must neither be disclosed into
            // the merge nor replaced.
            let base = scratch(&format!("link-leaf-{}", host.as_str()));
            let root = base.join("repo");
            let outside = base.join("outside");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let secret = outside.join("private");
            let secret_body = match doc.format {
                DocFormat::Json => r#"{"apiKey":"sk-SUPER-SECRET"}"#,
                DocFormat::Toml => "api_key = \"sk-SUPER-SECRET\"\n",
            };
            fs::write(&secret, secret_body).unwrap();
            let path = root.join(doc.rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(&secret, &path).unwrap();
            assert!(
                register_server(host, &root, &devcouncil_spec(&root), false).is_err(),
                "{host:?}: followed a linked {}",
                doc.rel
            );
            assert_eq!(fs::read_to_string(&secret).unwrap(), secret_body);
            assert!(fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink());
            fs::remove_dir_all(&base).ok();

            // A linked parent directory, where the document has one.
            let Some((parent, _)) = doc.rel.split_once('/') else {
                continue;
            };
            let base = scratch(&format!("link-parent-{}", host.as_str()));
            let root = base.join("repo");
            let outside = base.join("outside");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&outside).unwrap();
            symlink(&outside, root.join(parent)).unwrap();
            assert!(
                register_server(host, &root, &devcouncil_spec(&root), false).is_err(),
                "{host:?}: wrote through a linked {parent}"
            );
            assert_eq!(
                fs::read_dir(&outside).unwrap().count(),
                0,
                "{host:?}: wrote outside the repository"
            );
            fs::remove_dir_all(&base).ok();
        }
    }

    #[test]
    fn a_server_request_is_validated_before_anything_is_written() {
        // Absolute means a drive on Windows; `/opt/dc` is rooted but not
        // absolute there, so a fixed Unix path would be refused as relative.
        let (command, repo) = if cfg!(windows) {
            (r"C:\opt\dc", r"C:\repo")
        } else {
            ("/opt/dc", "/repo")
        };
        let ok = serde_json::json!({"servers":[{
            "name":"devcouncil","command":command,"args":["mcp"],
            "env":{"DEVCOUNCIL_PROJECT_ROOT":repo},"cwd":repo}]})
        .to_string();
        let specs = parse_server_request(ok.as_bytes()).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].env["DEVCOUNCIL_PROJECT_ROOT"], repo);

        for (label, body) in [
            ("not json", "{".to_string()),
            ("not an object", "[]".to_string()),
            ("no servers", "{}".to_string()),
            ("empty", r#"{"servers":[]}"#.to_string()),
            ("unknown top key", r#"{"servers":[],"extra":1}"#.to_string()),
            (
                "unknown server key",
                r#"{"servers":[{"name":"a","command":"/x","shell":true}]}"#.to_string(),
            ),
            (
                "relative command",
                r#"{"servers":[{"name":"a","command":"devcouncil"}]}"#.to_string(),
            ),
            (
                "relative cwd",
                r#"{"servers":[{"name":"a","command":"/x","cwd":"repo"}]}"#.to_string(),
            ),
            (
                "devmap is reserved",
                r#"{"servers":[{"name":"devmap","command":"/x"}]}"#.to_string(),
            ),
            (
                "bad name",
                r#"{"servers":[{"name":"../x","command":"/x"}]}"#.to_string(),
            ),
            (
                "upper name",
                r#"{"servers":[{"name":"DevCouncil","command":"/x"}]}"#.to_string(),
            ),
            (
                "duplicate",
                r#"{"servers":[{"name":"a","command":"/x"},{"name":"a","command":"/y"}]}"#
                    .to_string(),
            ),
            (
                "arg not string",
                r#"{"servers":[{"name":"a","command":"/x","args":[1]}]}"#.to_string(),
            ),
            (
                "env not string",
                r#"{"servers":[{"name":"a","command":"/x","env":{"K":1}}]}"#.to_string(),
            ),
            (
                "env bad key",
                r#"{"servers":[{"name":"a","command":"/x","env":{"1K":"v"}}]}"#.to_string(),
            ),
            (
                "nul",
                "{\"servers\":[{\"name\":\"a\",\"command\":\"/x\\u0000\"}]}".to_string(),
            ),
            (
                "too many",
                format!(
                    r#"{{"servers":[{}]}}"#,
                    (0..=MAX_REQUESTED_SERVERS)
                        .map(|i| format!(r#"{{"name":"s{i}","command":"/x"}}"#))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            ),
            ("oversized", " ".repeat(MAX_SERVER_REQUEST_BYTES + 1)),
        ] {
            // Each case must be refused for its own reason, so the commands
            // the table treats as absolute are absolute on Windows too.
            let body = if cfg!(windows) {
                body.replace("\"/x", r#""C:\\x"#)
                    .replace("\"/y", r#""C:\\y"#)
            } else {
                body
            };
            assert!(
                parse_server_request(body.as_bytes()).is_err(),
                "{label}: accepted {body:?}"
            );
        }
    }

    #[test]
    fn a_server_its_document_refuses_stops_integrate_before_any_write() {
        let root = scratch("integrate-preflight");
        fs::write(root.join("opencode.json"), "{ not json").unwrap();
        let result = integrate(
            Host::OpenCode,
            &root,
            &fixture_exe("/opt/devmap/bin/devmap"),
            &empty_map(),
            "m",
            "g",
            "s",
            std::slice::from_ref(&devcouncil_spec(&root)),
            false,
            false,
            devmap_query::guides::HandWrittenGuides::Preserve,
            false,
        );
        assert!(
            result.is_err(),
            "integrated past an unreadable opencode.json"
        );
        let mut left: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["opencode.json"],
            "DevMap's half was written before the refusal"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn integrate_writes_the_callers_server_and_check_reports_instead_of_failing() {
        let root = scratch("integrate-servers");
        let spec = devcouncil_spec(&root);
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let map = empty_map();
        // Warp: no user-level document and no skills, so nothing here reaches
        // the user's home directory.
        let check = integrate(
            Host::Warp,
            &root,
            &exe,
            &map,
            "m",
            "g",
            "s",
            std::slice::from_ref(&spec),
            false,
            true,
            devmap_query::guides::HandWrittenGuides::Preserve,
            false,
        )
        .unwrap();
        assert!(!check.check_ok, "a missing server is drift");
        assert!(check.servers.iter().all(|s| s.changed));
        assert!(
            registered(Host::Warp, &root, "devcouncil").is_none(),
            "check wrote"
        );

        integrate(
            Host::Warp,
            &root,
            &exe,
            &map,
            "m",
            "g",
            "s",
            std::slice::from_ref(&spec),
            false,
            false,
            devmap_query::guides::HandWrittenGuides::Preserve,
            false,
        )
        .unwrap();
        assert!(registered(Host::Warp, &root, "devcouncil").is_some());
        assert!(registered(Host::Warp, &root, MCP_SERVER_NAME).is_some());
        let again = integrate(
            Host::Warp,
            &root,
            &exe,
            &map,
            "m",
            "g",
            "s",
            std::slice::from_ref(&spec),
            false,
            true,
            devmap_query::guides::HandWrittenGuides::Preserve,
            false,
        )
        .unwrap();
        assert!(
            again.check_ok,
            "a current install reported drift: {again:?}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn is_owned_devmap_entry_recognizes_argv_form_and_rejects_foreign() {
        assert!(is_owned_devmap_entry(&json!({
            "type": "local",
            "command": ["/opt/devmap/bin/devmap", "--root", "/repo", "mcp"],
            "enabled": true,
        })));
        assert!(is_owned_devmap_entry(&json!({
            "type": "local",
            "command": ["/opt/devmap/bin/devmap", "mcp"],
        })));
        assert!(is_owned_devmap_entry(&json!({
            "command": "/opt/devmap/bin/devmap",
            "args": ["--root", "/repo", "mcp"],
        })));
        assert!(!is_owned_devmap_entry(&json!({
            "type": "local",
            "command": ["mcp"],
        })));
        assert!(!is_owned_devmap_entry(&json!({
            "type": "local",
            "command": ["/opt/other/devmap", "serve"],
        })));
        assert!(!is_owned_devmap_entry(&json!({
            "command": "/opt/devmap/bin/devmap",
        })));
    }

    #[test]
    fn opencode_remove_strips_devmap_and_plugin_while_preserving_unrelated_entries() {
        let root = scratch("opencode-remove");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let config = root.join("opencode.json");
        fs::write(
            &config,
            serde_json::to_string_pretty(&json!({
                "$schema": "https://opencode.ai/config.json",
                "mcp": {
                    "other": {
                        "type": "local",
                        "command": ["/usr/bin/other", "serve"]
                    }
                },
                "plugin": ["other-plugin"]
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();

        merge_host_mcp(Host::OpenCode, &root, &exe, false).unwrap();
        merge_opencode_plugin(&root, &exe, false).unwrap();
        let installed = read(&config);
        assert!(installed["mcp"].get("devmap").is_some());
        assert_eq!(installed["plugin"].as_array().unwrap().len(), 2);

        let removals = remove_registered_in_scope(
            Host::OpenCode,
            IntegrateScope::Project,
            Some(&root),
            &[MCP_SERVER_NAME.to_string()],
            std::slice::from_ref(&config),
            false,
            false,
        )
        .unwrap();
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0].removed, vec!["devmap"]);
        assert!(removals[0].changed);
        assert!(removals[0].note.is_empty());

        let after = read(&config);
        assert_eq!(after["$schema"], json!("https://opencode.ai/config.json"));
        assert!(after["mcp"].get("devmap").is_none());
        assert!(after["mcp"].get("other").is_some());
        assert_eq!(after["plugin"], json!(["other-plugin"]));

        // String plugin spellings (`./` and `file://`) and sole-element arrays
        // drop the `plugin` key cleanly when removed.
        let ours = opencode_plugin_ref(&root).unwrap();
        for plugin_value in [
            json!(format!("./{ours}")),
            json!(format!("file://{ours}")),
            json!([ours]),
        ] {
            fs::write(
                &config,
                serde_json::to_string_pretty(&json!({
                    "$schema": "https://opencode.ai/config.json",
                    "plugin": plugin_value,
                }))
                .unwrap()
                    + "\n",
            )
            .unwrap();
            let removals = remove_registered_in_scope(
                Host::OpenCode,
                IntegrateScope::Project,
                Some(&root),
                &[MCP_SERVER_NAME.to_string()],
                std::slice::from_ref(&config),
                false,
                false,
            )
            .unwrap();
            assert_eq!(removals.len(), 1);
            assert!(removals[0].changed);
            assert!(removals[0].removed.is_empty());
            let cleaned = read(&config);
            assert!(cleaned.get("plugin").is_none(), "{cleaned}");
            assert_eq!(cleaned["$schema"], json!("https://opencode.ai/config.json"));
        }

        // Foreign `devmap` entry whose `command` does not end in `"mcp"` is left in place.
        fs::write(
            &config,
            serde_json::to_string_pretty(&json!({
                "mcp": {
                    "devmap": {
                        "type": "local",
                        "command": ["/opt/custom/devmap", "serve"]
                    }
                }
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();
        let foreign = remove_registered_in_scope(
            Host::OpenCode,
            IntegrateScope::Project,
            Some(&root),
            &[MCP_SERVER_NAME.to_string()],
            std::slice::from_ref(&config),
            false,
            false,
        )
        .unwrap();
        assert_eq!(foreign.len(), 1);
        assert!(foreign[0].removed.is_empty());
        assert!(!foreign[0].changed);
        assert!(foreign[0].note.contains("left in place"));
        assert!(read(&config)["mcp"].get("devmap").is_some());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn opencode_remove_check_reports_pending_when_only_plugin_remains() {
        let root = scratch("opencode-remove-check");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let config = root.join("opencode.json");

        merge_opencode_plugin(&root, &exe, false).unwrap();
        let before = read(&config);
        assert!(before.get("mcp").is_none());
        assert!(before.get("plugin").is_some());

        let check = remove_registered_in_scope(
            Host::OpenCode,
            IntegrateScope::Project,
            Some(&root),
            &[MCP_SERVER_NAME.to_string()],
            std::slice::from_ref(&config),
            false,
            true,
        )
        .unwrap();
        assert_eq!(check.len(), 1);
        assert!(check[0].changed);
        assert!(check[0].removed.is_empty());
        assert!(check[0].note.is_empty());
        assert_eq!(read(&config), before, "--check must not modify the file");

        let applied = remove_registered_in_scope(
            Host::OpenCode,
            IntegrateScope::Project,
            Some(&root),
            &[MCP_SERVER_NAME.to_string()],
            std::slice::from_ref(&config),
            false,
            false,
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].changed);
        assert!(read(&config).get("plugin").is_none());

        let clean = remove_registered_in_scope(
            Host::OpenCode,
            IntegrateScope::Project,
            Some(&root),
            &[MCP_SERVER_NAME.to_string()],
            std::slice::from_ref(&config),
            false,
            true,
        )
        .unwrap();
        assert!(clean.is_empty(), "expected clean check, got {clean:?}");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn merge_global_mcp_updates_owned_local_scope_and_flags_foreign_leaving_other_projects() {
        let base = scratch("claude-merge-local-scope");
        let repo = base.join("repo");
        let other = base.join("other");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&other).unwrap();
        let claude_json = base.join(".claude.json");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let repo_key = format!("{}/", repo.display());
        let other_key = other.display().to_string();

        fs::write(
            &claude_json,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "devmap": {
                        "type": "stdio",
                        "command": exe.display().to_string(),
                        "args": ["mcp"]
                    }
                },
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": {
                                "type": "stdio",
                                "command": "/missing/old/devmap",
                                "args": ["--db", "/old/devmap.sqlite", "mcp"]
                            },
                            "other-server": { "command": "/usr/bin/other" }
                        }
                    },
                    other_key.clone(): {
                        "mcpServers": {
                            "devmap": {
                                "type": "stdio",
                                "command": "/other/devmap",
                                "args": ["--db", "/other.sqlite", "mcp"]
                            }
                        }
                    }
                }
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();

        // Dry-run / check must report change without modifying disk.
        let before = read(&claude_json);
        let dry = merge_global_mcp_for_project(&claude_json, &exe, Some(&repo), true).unwrap();
        assert!(dry.changed);
        assert!(dry.removed_stale_db);
        assert!(!dry.needs_attention);
        assert_eq!(read(&claude_json), before);

        // Apply updates active repo local-scope entry and leaves unrelated project untouched.
        let applied = merge_global_mcp_for_project(&claude_json, &exe, Some(&repo), false).unwrap();
        assert!(applied.changed);
        assert!(applied.removed_stale_db);
        assert!(!applied.needs_attention);
        let after = read(&claude_json);
        assert_eq!(
            after["projects"][&repo_key]["mcpServers"]["devmap"]["command"],
            json!(exe.display().to_string())
        );
        assert_eq!(
            after["projects"][&repo_key]["mcpServers"]["devmap"]["args"],
            json!(["mcp"])
        );
        assert!(after["projects"][&repo_key]["mcpServers"]["other-server"].is_object());
        assert_eq!(
            after["projects"][&other_key]["mcpServers"]["devmap"]["command"],
            json!("/other/devmap")
        );

        // Foreign local-scope entry must be left untouched and flagged needs_attention.
        fs::write(
            &claude_json,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "devmap": {
                        "type": "stdio",
                        "command": exe.display().to_string(),
                        "args": ["mcp"]
                    }
                },
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": {
                                "command": "/custom/wrapper",
                                "args": ["serve"]
                            }
                        }
                    }
                }
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();
        let foreign = merge_global_mcp_for_project(&claude_json, &exe, Some(&repo), false).unwrap();
        assert!(!foreign.changed);
        assert!(foreign.needs_attention);
        assert_eq!(
            read(&claude_json)["projects"][&repo_key]["mcpServers"]["devmap"]["command"],
            json!("/custom/wrapper")
        );

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn retire_beside_plugin_handles_local_scope_owned_pinned_foreign_and_read_only() {
        let base = scratch("claude-retire-local-scope");
        let repo = base.join("repo");
        let other = base.join("other");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&other).unwrap();
        let claude_json = base.join(".claude.json");
        let plugin_mcp = base.join("plugin/.mcp.json");
        let repo_key = repo.display().to_string();
        let other_key = other.display().to_string();

        // 1. Self-root-pinned local-scope entry requires --retire-duplicates.
        fs::write(
            &claude_json,
            serde_json::to_string_pretty(&json!({
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": {
                                "command": "/opt/devmap",
                                "args": ["--root", repo_key.clone(), "mcp"]
                            },
                            "keep": { "command": "/usr/bin/keep" }
                        }
                    },
                    other_key.clone(): {
                        "mcpServers": {
                            "devmap": { "command": "/opt/devmap", "args": ["mcp"] }
                        }
                    }
                }
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();

        let without_flag = retire_beside_plugin(
            &claude_json,
            &plugin_mcp,
            "user-scope",
            Some(&repo),
            false,
            false,
        )
        .unwrap();
        assert!(!without_flag.changed);
        assert!(without_flag.needs_attention);
        assert!(read(&claude_json)["projects"][&repo_key]["mcpServers"]
            .get("devmap")
            .is_some());

        // Dry-run with --retire-duplicates reports change without writing.
        let before = read(&claude_json);
        let dry = retire_beside_plugin(
            &claude_json,
            &plugin_mcp,
            "user-scope",
            Some(&repo),
            true,
            true,
        )
        .unwrap();
        assert!(dry.changed);
        assert!(!dry.needs_attention);
        assert_eq!(read(&claude_json), before);

        // Apply with --retire-duplicates removes local-scope devmap and preserves keep + other project.
        let retired = retire_beside_plugin(
            &claude_json,
            &plugin_mcp,
            "user-scope",
            Some(&repo),
            true,
            false,
        )
        .unwrap();
        assert!(retired.changed);
        assert!(!retired.needs_attention);
        let after = read(&claude_json);
        assert!(after["projects"][&repo_key]["mcpServers"]
            .get("devmap")
            .is_none());
        assert!(after["projects"][&repo_key]["mcpServers"]
            .get("keep")
            .is_some());
        assert!(after["projects"][&other_key]["mcpServers"]
            .get("devmap")
            .is_some());

        // 2. Foreign and custom --db local-scope entries stay untouched with needs_attention.
        for entry in [
            json!({"command": "/custom/tool", "args": ["serve"]}),
            json!({"command": "/opt/devmap", "args": ["--db", "/custom.sqlite", "mcp"]}),
        ] {
            fs::write(
                &claude_json,
                serde_json::to_string_pretty(&json!({
                    "projects": {
                        repo_key.clone(): {
                            "mcpServers": { "devmap": entry.clone() }
                        }
                    }
                }))
                .unwrap()
                    + "\n",
            )
            .unwrap();
            let outcome = retire_beside_plugin(
                &claude_json,
                &plugin_mcp,
                "user-scope",
                Some(&repo),
                true,
                false,
            )
            .unwrap();
            assert!(!outcome.changed);
            assert!(outcome.needs_attention);
            assert_eq!(
                read(&claude_json)["projects"][&repo_key]["mcpServers"]["devmap"],
                entry
            );
        }

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn cut_json_servers_removes_claude_local_scope_without_disturbing_other_servers_or_projects() {
        let base = scratch("claude-cut-local-scope");
        let repo = base.join("repo");
        let other = base.join("other");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&other).unwrap();
        let claude_json = base.join(".claude.json");
        let other_key = other.display().to_string();

        #[cfg(unix)]
        let repo_key = {
            let link = base.join("repo-link");
            std::os::unix::fs::symlink(&repo, &link).unwrap();
            link.display().to_string()
        };
        #[cfg(not(unix))]
        let repo_key = repo.display().to_string();

        let text = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "devmap": { "command": "/opt/devmap", "args": ["mcp"] },
                "top-other": { "command": "/usr/bin/top" }
            },
            "projects": {
                repo_key.clone(): {
                    "mcpServers": {
                        "devmap": { "command": "/opt/devmap", "args": ["--root", repo_key.clone(), "mcp"] },
                        "local-other": { "command": "/usr/bin/local" }
                    }
                },
                other_key.clone(): {
                    "mcpServers": {
                        "devmap": { "command": "/opt/devmap", "args": ["mcp"] }
                    }
                }
            }
        }))
        .unwrap();

        let (updated, removed, note) = cut_json_servers(
            &claude_json,
            &text,
            Some("mcpServers"),
            &[MCP_SERVER_NAME.to_string()],
            None,
            Some(&repo),
        )
        .unwrap();
        assert_eq!(removed, vec!["devmap"]);
        assert!(note.is_none());
        let parsed: Value = serde_json::from_str(&updated.unwrap()).unwrap();
        assert!(parsed["mcpServers"].get("devmap").is_none());
        assert!(parsed["mcpServers"].get("top-other").is_some());
        assert!(parsed["projects"][&repo_key]["mcpServers"]
            .get("devmap")
            .is_none());
        assert!(parsed["projects"][&repo_key]["mcpServers"]
            .get("local-other")
            .is_some());
        assert!(parsed["projects"][&other_key]["mcpServers"]
            .get("devmap")
            .is_some());

        // Foreign local-scope entry is left in place with a note.
        let foreign_text = serde_json::to_string_pretty(&json!({
            "projects": {
                repo_key.clone(): {
                    "mcpServers": {
                        "devmap": { "command": "/custom/tool", "args": ["serve"] }
                    }
                }
            }
        }))
        .unwrap();
        let (updated, removed, note) = cut_json_servers(
            &claude_json,
            &foreign_text,
            Some("mcpServers"),
            &[MCP_SERVER_NAME.to_string()],
            None,
            Some(&repo),
        )
        .unwrap();
        assert!(updated.is_none());
        assert!(removed.is_empty());
        assert!(note.unwrap().contains("left in place"));

        fs::remove_dir_all(&base).ok();
    }

    fn with_test_home<T>(home: &Path, f: impl FnOnce() -> T) -> T {
        struct Reset(Option<PathBuf>);
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_HOME_OVERRIDE.with(|cell| {
                    *cell.borrow_mut() = self.0.take();
                });
            }
        }
        let previous =
            TEST_HOME_OVERRIDE.with(|cell| cell.borrow_mut().replace(home.to_path_buf()));
        let _guard = Reset(previous);
        f()
    }

    #[test]
    fn codex_plugin_manifest_paths_all_resolve_inside_plugin_dir() {
        let dir = scratch("codex-manifest-paths");
        let plugin = dir.join(".codex-plugin");
        let hooks = dir.join("hooks");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        write_codex_plugin_assets(&plugin, &hooks, &exe, false, false).unwrap();

        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(plugin.join("plugin.json")).unwrap()).unwrap();
        assert_eq!(manifest["hooks"].as_str(), Some("./hooks/hooks.json"));
        assert_eq!(manifest["mcpServers"].as_str(), Some("./.mcp.json"));
        assert_eq!(manifest["skills"].as_str(), Some("./skills"));

        for field in ["hooks", "mcpServers", "skills"] {
            let rel = manifest
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("missing `{field}` in plugin.json: {manifest}"));
            assert!(
                !rel.starts_with('/') && !rel.contains(".."),
                "{field}: expected relative path inside .codex-plugin/, got {rel:?}"
            );
            let resolved = plugin.join(rel);
            assert!(
                resolved.exists(),
                ".codex-plugin/plugin.json field `{field}` points to `{rel}`, which does not exist at {}",
                resolved.display()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_plugin_assets_writes_mcp_json_and_all_five_skills_with_ownership_checks() {
        let dir = scratch("codex-bundle-complete");
        let plugin = dir.join(".codex-plugin");
        let hooks = dir.join("hooks");
        let exe = fixture_exe("/opt/devmap/bin/devmap");

        let assets = write_codex_plugin_assets(&plugin, &hooks, &exe, false, false).unwrap();
        assert!(assets.kept.is_empty(), "{:?}", assets.kept);
        assert!(plugin.join("plugin.json").is_file());
        assert!(plugin.join("hooks").join("hooks.json").is_file());
        assert!(plugin.join(".mcp.json").is_file());

        let mcp_doc = read(&plugin.join(".mcp.json"));
        assert_eq!(
            mcp_doc["mcpServers"]["devmap"]["args"],
            json!(["mcp"]),
            "{mcp_doc}"
        );
        assert_eq!(
            mcp_doc["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
            json!("core"),
            "{mcp_doc}"
        );

        for (name, _) in crate::claude::PLUGIN_SKILLS {
            let skill_path = plugin.join("skills").join(name).join("SKILL.md");
            assert!(
                skill_path.is_file(),
                "missing bundled skill {}",
                skill_path.display()
            );
        }

        // Second run is a no-op.
        let again = write_codex_plugin_assets(&plugin, &hooks, &exe, true, false).unwrap();
        assert!(again.outcomes.is_empty(), "{:?}", again.outcomes);
        assert!(again.kept.is_empty(), "{:?}", again.kept);

        // Foreign .mcp.json and skill file are kept untouched without --force.
        let foreign_mcp =
            "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"/bin/true\"}\n  }\n}\n";
        let foreign_skill = "# Custom user skill\n";
        fs::write(plugin.join(".mcp.json"), foreign_mcp).unwrap();
        let devmap_skill = plugin.join("skills").join("devmap").join("SKILL.md");
        fs::write(&devmap_skill, foreign_skill).unwrap();

        let kept_run = write_codex_plugin_assets(&plugin, &hooks, &exe, false, false).unwrap();
        assert_eq!(kept_run.kept.len(), 2, "{:?}", kept_run.kept);
        assert_eq!(
            fs::read_to_string(plugin.join(".mcp.json")).unwrap(),
            foreign_mcp
        );
        assert_eq!(fs::read_to_string(&devmap_skill).unwrap(), foreign_skill);

        // --force backs up and replaces both foreign files.
        let forced = write_codex_plugin_assets(&plugin, &hooks, &exe, false, true).unwrap();
        assert!(forced.kept.is_empty(), "{:?}", forced.kept);
        let replaced_mcp = read(&plugin.join(".mcp.json"));
        assert!(replaced_mcp["mcpServers"].get("devmap").is_some());
        assert!(fs::read_to_string(&devmap_skill)
            .unwrap()
            .contains("name: devmap"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opencode_scope_all_writes_user_config_and_opencode_and_warp_install_skills() {
        let home = scratch("oc-warp-home");
        let oc_root = scratch("oc-scope-all-root");
        let warp_root = scratch("warp-skills-root");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let map = empty_map();

        // Pre-seed user config with an unrelated key and server to verify merge preserves them.
        let user_cfg = home.join(".config").join("opencode").join("opencode.json");
        fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
        fs::write(
            &user_cfg,
            serde_json::to_string_pretty(&json!({
                "theme": "solarized",
                "mcp": {
                    "other": { "type": "local", "command": ["/usr/bin/other"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        with_test_home(&home, || {
            let oc_report = integrate_with_scope(
                Host::OpenCode,
                IntegrateScope::All,
                &oc_root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(oc_report.kept.is_empty(), "{oc_report:?}");

            assert!(
                user_cfg.is_file(),
                "IntegrateScope::All must write ~/.config/opencode/opencode.json"
            );
            let user_doc = read(&user_cfg);
            assert_eq!(user_doc["theme"], "solarized");
            assert!(
                user_doc["mcp"].get("other").is_some(),
                "existing user MCP server must survive: {user_doc}"
            );
            assert_eq!(
                user_doc["mcp"]["devmap"]["type"],
                json!("local"),
                "{user_doc}"
            );
            let argv = user_doc["mcp"]["devmap"]["command"]
                .as_array()
                .expect("opencode user command argv");
            assert_eq!(
                argv.last().and_then(Value::as_str),
                Some("mcp"),
                "{user_doc}"
            );

            for (name, _) in crate::claude::PLUGIN_SKILLS {
                assert!(
                    oc_root
                        .join(".opencode")
                        .join("skills")
                        .join(name)
                        .join("SKILL.md")
                        .is_file(),
                    "OpenCode missing .opencode/skills/{name}/SKILL.md"
                );
            }

            let oc_check = integrate_with_scope(
                Host::OpenCode,
                IntegrateScope::All,
                &oc_root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(oc_check.check_ok, "OpenCode check drifted: {oc_check:?}");

            let warp_report = integrate_with_scope(
                Host::Warp,
                IntegrateScope::All,
                &warp_root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(warp_report.kept.is_empty(), "{warp_report:?}");
            for (name, _) in crate::claude::PLUGIN_SKILLS {
                assert!(
                    warp_root
                        .join(".agents")
                        .join("skills")
                        .join(name)
                        .join("SKILL.md")
                        .is_file(),
                    "Warp missing .agents/skills/{name}/SKILL.md"
                );
            }
            let warp_check = integrate_with_scope(
                Host::Warp,
                IntegrateScope::All,
                &warp_root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(warp_check.check_ok, "Warp check drifted: {warp_check:?}");
        });

        fs::remove_dir_all(&home).ok();
        fs::remove_dir_all(&oc_root).ok();
        fs::remove_dir_all(&warp_root).ok();
    }

    #[test]
    fn antigravity_integrate_writes_http_with_stdio_fallback_sidecar_and_user_skills() {
        let home = scratch("agy-sidecar-home");
        let root = scratch("agy-sidecar-root");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let map = empty_map();

        with_test_home(&home, || {
            let report = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::All,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(report.kept.is_empty(), "{report:?}");

            // Both project and global MCP configs use HTTP on port 9095 with stdio fallback.
            for mcp_path in [
                root.join(".agents").join("mcp_config.json"),
                home.join(".gemini").join("config").join("mcp_config.json"),
            ] {
                let doc = read(&mcp_path);
                let entry = &doc["mcpServers"]["devmap"];
                assert_eq!(entry["url"], json!("http://127.0.0.1:9095/mcp"), "{doc}");
                assert_eq!(entry["transport"], json!("http"), "{doc}");
                assert_eq!(entry["fallback_transport"], json!("stdio"), "{doc}");
            }

            // Sidecar manifests are installed for port 9095 and /map_preview.html:
            // project sidecar pins --root, user sidecar stays unpinned.
            let canonical_root = root.canonicalize().unwrap();
            for (sidecar_path, expected_args) in [
                (
                    root.join(".agents")
                        .join("sidecars")
                        .join("devmap")
                        .join("sidecar.json"),
                    json!([
                        "--root",
                        canonical_root.to_str().unwrap(),
                        "mcp",
                        "--http",
                        "127.0.0.1:9095"
                    ]),
                ),
                (
                    home.join(".gemini")
                        .join("antigravity")
                        .join("sidecars")
                        .join("devmap")
                        .join("sidecar.json"),
                    json!(["mcp", "--http", "127.0.0.1:9095"]),
                ),
            ] {
                assert!(
                    sidecar_path.is_file(),
                    "missing sidecar manifest at {}",
                    sidecar_path.display()
                );
                let sidecar = read(&sidecar_path);
                assert_eq!(sidecar["args"], expected_args, "{sidecar}");
                assert_eq!(sidecar["has_web_ui"], json!(true), "{sidecar}");
                assert_eq!(
                    sidecar["ui_config"]["views"][0]["path"],
                    json!("/map_preview.html"),
                    "{sidecar}"
                );
            }

            // Both project .agents/skills and user ~/.gemini/antigravity/skills receive all 5 skills.
            for (name, _) in crate::claude::PLUGIN_SKILLS {
                assert!(
                    root.join(".agents")
                        .join("skills")
                        .join(name)
                        .join("SKILL.md")
                        .is_file(),
                    "missing project skill {name}"
                );
                assert!(
                    home.join(".gemini")
                        .join("antigravity")
                        .join("skills")
                        .join(name)
                        .join("SKILL.md")
                        .is_file(),
                    "missing user skill ~/.gemini/antigravity/skills/{name}/SKILL.md"
                );
            }

            // Re-running with --check reports clean.
            let check = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::All,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(check.check_ok, "Antigravity check drifted: {check:?}");
        });

        fs::remove_dir_all(&home).ok();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn antigravity_project_sidecar_pins_root_and_http_entries_omit_type() {
        let home = scratch("agy-pin-home");
        let root = scratch("agy-pin-root");
        let canonical_root = root.canonicalize().unwrap();
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let map = empty_map();

        with_test_home(&home, || {
            let report = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::All,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(report.kept.is_empty(), "{report:?}");

            // Both project and global MCP configs omit "type" while keeping HTTP + stdio fallback.
            for mcp_path in [
                root.join(".agents").join("mcp_config.json"),
                home.join(".gemini").join("config").join("mcp_config.json"),
            ] {
                let doc = read(&mcp_path);
                let entry = &doc["mcpServers"]["devmap"];
                assert!(
                    entry.get("type").is_none(),
                    "HTTP MCP entry must not retain conflicting \"type\": {doc}"
                );
                assert_eq!(entry["url"], json!("http://127.0.0.1:9095/mcp"), "{doc}");
                assert_eq!(entry["transport"], json!("http"), "{doc}");
                assert_eq!(entry["fallback_transport"], json!("stdio"), "{doc}");
            }

            // Project sidecar pins --root <abs_root>; user sidecar stays unpinned.
            let project_sidecar = read(
                &root
                    .join(".agents")
                    .join("sidecars")
                    .join("devmap")
                    .join("sidecar.json"),
            );
            assert_eq!(
                project_sidecar["args"],
                json!([
                    "--root",
                    canonical_root.to_str().unwrap(),
                    "mcp",
                    "--http",
                    "127.0.0.1:9095"
                ]),
                "{project_sidecar}"
            );

            let user_sidecar = read(
                &home
                    .join(".gemini")
                    .join("antigravity")
                    .join("sidecars")
                    .join("devmap")
                    .join("sidecar.json"),
            );
            assert_eq!(
                user_sidecar["args"],
                json!(["mcp", "--http", "127.0.0.1:9095"]),
                "{user_sidecar}"
            );

            let check = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::All,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(
                check.check_ok,
                "Antigravity --scope all --check drifted: {check:?}"
            );
        });

        fs::remove_dir_all(&home).ok();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn antigravity_user_scope_syncs_sidecar_and_skills_with_check_and_force() {
        let home = scratch("agy-user-scope-home");
        let root = scratch("agy-user-scope-root");
        let exe = fixture_exe("/opt/devmap/bin/devmap");
        let map = empty_map();

        with_test_home(&home, || {
            let mcp_path = home.join(".gemini").join("config").join("mcp_config.json");
            let sidecar_path = home
                .join(".gemini")
                .join("antigravity")
                .join("sidecars")
                .join("devmap")
                .join("sidecar.json");

            // Dry-run and check before install write nothing and report not clean.
            let dry = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                true,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(
                !dry.check_ok,
                "dry-run before install should not be clean: {dry:?}"
            );
            assert!(
                !mcp_path.exists(),
                "dry-run must not write global mcp_config.json"
            );
            assert!(
                !sidecar_path.exists(),
                "dry-run must not write user sidecar.json"
            );
            assert!(
                !home.join(".gemini").join("antigravity").exists(),
                "dry-run must not create ~/.gemini/antigravity"
            );

            let pre_check = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(
                !pre_check.check_ok,
                "check before install should be false: {pre_check:?}"
            );
            assert!(!pre_check.skills_differing.is_empty(), "{pre_check:?}");
            assert!(
                !sidecar_path.exists(),
                "check must not write user sidecar.json"
            );

            // Install in user scope writes global MCP config, unpinned user sidecar, and all 5 skills.
            let install = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(install.kept.is_empty(), "{install:?}");
            assert!(
                !install.hooks.is_empty(),
                "sidecar outcome should be in hooks: {install:?}"
            );
            assert_eq!(
                install.skills_written.len(),
                crate::claude::PLUGIN_SKILLS.len(),
                "{install:?}"
            );

            let doc = read(&mcp_path);
            let entry = &doc["mcpServers"]["devmap"];
            assert!(entry.get("type").is_none(), "{doc}");
            assert_eq!(entry["url"], json!("http://127.0.0.1:9095/mcp"), "{doc}");
            assert_eq!(entry["transport"], json!("http"), "{doc}");
            assert_eq!(entry["fallback_transport"], json!("stdio"), "{doc}");

            assert!(sidecar_path.is_file(), "missing user sidecar manifest");
            let sidecar = read(&sidecar_path);
            assert_eq!(
                sidecar["args"],
                json!(["mcp", "--http", "127.0.0.1:9095"]),
                "{sidecar}"
            );

            for (name, _) in crate::claude::PLUGIN_SKILLS {
                assert!(
                    home.join(".gemini")
                        .join("antigravity")
                        .join("skills")
                        .join(name)
                        .join("SKILL.md")
                        .is_file(),
                    "missing user skill ~/.gemini/antigravity/skills/{name}/SKILL.md"
                );
            }

            // Re-running with --check reports clean.
            let post_check = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(
                post_check.check_ok,
                "Antigravity --scope user --check drifted: {post_check:?}"
            );
            assert!(post_check.skills_differing.is_empty(), "{post_check:?}");

            // Foreign sidecar is preserved without --force and replaced with backup under --force.
            let foreign = r#"{"display_name": "Custom Sidecar", "args": ["serve"]}"#;
            fs::write(&sidecar_path, foreign).unwrap();

            let kept_report = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert_eq!(
                kept_report.kept,
                vec![sidecar_path.clone()],
                "{kept_report:?}"
            );
            assert!(
                !kept_report.check_ok,
                "kept foreign sidecar must make check_ok false"
            );
            assert_eq!(fs::read_to_string(&sidecar_path).unwrap(), foreign);

            let forced = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                false,
                devmap_query::guides::HandWrittenGuides::Preserve,
                true,
                false,
            )
            .unwrap();
            assert!(forced.kept.is_empty(), "{forced:?}");
            let replaced = read(&sidecar_path);
            assert_eq!(
                replaced["args"],
                json!(["mcp", "--http", "127.0.0.1:9095"]),
                "{replaced}"
            );
            let backup_exists = fs::read_dir(sidecar_path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("sidecar.json.devcouncil-backup-")
                });
            assert!(
                backup_exists,
                "expected backup beside replaced foreign sidecar"
            );

            let final_check = integrate_with_scope(
                Host::Antigravity,
                IntegrateScope::User,
                &root,
                &exe,
                &map,
                "m",
                "g",
                "s",
                &[],
                false,
                true,
                devmap_query::guides::HandWrittenGuides::Preserve,
                false,
                false,
            )
            .unwrap();
            assert!(final_check.check_ok, "{final_check:?}");
        });

        fs::remove_dir_all(&home).ok();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn antigravity_user_scope_servers_only_skips_user_sidecar_and_skills() {
        let home = scratch("agy-user-servers-only-home");

        with_test_home(&home, || {
            let report =
                integrate_user_scope(Host::Antigravity, None, &[], true, false, false, false)
                    .unwrap();
            assert!(report.check_ok, "{report:?}");
            assert!(report.hooks.is_empty(), "{report:?}");
            assert!(report.skills_written.is_empty(), "{report:?}");
            assert!(
                !home.join(".gemini").join("antigravity").exists(),
                "servers-only must not create ~/.gemini/antigravity"
            );
        });

        fs::remove_dir_all(&home).ok();
    }
}
