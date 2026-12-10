use std::path::{Path, PathBuf};

use devmap_query::CODE_GRAPH_SCHEMA_VERSION;
use devmap_store::Store;

use crate::agents;
use crate::cli::Cli;
use crate::installation::{
    binaries_skew_warning, build_identity_json, duplicate_mcp_registration_warning,
    host_command_defect_warning, inventory_devmap_binaries, mcp_registration_inventory,
    missing_binary_warning, plugin_cleanup_note, plugin_issues, post_tool_use_matcher_warning,
    profile_hooks_warning, stale_server_warning, stray_state_warning, PluginIssueKind,
};
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "Doctor")]
pub(crate) struct Args {
    /// Exit non-zero on `warning`-level diagnostics in addition to `error`-level
    /// diagnostics.
    #[arg(long)]
    pub(crate) strict: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticSeverity {
    Error,
    Warning,
    Advisory,
}

impl DiagnosticSeverity {
    fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Advisory => "advisory",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub(crate) check: &'static str,
    pub(crate) severity: DiagnosticSeverity,
    pub(crate) message: String,
    pub(crate) remedy: String,
}

impl Diagnostic {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "check": self.check,
            "severity": self.severity.as_str(),
            "message": self.message,
            "remedy": self.remedy,
        })
    }
}

enum EdgeConfidenceFailure {
    NoStore,
    CorruptLease(String),
    SchemaMismatch(String),
    Unreadable(String),
    ReadFailed(String),
    NoGeneration,
}

impl EdgeConfidenceFailure {
    fn reason(&self) -> String {
        match self {
            Self::NoStore => "no devmap store at this path".to_string(),
            Self::CorruptLease(msg)
            | Self::SchemaMismatch(msg)
            | Self::Unreadable(msg)
            | Self::ReadFailed(msg) => msg.clone(),
            Self::NoGeneration => "the store holds no generation".to_string(),
        }
    }

    fn severity(&self) -> DiagnosticSeverity {
        match self {
            Self::NoStore => DiagnosticSeverity::Advisory,
            Self::NoGeneration => DiagnosticSeverity::Warning,
            Self::CorruptLease(_)
            | Self::SchemaMismatch(_)
            | Self::Unreadable(_)
            | Self::ReadFailed(_) => DiagnosticSeverity::Error,
        }
    }

    fn remedy(&self) -> &'static str {
        match self {
            Self::NoStore => "run `devmap build` in this repository to create an index",
            Self::CorruptLease(_) => {
                "run `devmap seed --stacked` or `devmap build --manifest` to repair the stacked worktree lease"
            }
            Self::SchemaMismatch(_) | Self::Unreadable(_) | Self::ReadFailed(_) => {
                "rebuild the index with `devmap build --full`"
            }
            Self::NoGeneration => "run `devmap build` to populate the store",
        }
    }
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    // Never creates a store. The probe is what a host runs *before* it
    // trusts this binary against a tree it may not own; creating one
    // here would turn "is this binary usable?" into a write.
    let (payload, diagnostics) =
        doctor_report(&cli.db(), &cli.root_hint(), cli.db.is_none(), args.strict)?;
    emit_json(cli, &payload)?;
    let has_error = diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Error);
    let has_warning = diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Warning);
    if has_error || (args.strict && has_warning) {
        crate::filelog::finish(1);
        std::process::exit(1);
    }
    Ok(())
}

/// Resolve the effective store path for read-only inspection, following a
/// stacked worktree's `stack_lease.json` when no direct store file exists and
/// the caller did not pin `--db`.
fn resolve_effective_db(
    db: &Path,
    root: &Path,
    allow_stacked_lease: bool,
) -> Result<Option<PathBuf>, String> {
    if db.is_file() {
        return Ok(Some(db.to_path_buf()));
    }
    if !allow_stacked_lease {
        return Ok(None);
    }
    let lease_path = devmap_extract::paths::stack_lease_path(root);
    if !lease_path.is_file() {
        return Ok(None);
    }
    let lease = devmap_query::stacked::StackLease::read_from(&lease_path).map_err(|err| {
        format!(
            "stacked worktree lease {} is corrupt or unreadable: {err}",
            lease_path.display()
        )
    })?;
    let base_sqlite = lease.base_sqlite_path();
    if !base_sqlite.is_file() {
        return Err(format!(
            "stacked worktree lease {} points to missing base snapshot {}",
            lease_path.display(),
            base_sqlite.display()
        ));
    }
    Ok(Some(base_sqlite))
}

/// The structured answer `devmap doctor` emits.
///
/// One owner for the fields a host needs to verify a binary against a store
/// without scraping `--version` prose: the schema on disk (if any), the schema
/// this binary speaks, the code-graph artifact schema, how many grammars are
/// linked into this build, the resolved store path, and every `devmap` found on
/// `PATH` plus common host MCP configs (with version), so binary skew is a
/// structured fact rather than a silent wrong hook.
fn doctor_report(
    db: &std::path::Path,
    root: &std::path::Path,
    allow_stacked_lease: bool,
    strict: bool,
) -> anyhow::Result<(serde_json::Value, Vec<Diagnostic>)> {
    let resolved_db = resolve_effective_db(db, root, allow_stacked_lease);
    let (schema_version, mismatches) = match &resolved_db {
        Ok(Some(effective_db)) => {
            let sv = Store::stored_schema_version(effective_db)?;
            let mm = doctor_edge_confidence_mismatches(effective_db, sv);
            (sv, mm)
        }
        Ok(None) => (None, Err(EdgeConfidenceFailure::NoStore)),
        Err(lease_err) => (
            None,
            Err(EdgeConfidenceFailure::CorruptLease(lease_err.clone())),
        ),
    };
    let state_dir = devmap_extract::paths::state_dir(root);
    // Read-only: this handler already refuses to create a store, on the
    // grounds that a usability probe must not write into a tree it may not
    // own. Leaving a memo behind would be the same write by another name.
    let mut digests = crate::digest_cache::BinaryDigests::open_read_only(Some(&state_dir));
    let binaries = inventory_devmap_binaries(&mut digests)?;
    let abs_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_root =
        crate::hook::canonicalize_existing(root).unwrap_or_else(|_| root.to_path_buf());

    let edge_warning = edge_confidence_warning(&mismatches);
    let skew = binaries_skew_warning(&binaries);
    let missing_bin = missing_binary_warning(&binaries);
    let host_cmd = host_command_defect_warning(&abs_root);
    let dup_mcp = duplicate_mcp_registration_warning();
    let stray_state = stray_state_warning();
    let skills_receipt = skills_receipt_warning(root);
    let p_issues = plugin_issues();
    let p_warning = (!p_issues.is_empty()).then(|| {
        p_issues
            .iter()
            .map(|i| i.message.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    });
    let p_cleanup = plugin_cleanup_note();
    let profile_hooks = profile_hooks_warning(&abs_root);
    let post_tool_matcher = post_tool_use_matcher_warning(&abs_root);
    let stale_server = stale_server_warning(root);
    let hooks_marker = crate::hook::marker_dir_refusal(&canon_root);
    let session_log = devmap_serve::session_log::live_log_cap_warning(db);
    let git = git_report(root);

    let mut diagnostics = Vec::new();
    match &mismatches {
        Ok(0) => {}
        Ok(_) => {
            if let Some(msg) = &edge_warning {
                diagnostics.push(Diagnostic {
                    check: "edge_confidence",
                    severity: DiagnosticSeverity::Error,
                    message: msg.clone(),
                    remedy: "rebuild the index with `devmap build --full`".to_string(),
                });
            }
        }
        Err(failure) => {
            if let Some(msg) = &edge_warning {
                diagnostics.push(Diagnostic {
                    check: "edge_confidence",
                    severity: failure.severity(),
                    message: msg.clone(),
                    remedy: failure.remedy().to_string(),
                });
            }
        }
    }
    if let Some(msg) = &skew {
        diagnostics.push(Diagnostic {
            check: "binary_skew",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "update or remove outdated `devmap` binaries so all hosts run the same version"
                .to_string(),
        });
    }
    if let Some(msg) = &missing_bin {
        diagnostics.push(Diagnostic {
            check: "missing_binary",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "reinstall `devmap` or remove stale host config entries pointing to missing binaries"
                .to_string(),
        });
    }
    if let Some(msg) = &host_cmd {
        diagnostics.push(Diagnostic {
            check: "host_command_defect",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "update host configs to invoke `devmap` by absolute path (re-run `devmap integrate`)"
                .to_string(),
        });
    }
    if let Some(msg) = &dup_mcp {
        diagnostics.push(Diagnostic {
            check: "duplicate_mcp_registration",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "remove duplicate global `devmap` MCP registrations so only one host config registers it"
                .to_string(),
        });
    }
    if let Some(msg) = &stray_state {
        diagnostics.push(Diagnostic {
            check: "stray_state",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy:
                "confirm the directory is not a repository and remove orphaned codeintel artifacts"
                    .to_string(),
        });
    }
    if let Some(msg) = &skills_receipt {
        diagnostics.push(Diagnostic {
            check: "skills_receipt",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "run `devmap skills install` to refresh installed skill files".to_string(),
        });
    }
    for issue in &p_issues {
        let (check, severity) = match issue.kind {
            PluginIssueKind::ClaudePlugin => ("plugin_health", DiagnosticSeverity::Error),
            PluginIssueKind::CodexTrust => ("codex_hooks_trust", DiagnosticSeverity::Warning),
        };
        diagnostics.push(Diagnostic {
            check,
            severity,
            message: issue.message.clone(),
            remedy: issue.remedy.to_string(),
        });
    }
    if let Some(msg) = &p_cleanup {
        diagnostics.push(Diagnostic {
            check: "plugin_cleanup",
            severity: DiagnosticSeverity::Advisory,
            message: msg.clone(),
            remedy: "remove unused plugin cache directories if no longer needed".to_string(),
        });
    }
    if let Some(msg) = &profile_hooks {
        diagnostics.push(Diagnostic {
            check: "profile_hooks",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "run `devmap integrate` or reinstall the DevMap plugin so SessionEnd hooks are active in this profile"
                .to_string(),
        });
    }
    if let Some(msg) = &post_tool_matcher {
        diagnostics.push(Diagnostic {
            check: "post_tool_use_matcher",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy:
                "update the PostToolUse hook matcher in host settings (re-run `devmap integrate`)"
                    .to_string(),
        });
    }
    if let Some(msg) = &stale_server {
        diagnostics.push(Diagnostic {
            check: "stale_server",
            severity: DiagnosticSeverity::Warning,
            message: msg.clone(),
            remedy: "restart the stale `devmap serve` / `devmap mcp` process".to_string(),
        });
    }
    if let Some(msg) = &hooks_marker {
        diagnostics.push(Diagnostic {
            check: "hooks_marker_dir",
            severity: DiagnosticSeverity::Error,
            message: msg.clone(),
            remedy: "replace the symlinked hooks directory with a real directory or remove it"
                .to_string(),
        });
    }
    if let Some(msg) = &session_log {
        diagnostics.push(Diagnostic {
            check: "session_log",
            severity: DiagnosticSeverity::Advisory,
            message: msg.clone(),
            remedy: "run `devmap session-report` to roll over the live session log".to_string(),
        });
    }
    if let Some(msg) = git.get("error").and_then(serde_json::Value::as_str) {
        diagnostics.push(Diagnostic {
            check: "git",
            severity: DiagnosticSeverity::Warning,
            message: msg.to_string(),
            remedy: "ensure `git` is installed and available on PATH outside the repository"
                .to_string(),
        });
    } else if let Some(msg) = git.get("warning").and_then(serde_json::Value::as_str) {
        diagnostics.push(Diagnostic {
            check: "git",
            severity: DiagnosticSeverity::Advisory,
            message: msg.to_string(),
            remedy: "upgrade git to 2.45.0 or later (or a maintenance release with the CVE-2024-32465 fix)"
                .to_string(),
        });
    }

    let mut report = serde_json::json!({
        // `null` when nothing was measured; the warning then says why.
        "edge_confidence_mismatches": mismatches.as_ref().ok(),
        "edge_confidence_warning": edge_warning,
        "schema_version": schema_version,
        "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
        "code_graph_schema_version": CODE_GRAPH_SCHEMA_VERSION,
        "linked_grammar_count": devmap_extract::linked_grammar_count(),
        "store_path": db.display().to_string(),
        "version": env!("CARGO_PKG_VERSION"),
        "build": build_identity_json(),
        "binaries": binaries,
        "binary_skew_warning": skew,
        "missing_binary_warning": missing_bin,
        "host_command_defect_warning": host_cmd,
        "duplicate_mcp_registration_warning": dup_mcp,
        "stray_state_warning": stray_state,
        "skills_receipt_warning": skills_receipt,
        "plugin_warning": p_warning,
        "plugin_cleanup_note": p_cleanup,
        "profile_hooks_warning": profile_hooks,
        "post_tool_use_matcher_warning": post_tool_matcher,
        "stale_server_warning": stale_server,
        "hooks_marker_dir_warning": hooks_marker,
        "session_log_warning": session_log,
        "mcp_registrations": mcp_registration_inventory(),
        "git": git,
    });
    extend_agent_tools(&mut report, root);
    if let Some(msg) = report
        .get("agent_tools_warning")
        .and_then(serde_json::Value::as_str)
    {
        diagnostics.push(Diagnostic {
            check: "agent_tools",
            severity: DiagnosticSeverity::Warning,
            message: msg.to_string(),
            remedy: format!(
                "append `{}` to each agent's `tools:` list, or add `disallowedTools: {}` if deliberate",
                agents::remedy_entries(),
                agents::remedy_entries()
            ),
        });
    }
    let has_error = diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Error);
    let has_warning = diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Warning);
    let ok = !has_error && (!strict || !has_warning);
    if let Some(fields) = report.as_object_mut() {
        let diag_json: Vec<serde_json::Value> =
            diagnostics.iter().map(Diagnostic::to_json).collect();
        fields.insert("ok".into(), serde_json::json!(ok));
        fields.insert("diagnostics".into(), serde_json::json!(diag_json));
    }
    Ok((report, diagnostics))
}

/// Whether the skill files `devmap skills install` wrote under `root` still
/// match the five skills this binary embeds (`skills install --check`, read
/// only). `None` when the repository has no `.devcouncil-skills.json` receipt,
/// since nothing was installed to disagree; only layouts whose directory exists
/// are compared, so a repository that installed one host's layout is not told
/// the others are missing. A check that could not run is a warning, never
/// silence: the receipt is per-workspace state and is not version-controlled.
fn skills_receipt_warning(root: &Path) -> Option<String> {
    if !root.join(".devcouncil-skills.json").is_file() {
        return None;
    }
    let destinations: Vec<&str> = crate::skills::DEFAULT_DESTINATIONS
        .iter()
        .copied()
        .filter(|dest| root.join(dest).is_dir())
        .collect();
    match crate::skills::install_devmap_skills(root, &destinations, false, true) {
        Ok(report) if report.check_ok => None,
        Ok(report) => Some(format!(
            "{} installed skill file(s) are missing or differ from the skills this devmap \
             embeds; run `devmap skills install` to refresh them",
            report.differing.len()
        )),
        Err(error) => Some(format!(
            "the skills receipt could not be checked against the installed skills: {error}"
        )),
    }
}

/// The git the kernels would run against `root`: where it was found, its
/// version, and whether it honours `GIT_NO_LAZY_FETCH`. A git that does not
/// honour it still reads ordinary clones, and refuses to read a partial
/// clone (ft-ff2153d9, D9), so the version is what explains such a refusal.
/// Asking `git version` runs nothing the repository names.
fn git_report(root: &Path) -> serde_json::Value {
    use devmap_extract::subprocess::{git_version, resolve_outside};
    let path_var = std::env::var_os("PATH");
    let unavailable = |path: Option<&Path>, error: String| {
        serde_json::json!({
            "path": path.map(|p| p.display().to_string()),
            "version": null,
            "raw_version": null,
            "honors_no_lazy_fetch": null,
            "warning": null,
            "error": error,
        })
    };
    let git = match resolve_outside(std::ffi::OsStr::new("git"), path_var.as_deref(), root) {
        Ok(git) => git,
        Err(failure) => return unavailable(None, failure.to_string()),
    };
    match git_version(&git) {
        Ok(Some(version)) => {
            let honours = version.honors_no_lazy_fetch();
            let warning = (!honours).then(|| {
                format!(
                    "git {version} does not honour GIT_NO_LAZY_FETCH: reads of a partial clone \
                     are refused rather than risk a lazy fetch. Upgrade to 2.45.0 or later, or to \
                     a maintenance release with the CVE-2024-32465 fix (2.39.4, 2.40.2, 2.41.1, \
                     2.42.2, 2.43.4, 2.44.1)"
                )
            });
            serde_json::json!({
                "path": git.path().display().to_string(),
                "version": version.to_string(),
                "raw_version": version.raw,
                "honors_no_lazy_fetch": honours,
                "warning": warning,
                "error": null,
            })
        }
        Ok(None) => unavailable(
            Some(git.path()),
            "git ran but reported no version this can read; reads of a partial clone are refused"
                .to_string(),
        ),
        Err(failure) => unavailable(Some(git.path()), failure.to_string()),
    }
}

/// Add `agent_tools_warning` and `agent_tool_gaps`: the Claude Code agent
/// definitions a session rooted at `root` loads whose tool grant leaves DevMap
/// out, so subagents of that type cannot call `devmap_*`. See [`agents`].
pub(crate) fn extend_agent_tools(value: &mut serde_json::Value, root: &Path) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // A relative root is invocation-relative; the warning names files by
    // absolute path so it points at them wherever it is read.
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let scan = agents::scan(&agents::agent_dirs(home.as_deref(), &root));
    let gaps: Vec<serde_json::Value> = scan
        .gaps
        .iter()
        .map(|gap| serde_json::json!({"path": gap.path, "reason": gap.reason}))
        .collect();
    if let Some(fields) = value.as_object_mut() {
        fields.insert(
            "agent_tools_warning".into(),
            serde_json::json!(agents::warning(&scan)),
        );
        fields.insert("agent_tool_gaps".into(), serde_json::json!(gaps));
    }
}

/// The edges check `doctor` lost when the Go `dcmap doctor` was retired:
/// stored edges whose confidence contradicts their recorded resolution kind.
///
/// Read through the same SQL owner `status` uses, on a read-only connection,
/// and only when the stored schema is the one this binary speaks — `Store::open`
/// migrates, and a probe must not rewrite a store it was only asked to judge.
/// `Err` carries why nothing was measured — no store, a schema this binary does
/// not read, no generation, or a read that failed — so the report can say so
/// instead of failing the whole diagnosis over one check.
fn doctor_edge_confidence_mismatches(
    db: &std::path::Path,
    schema_version: Option<i32>,
) -> Result<usize, EdgeConfidenceFailure> {
    match schema_version {
        None => return Err(EdgeConfidenceFailure::NoStore),
        Some(version) if version != devmap_store::CURRENT_SCHEMA_VERSION => {
            return Err(EdgeConfidenceFailure::SchemaMismatch(format!(
                "store schema is {version}, this binary reads {}",
                devmap_store::CURRENT_SCHEMA_VERSION
            )))
        }
        Some(_) => {}
    }
    let store = Store::open_read_only(db)
        .map_err(|error| EdgeConfidenceFailure::Unreadable(format!("store unreadable: {error}")))?;
    store
        .edge_confidence_mismatches()
        .map_err(|error| EdgeConfidenceFailure::ReadFailed(format!("edge read failed: {error}")))?
        .ok_or(EdgeConfidenceFailure::NoGeneration)
}

/// Zero is the only passing reading. A count above zero is a store whose
/// edges no longer agree with their own evidence, and an unmeasured count is
/// reported as unknown rather than allowed to pass as a clean one.
fn edge_confidence_warning(mismatches: &Result<usize, EdgeConfidenceFailure>) -> Option<String> {
    match mismatches {
        Ok(0) => None,
        Ok(count) => Some(format!(
            "{count} stored edge(s) carry a confidence that contradicts their recorded \
             resolution kind; rebuild with `devmap build --full`"
        )),
        Err(failure) => Some(format!(
            "edge confidence is unknown, not passed: {}",
            failure.reason()
        )),
    }
}
