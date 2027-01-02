use std::path::Path;

use devmap_query::CODE_GRAPH_SCHEMA_VERSION;
use devmap_store::Store;

use crate::agents;
use crate::cli::Cli;
use crate::installation::{
    binaries_skew_warning, build_identity_json, codex_trust_warning,
    duplicate_registration_message, host_command_defect_warning, host_mcp_binary_inventory,
    inventory_devmap_binaries, mcp_registration_inventory, missing_binary_warning,
    plugin_cleanup_note, plugin_warning, post_tool_use_matcher_warning, profile_hooks_warning,
    stale_server_warning, stray_state_warning, user_home_dir, user_prompt_submit_configured,
};
use crate::output::emit_json;

#[derive(clap::Args, Debug, Default)]
pub(crate) struct Args {
    /// Exit with status 1 if any warning field in the doctor report is non-null.
    #[arg(long)]
    pub fail_on_warnings: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    // Never creates a store. The probe is what a host runs *before* it
    // trusts this binary against a tree it may not own; creating one
    // here would turn "is this binary usable?" into a write.
    let payload = doctor_report(
        &cli.db(),
        &cli.root_hint(),
        cli.freshness_walk_disabled(),
        cli.cli_freshness_walk_budget(),
    )?;
    emit_json(cli, &payload)?;
    if args.fail_on_warnings && has_active_warnings(&payload) {
        crate::filelog::finish(1);
        std::process::exit(1);
    }
    Ok(())
}

/// Whether the doctor report carries any non-null `*_warning` field, a
/// non-null nested `git.warning`, a stale `freshness.repo_map`, or a non-null
/// `freshness.stacked_lane.error`. Housekeeping notes such as
/// `plugin_cleanup_note` are excluded.
fn has_active_warnings(report: &serde_json::Value) -> bool {
    let Some(fields) = report.as_object() else {
        return false;
    };
    if fields
        .iter()
        .any(|(key, value)| key.ends_with("_warning") && !value.is_null())
    {
        return true;
    }
    if fields
        .get("git")
        .and_then(|git| git.get("warning"))
        .is_some_and(|value| !value.is_null())
    {
        return true;
    }
    if let Some(freshness) = fields.get("freshness") {
        if freshness
            .get("repo_map")
            .and_then(|repo_map| repo_map.get("stale"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        if freshness
            .get("stacked_lane")
            .and_then(|stacked_lane| stacked_lane.get("error"))
            .is_some_and(|value| !value.is_null())
        {
            return true;
        }
    }
    false
}

/// Canonical typed diagnostic entry emitted under `diagnostics` in
/// `devmap doctor --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DoctorDiagnostic {
    code: String,
    severity: &'static str,
    category: &'static str,
    message: String,
    remedy: Option<&'static str>,
}

impl DoctorDiagnostic {
    fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("code".into(), serde_json::Value::String(self.code.clone()));
        obj.insert(
            "severity".into(),
            serde_json::Value::String(self.severity.into()),
        );
        obj.insert(
            "category".into(),
            serde_json::Value::String(self.category.into()),
        );
        obj.insert(
            "message".into(),
            serde_json::Value::String(self.message.clone()),
        );
        if let Some(remedy) = self.remedy {
            obj.insert("remedy".into(), serde_json::Value::String(remedy.into()));
        }
        serde_json::Value::Object(obj)
    }
}

struct WarningDiagnosticSpec {
    field: &'static str,
    code: &'static str,
    severity: &'static str,
    category: &'static str,
    remedy: Option<&'static str>,
}

/// Canonical metadata for all 21 top-level `*_warning` fields emitted by
/// `doctor_report` and `extend_agent_tools`.
const WARNING_DIAGNOSTIC_SPECS: &[WarningDiagnosticSpec] = &[
    WarningDiagnosticSpec {
        field: "edge_confidence_warning",
        code: "edge_confidence",
        severity: "warning",
        category: "store",
        remedy: Some("devmap build --full"),
    },
    WarningDiagnosticSpec {
        field: "store_index_warning",
        code: "store_index",
        severity: "error",
        category: "store",
        remedy: Some("devmap build"),
    },
    WarningDiagnosticSpec {
        field: "search_index_warning",
        code: "search_index",
        severity: "error",
        category: "store",
        remedy: Some("devmap repair --fts"),
    },
    WarningDiagnosticSpec {
        field: "binary_skew_warning",
        code: "binary_skew",
        severity: "warning",
        category: "host",
        remedy: Some("devmap integrate <host>"),
    },
    WarningDiagnosticSpec {
        field: "missing_binary_warning",
        code: "missing_binary",
        severity: "warning",
        category: "host",
        remedy: Some("devmap integrate <host>"),
    },
    WarningDiagnosticSpec {
        field: "host_command_defect_warning",
        code: "host_command_defect",
        severity: "warning",
        category: "host",
        remedy: Some("devmap integrate <host>"),
    },
    WarningDiagnosticSpec {
        field: "duplicate_mcp_registration_warning",
        code: "duplicate_mcp_registration",
        severity: "error",
        category: "host",
        remedy: Some("devmap integrate claude --retire-duplicates"),
    },
    WarningDiagnosticSpec {
        field: "duplicate_skills_warning",
        code: "duplicate_skills",
        severity: "error",
        category: "skills",
        remedy: Some("devmap integrate claude --retire-duplicates"),
    },
    WarningDiagnosticSpec {
        field: "stray_state_warning",
        code: "stray_state",
        severity: "warning",
        category: "store",
        remedy: Some("Confirm the stray state directory is not a repository, then delete it"),
    },
    WarningDiagnosticSpec {
        field: "legacy_devmap_home_warning",
        code: "legacy_devmap_home",
        severity: "warning",
        category: "store",
        remedy: Some(
            "Run `devmap build` in each worktree to populate its scoped store, then move or \
             remove the legacy flat store under DEVMAP_HOME",
        ),
    },
    WarningDiagnosticSpec {
        field: "skills_receipt_warning",
        code: "skills_receipt",
        severity: "warning",
        category: "skills",
        remedy: Some("devmap skills install --refresh"),
    },
    WarningDiagnosticSpec {
        field: "plugin_warning",
        code: "plugin",
        severity: "warning",
        category: "host",
        remedy: Some("devmap integrate claude"),
    },
    WarningDiagnosticSpec {
        field: "codex_trust_warning",
        code: "codex_trust",
        severity: "warning",
        category: "hooks",
        remedy: Some("devmap integrate codex"),
    },
    WarningDiagnosticSpec {
        field: "profile_hooks_warning",
        code: "profile_hooks",
        severity: "warning",
        category: "hooks",
        remedy: Some("devmap integrate claude"),
    },
    WarningDiagnosticSpec {
        field: "post_tool_use_matcher_warning",
        code: "post_tool_use_matcher",
        severity: "warning",
        category: "hooks",
        remedy: Some("devmap integrate claude"),
    },
    WarningDiagnosticSpec {
        field: "stale_server_warning",
        code: "stale_server",
        severity: "warning",
        category: "host",
        remedy: Some("Restart stale hosts/daemons so they pick up the current binary"),
    },
    WarningDiagnosticSpec {
        field: "hooks_marker_dir_warning",
        code: "hooks_marker_dir",
        severity: "warning",
        category: "hooks",
        remedy: Some(
            "Make the hooks marker directory a real directory, not a symlink or path through one",
        ),
    },
    WarningDiagnosticSpec {
        field: "session_log_warning",
        code: "session_log",
        severity: "warning",
        category: "telemetry",
        remedy: Some("devmap session-report"),
    },
    WarningDiagnosticSpec {
        field: "session_telemetry_warning",
        code: "session_telemetry",
        severity: "warning",
        category: "telemetry",
        remedy: Some(
            "Verify Claude hooks (`devmap integrate claude`) and ensure agents use `devmap_*` MCP \
             tools or `devmap` CLI queries",
        ),
    },
    WarningDiagnosticSpec {
        field: "session_attribution_warning",
        code: "session_attribution",
        severity: "warning",
        category: "telemetry",
        remedy: Some(
            "Start a session from a host that exports CLAUDE_SESSION_ID (triggering MCP \
             initialize or SessionStart), or remove UserPromptSubmit on hosts without session \
             attribution",
        ),
    },
    WarningDiagnosticSpec {
        field: "agent_tools_warning",
        code: "agent_tools",
        severity: "warning",
        category: "agents",
        remedy: Some(
            "Append `mcp__plugin_devmap_devmap, mcp__devmap` to each flagged agent's `tools:` \
             line, or add `disallowedTools:` if deliberate",
        ),
    },
];

/// Build the canonical `diagnostics` array from the populated doctor report.
/// Covers all 20 top-level `*_warning` fields (plus any future `*_warning`
/// field), `git.warning`, `freshness.repo_map.stale`, and
/// `freshness.stacked_lane.error`, while excluding housekeeping notes such as
/// `plugin_cleanup_note`.
fn collect_diagnostics(report: &serde_json::Value) -> Vec<DoctorDiagnostic> {
    let Some(fields) = report.as_object() else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let mut seen_fields = std::collections::BTreeSet::new();

    for spec in WARNING_DIAGNOSTIC_SPECS {
        seen_fields.insert(spec.field);
        if let Some(message) = fields
            .get(spec.field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            diagnostics.push(DoctorDiagnostic {
                code: spec.code.to_string(),
                severity: spec.severity,
                category: spec.category,
                message: message.to_string(),
                remedy: spec.remedy,
            });
        }
    }

    // Forward-compatibility safety net: if a new `*_warning` key is added to
    // the report without updating WARNING_DIAGNOSTIC_SPECS, still emit it.
    let mut extra_keys: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|key| key.ends_with("_warning") && !seen_fields.contains(key))
        .collect();
    extra_keys.sort_unstable();
    for key in extra_keys {
        if let Some(message) = fields
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let code = key.strip_suffix("_warning").unwrap_or(key);
            diagnostics.push(DoctorDiagnostic {
                code: code.to_string(),
                severity: "warning",
                category: "general",
                message: message.to_string(),
                remedy: None,
            });
        }
    }

    if let Some(message) = fields
        .get("git")
        .and_then(|git| git.get("warning"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        diagnostics.push(DoctorDiagnostic {
            code: "git_version".to_string(),
            severity: "warning",
            category: "git",
            message: message.to_string(),
            remedy: None,
        });
    }

    if let Some(freshness) = fields.get("freshness") {
        if let Some(repo_map) = freshness.get("repo_map") {
            if repo_map
                .get("stale")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                let message = repo_map
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("repo_map.json is stale");
                diagnostics.push(DoctorDiagnostic {
                    code: "repo_map_stale".to_string(),
                    severity: "warning",
                    category: "freshness",
                    message: message.to_string(),
                    remedy: Some("devmap build"),
                });
            }
        }
        if let Some(message) = freshness
            .get("stacked_lane")
            .and_then(|stacked_lane| stacked_lane.get("error"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            diagnostics.push(DoctorDiagnostic {
                code: "stacked_lane_error".to_string(),
                severity: "warning",
                category: "freshness",
                message: message.to_string(),
                remedy: Some("devmap build"),
            });
        }
    }

    diagnostics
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
    freshness_walk_disabled: bool,
    freshness_walk_budget: std::time::Duration,
) -> anyhow::Result<serde_json::Value> {
    let schema_version = Store::stored_schema_version(db)?;
    let abs_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let state_dir = devmap_extract::paths::state_dir(root);
    // Read-only: this handler already refuses to create a store, on the
    // grounds that a usability probe must not write into a tree it may not
    // own. Leaving a memo behind would be the same write by another name.
    let mut digests = crate::digest_cache::BinaryDigests::open_read_only(Some(&state_dir));
    let binaries = inventory_devmap_binaries(&abs_root, &mut digests)?;
    let skew = binaries_skew_warning(&binaries);
    let mcp_registrations = mcp_registration_inventory(&abs_root);
    let duplicate_mcp = duplicate_registration_message(&mcp_registrations);
    let store_probe = probe_doctor_store(db, schema_version);
    let mismatches = probe_edge_confidence_mismatches(&store_probe);
    let (search_index_damaged, search_index_warning) = doctor_search_index_health(&store_probe);
    let (missing_indexes, store_index_warning) = doctor_store_index_health(&store_probe);
    let mut report = serde_json::json!({
        // `null` when nothing was measured; the warning then says why.
        "edge_confidence_mismatches": mismatches.as_ref().ok(),
        "edge_confidence_warning": edge_confidence_warning(&mismatches),
        "missing_indexes": missing_indexes,
        "store_index_warning": store_index_warning,
        "search_index_damaged": search_index_damaged,
        "search_index_warning": search_index_warning,
        "schema_version": schema_version,
        "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
        "min_reader_schema_version": devmap_store::schema::MIN_READER_SCHEMA_VERSION,
        "code_graph_schema_version": CODE_GRAPH_SCHEMA_VERSION,
        "csr_graph_version": devmap_store::csr::DC_GRAPH_VERSION,
        "extraction_schema_version": devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
        "resolution_reuse_epoch": devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH,
        "stack_lease_format": devmap_query::stacked::STACK_FORMAT_VERSION,
        "host_contract_version": devmap_query::contract::HOST_CONTRACT_VERSION,
        "linked_grammar_count": devmap_extract::linked_grammar_count(),
        "store_path": db.display().to_string(),
        "version": env!("CARGO_PKG_VERSION"),
        "build": build_identity_json(),
        "binaries": binaries,
        "binary_skew_warning": skew,
        "missing_binary_warning": missing_binary_warning(&binaries),
        "host_command_defect_warning": host_command_defect_warning(&abs_root),
        "duplicate_mcp_registration_warning": duplicate_mcp,
        "duplicate_skills_warning": duplicate_skills_warning(&abs_root),
        "stray_state_warning": stray_state_warning(),
        "skills_receipt_warning": skills_receipt_warning(root),
        "plugin_warning": plugin_warning(),
        "codex_trust_warning": codex_trust_warning(),
        "plugin_cleanup_note": plugin_cleanup_note(),
        "profile_hooks_warning": profile_hooks_warning(&abs_root),
        "post_tool_use_matcher_warning": post_tool_use_matcher_warning(&abs_root),
        "stale_server_warning": stale_server_warning(root),
        "hooks_marker_dir_warning": crate::hook::marker_dir_refusal(
            &crate::hook::canonicalize_existing(root).unwrap_or_else(|_| root.to_path_buf()),
        ),
        "session_log_warning": devmap_serve::session_log::live_log_cap_warning(db),
        "session_attribution_warning": session_attribution_warning(db, &abs_root),
        "session_telemetry_warning": crate::session::zero_query_sessions_warning(db),
        "mcp_registrations": mcp_registrations,
        "host_mcp_binaries": host_mcp_binary_inventory(&abs_root),
        "git": git_report(root),
        "freshness": doctor_freshness_report(
            db,
            root,
            freshness_walk_disabled,
            freshness_walk_budget,
        ),
    });
    if let Some(fields) = report.as_object_mut() {
        fields.insert(
            "legacy_devmap_home_warning".into(),
            serde_json::json!(devmap_extract::paths::legacy_flat_home_warning(&abs_root)),
        );
    }
    extend_agent_tools(&mut report, root);
    let diagnostics: Vec<serde_json::Value> = collect_diagnostics(&report)
        .into_iter()
        .map(|d| d.to_json())
        .collect();
    if let Some(fields) = report.as_object_mut() {
        fields.insert(
            "contract_package_version".into(),
            serde_json::json!(env!("DEVMAP_CONTRACT_PACKAGE_VERSION")),
        );
        fields.insert(
            "contract_manifest_digest".into(),
            serde_json::json!(env!("DEVMAP_CONTRACT_MANIFEST_DIGEST")),
        );
        fields.insert(
            "dc_store".into(),
            serde_json::json!(dc_store::SCHEMA_VERSION),
        );
        fields.insert(
            "workbench_schema".into(),
            serde_json::json!(dc_store::workbench::WORKBENCH_SCHEMA),
        );
        fields.insert("diagnostics".into(), serde_json::Value::Array(diagnostics));
    }
    Ok(report)
}

/// Warn when a DevMap `UserPromptSubmit` hook is configured on a store where
/// `attribution_seen` is false, which silently suppresses every zero-query
/// prompt nudge until attribution capability or an attributed query is
/// recorded. Read-only.
fn session_attribution_warning(db: &Path, cwd: &Path) -> Option<String> {
    session_attribution_warning_for(db, user_prompt_submit_configured(cwd))
}

fn session_attribution_warning_for(db: &Path, prompt_hook_configured: bool) -> Option<String> {
    if !prompt_hook_configured
        || !devmap_serve::session_log::has_store_anchor(db)
        || devmap_serve::session_log::attribution_seen(db)
    {
        return None;
    }
    Some(format!(
        "UserPromptSubmit hook is configured, but session attribution has never been seen beside \
         {} (`attribution_seen` is false), so zero-query prompt nudges are suppressed; start a \
         session from a host that exports {} (triggering MCP `initialize` or `SessionStart`) or \
         remove `UserPromptSubmit` on hosts without session attribution",
        db.display(),
        devmap_serve::session_log::HOST_SESSION_ENV,
    ))
}

/// Whether every skill file recorded in `.devcouncil-skills.json` under `root`
/// still matches its recorded SHA-256 digest and (for recorded DevMap skills)
/// the skill bodies this binary embeds. `None` when the repository has no
/// `.devcouncil-skills.json` receipt, since nothing was installed to disagree.
/// A check that could not run is a warning, never silence: the receipt is
/// per-workspace state and is not version-controlled.
fn skills_receipt_warning(root: &Path) -> Option<String> {
    match root.join(crate::skills::RECEIPT_REL).symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    match crate::skills::verify_receipt(root) {
        Ok(report) if report.check_ok => None,
        Ok(report) => {
            let devmap_count = report.devmap_differing.len();
            let other_count = report.other_differing.len();
            let total = devmap_count + other_count;
            let plugin_enabled = claude_plugin_provides_skills();
            match (devmap_count > 0, other_count > 0) {
                (true, false) => {
                    let remedy = devmap_skills_remedy(&report.devmap_differing, plugin_enabled);
                    Some(format!(
                        "{devmap_count} installed DevMap skill file(s) are missing or differ from \
                         the receipt or embedded skills; {remedy}"
                    ))
                }
                (false, true) => Some(format!(
                    "{other_count} installed DevCouncil skill file(s) are missing or differ from \
                     the skills receipt; run `devcouncil skills scaffold` to refresh them"
                )),
                (true, true) => {
                    let remedy = devmap_skills_remedy(&report.devmap_differing, plugin_enabled);
                    Some(format!(
                        "{total} installed skill file(s) ({devmap_count} DevMap, {other_count} \
                         DevCouncil) are missing or differ from the skills receipt; {remedy}, and \
                         run `devcouncil skills scaffold` to refresh DevCouncil skills"
                    ))
                }
                (false, false) => None,
            }
        }
        Err(error) => Some(format!(
            "the skills receipt could not be checked against the installed skills: {error}"
        )),
    }
}

fn claude_plugin_provides_skills() -> bool {
    let Some(home) = user_home_dir() else {
        return false;
    };
    let install = crate::claude::claude_plugin_install(&home);
    crate::integrate::claude_plugin_skills(&install).is_some()
}

fn receipt_skill_destination(relative: &str) -> Option<&str> {
    let prefix = relative.strip_suffix("/SKILL.md")?;
    let (dest, _) = prefix.rsplit_once('/')?;
    (!dest.is_empty()).then_some(dest)
}

fn devmap_skills_remedy(devmap_differing: &[String], claude_plugin_enabled: bool) -> String {
    let mut destinations = std::collections::BTreeSet::new();
    for rel in devmap_differing {
        if let Some(dest) = receipt_skill_destination(rel) {
            destinations.insert(dest);
        }
    }
    if claude_plugin_enabled {
        let non_claude: Vec<&str> = destinations
            .into_iter()
            .filter(|dest| *dest != ".claude/skills")
            .collect();
        if non_claude.is_empty() {
            "run `devmap integrate <host>` or `devmap skills install --refresh` (the enabled \
             Claude plugin already ships DevMap skills; pass explicit non-Claude `--destination` \
             flags to refresh other hosts)"
                .to_string()
        } else {
            let flags = non_claude
                .iter()
                .map(|dest| format!("--destination {dest}"))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "run `devmap integrate <host>`, `devmap skills install --refresh`, or `devmap \
                 skills install {flags}` to refresh non-Claude skills without duplicating the \
                 enabled Claude plugin"
            )
        }
    } else if !destinations.is_empty()
        && destinations
            .iter()
            .any(|dest| !crate::skills::DEFAULT_DESTINATIONS.contains(dest))
    {
        let flags = destinations
            .iter()
            .map(|dest| format!("--destination {dest}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!("run `devmap skills install {flags}` to refresh them")
    } else {
        "run `devmap skills install --refresh` to refresh them".to_string()
    }
}

/// Read-only check for `.claude/skills/<name>/SKILL.md` copies that duplicate
/// an enabled DevMap Claude plugin.
fn duplicate_skills_warning(root: &Path) -> Option<String> {
    let home = user_home_dir()?;
    let install = crate::claude::claude_plugin_install(&home);
    let plugin_skills = crate::integrate::claude_plugin_skills(&install)?;
    let duplicates: Vec<String> = crate::claude::PLUGIN_SKILLS
        .iter()
        .map(|(name, _)| {
            root.join(".claude")
                .join("skills")
                .join(name)
                .join("SKILL.md")
        })
        .filter(|path| path.symlink_metadata().is_ok())
        .map(|path| path.display().to_string())
        .collect();
    if duplicates.is_empty() {
        return None;
    }
    Some(format!(
        "{} project skill file(s) in .claude/skills/ duplicate the enabled Dev Map Claude \
         plugin's skills at {}: {}; run `devmap integrate claude --retire-duplicates` (or \
         `devcouncil integrate claude --apply --retire-duplicates`) to retire unmodified copies",
        duplicates.len(),
        plugin_skills.display(),
        duplicates.join(", ")
    ))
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
    let home = user_home_dir();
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

/// Result of probing an existing store read-only for `devmap doctor`: the
/// edges, index-integrity and full-text checks all run on this single open.
enum DoctorStoreProbe {
    /// No store exists at the path.
    Missing,
    /// Store exists at a different schema version; doctor never migrates.
    WrongSchema(i32),
    /// Store opened read-only (tolerating full-text index damage) without
    /// creating `-wal` or `-shm` sidecars on a checkpointed store.
    Opened(Box<Store>),
    /// Store exists at the current schema version but could not be opened.
    /// When the open was refused because declared indexes are missing, they
    /// are named so the report can say which.
    Unreadable {
        reason: String,
        missing_indexes: Option<Vec<String>>,
        store_index_warning: Option<String>,
    },
}

/// Probe the local store read-only, falling back to a stacked worktree's
/// `stack_lease.json` base snapshot when no local store exists.
///
/// Only opens when the stored schema is the one this binary speaks —
/// `Store::open` migrates, and a probe must not rewrite a store it was only
/// asked to judge.
fn probe_doctor_store(db: &std::path::Path, schema_version: Option<i32>) -> DoctorStoreProbe {
    match probe_doctor_store_at(db, schema_version) {
        DoctorStoreProbe::Missing => probe_stacked_lease_store(db),
        other => other,
    }
}

/// Probe a single store path read-only without consulting `stack_lease.json`.
fn probe_doctor_store_at(db: &std::path::Path, schema_version: Option<i32>) -> DoctorStoreProbe {
    match schema_version {
        None => DoctorStoreProbe::Missing,
        Some(version) if version != devmap_store::CURRENT_SCHEMA_VERSION => {
            DoctorStoreProbe::WrongSchema(version)
        }
        Some(_) => match Store::open_read_only_probe(
            db,
            devmap_store::ReaderMemory::CURRENT.tolerating_full_text_damage(),
        ) {
            Ok(store) => DoctorStoreProbe::Opened(Box::new(store)),
            Err(error) => {
                let missing = Store::missing_declared_indexes(&error).map(<[String]>::to_vec);
                let store_index_warning = missing.as_ref().map(|_| error.to_string());
                DoctorStoreProbe::Unreadable {
                    reason: format!("store unreadable: {error}"),
                    missing_indexes: missing,
                    store_index_warning,
                }
            }
        },
    }
}

/// Resolve a stacked worktree's `stack_lease.json` next to `db` and probe its
/// leased `base.sqlite` snapshot read-only.
fn probe_stacked_lease_store(db: &std::path::Path) -> DoctorStoreProbe {
    let lease_path = db.parent().map(|dir| dir.join("stack_lease.json"));
    match lease_path {
        Some(path) if path.is_file() => {
            let lease = match devmap_query::stacked::StackLease::read_from(&path) {
                Ok(lease) => lease,
                Err(error) => {
                    return DoctorStoreProbe::Unreadable {
                        reason: format!("stacked worktree lease is corrupt or unreadable: {error}"),
                        missing_indexes: None,
                        store_index_warning: None,
                    };
                }
            };
            let base_sqlite = lease.base_sqlite_path();
            if !base_sqlite.is_file() {
                return DoctorStoreProbe::Unreadable {
                    reason: format!(
                        "stacked worktree lease points to missing base snapshot {}",
                        base_sqlite.display()
                    ),
                    missing_indexes: None,
                    store_index_warning: None,
                };
            }
            let base_schema = match Store::stored_schema_version(&base_sqlite) {
                Ok(schema) => schema,
                Err(error) => {
                    return DoctorStoreProbe::Unreadable {
                        reason: format!("stacked base store unreadable: {error}"),
                        missing_indexes: None,
                        store_index_warning: None,
                    };
                }
            };
            probe_doctor_store_at(&base_sqlite, base_schema)
        }
        _ => DoctorStoreProbe::Missing,
    }
}

/// Declared indexes missing from the store: `(missing_indexes,
/// store_index_warning)`. `None` when nothing was checked (no store, a schema
/// this binary does not read, or an open that failed for another reason).
fn doctor_store_index_health(probe: &DoctorStoreProbe) -> (Option<Vec<String>>, Option<String>) {
    match probe {
        DoctorStoreProbe::Missing | DoctorStoreProbe::WrongSchema(_) => (None, None),
        DoctorStoreProbe::Opened(_) => (Some(Vec::new()), None),
        DoctorStoreProbe::Unreadable {
            missing_indexes,
            store_index_warning,
            ..
        } => (missing_indexes.clone(), store_index_warning.clone()),
    }
}

/// The edges check `doctor` lost when the Go `dcmap doctor` was retired:
/// stored edges whose confidence contradicts their recorded resolution kind.
///
/// Read through the same SQL owner `status` uses, on a read-only connection
/// that tolerates full-text index damage so `nodes_fts_config` corruption does
/// not mask edge confidence health, and only when the stored schema is the one
/// this binary speaks — `Store::open` migrates, and a probe must not rewrite a
/// store it was only asked to judge. A stacked worktree with no store of its
/// own is judged through its lease's base snapshot (resolved once during
/// [`probe_doctor_store`]). `Err` carries why edge confidence was not measured
/// — no store, a schema this binary does not read, no generation, or a read
/// that failed — so the report can say so instead of failing the whole
/// diagnosis over one check.
fn probe_edge_confidence_mismatches(probe: &DoctorStoreProbe) -> Result<usize, String> {
    match probe {
        DoctorStoreProbe::Missing => Err("no devmap store at this path".to_string()),
        DoctorStoreProbe::WrongSchema(version) => Err(format!(
            "store schema is {version}, this binary reads {}",
            devmap_store::CURRENT_SCHEMA_VERSION
        )),
        DoctorStoreProbe::Unreadable { reason, .. } => Err(reason.clone()),
        DoctorStoreProbe::Opened(store) => store
            .edge_confidence_mismatches()
            .map_err(|error| format!("edge read failed: {error}"))?
            .ok_or_else(|| "the store holds no generation".to_string()),
    }
}

/// Search index (`nodes_fts`) health reported by `devmap doctor`.
///
/// Returns `(search_index_damaged, search_index_warning)`:
/// - Missing or wrong-schema store: `(None, None)` — nothing was checked.
/// - Unreadable current-schema store due to missing declared B-tree indexes:
///   `(None, None)` — reported only under `store_index_warning`, never
///   mislabeled as search index damage.
/// - Unreadable current-schema store for any other reason:
///   `(None, Some(reason))`.
/// - Opened store: runs deep FTS5 integrity verification (and honors any
///   damage already detected at open such as `nodes_fts_config` corruption).
fn doctor_search_index_health(probe: &DoctorStoreProbe) -> (Option<bool>, Option<String>) {
    match probe {
        DoctorStoreProbe::Missing | DoctorStoreProbe::WrongSchema(_) => (None, None),
        DoctorStoreProbe::Unreadable {
            missing_indexes: Some(_),
            ..
        } => (None, None),
        DoctorStoreProbe::Unreadable { reason, .. } => (None, Some(reason.clone())),
        DoctorStoreProbe::Opened(store) => {
            if let Some(damage) = store.full_text_damage() {
                return (Some(true), Some(damage.to_string()));
            }
            match store.search_index_damage() {
                Ok(Some(reason)) => (Some(true), Some(reason)),
                Ok(None) => (Some(false), None),
                Err(error) if Store::sqlite_error_is_corrupt(&error) => (
                    Some(true),
                    Some(format!("full-text index check failed: {error}")),
                ),
                Err(error) => (
                    None,
                    Some(format!("full-text index check could not run: {error}")),
                ),
            }
        }
    }
}

/// Zero is the only passing reading. A count above zero is a store whose
/// edges no longer agree with their own evidence, and an unmeasured count is
/// reported as unknown rather than allowed to pass as a clean one.
fn edge_confidence_warning(mismatches: &Result<usize, String>) -> Option<String> {
    match mismatches {
        Ok(0) => None,
        Ok(count) => Some(format!(
            "{count} stored edge(s) carry a confidence that contradicts their recorded \
             resolution kind; rebuild with `devmap build --full`"
        )),
        Err(reason) => Some(format!("edge confidence is unknown, not passed: {reason}")),
    }
}

/// Read-only freshness diagnostics for `devmap doctor`:
/// - whether `repo_map.json` stamps match the live tree (`persist_cache = false`),
/// - whether `cache/content_hashes.json` is present on disk, and
/// - stacked-lane `source_freshness` status when the worktree uses a lease.
fn doctor_freshness_report(
    db: &Path,
    root: &Path,
    freshness_walk_disabled: bool,
    freshness_walk_budget: std::time::Duration,
) -> serde_json::Value {
    let cache_path = devmap_extract::paths::content_cache_path(root);
    let content_cache = serde_json::json!({
        "path": cache_path.display().to_string(),
        "present": cache_path.is_file(),
    });
    let repo_map = doctor_repo_map_freshness(root);
    let stacked_lane =
        doctor_stacked_lane_freshness(db, root, freshness_walk_disabled, freshness_walk_budget);

    serde_json::json!({
        "repo_map": repo_map,
        "content_cache": content_cache,
        "stacked_lane": stacked_lane,
    })
}

fn doctor_repo_map_freshness(root: &Path) -> serde_json::Value {
    use devmap_query::freshness::{self, InventoryLimits, InventorySource};

    let map_path = devmap_extract::paths::repo_map_path(root);
    if !map_path.is_file() {
        return serde_json::json!({
            "path": map_path.display().to_string(),
            "present": false,
            "stamp_match": null,
            "stale": null,
            "reason": "repo_map.json not found",
            "stored": null,
            "actual": null,
        });
    }

    let parsed: serde_json::Value = match std::fs::read_to_string(&map_path)
        .map_err(|err| err.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|err| err.to_string()))
    {
        Ok(value) => value,
        Err(err) => {
            return serde_json::json!({
                "path": map_path.display().to_string(),
                "present": true,
                "stamp_match": null,
                "stale": null,
                "reason": format!("repo_map.json unreadable: {err}"),
                "stored": null,
                "actual": null,
            });
        }
    };

    let stamp_str = |key: &str| {
        parsed
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let stored_head = stamp_str("generated_head");
    let stored_indexed_hash = stamp_str("indexed_hash");
    let stored_content_fingerprint = stamp_str("content_fingerprint");
    let stored = serde_json::json!({
        "generated_head": stored_head,
        "indexed_hash": stored_indexed_hash,
        "content_fingerprint": stored_content_fingerprint,
    });

    if stored_head.is_none()
        && stored_indexed_hash.is_none()
        && stored_content_fingerprint.is_none()
    {
        return serde_json::json!({
            "path": map_path.display().to_string(),
            "present": true,
            "stamp_match": null,
            "stale": null,
            "reason": "repo_map.json carries no freshness stamps",
            "stored": stored,
            "actual": null,
        });
    }

    let listing = freshness::inventory(root, InventoryLimits::default());
    match &listing.source {
        InventorySource::Unavailable(reason) => serde_json::json!({
            "path": map_path.display().to_string(),
            "present": true,
            "stamp_match": false,
            "stale": true,
            "reason": format!("git file inventory unavailable: {reason}"),
            "stored": stored,
            "actual": null,
        }),
        InventorySource::Git => {
            let actual_head = Some(freshness::git_head(root)).filter(|head| !head.is_empty());
            let actual_indexed_hash = Some(freshness::files_fingerprint(&listing.files));
            if let Some(total) = listing.capped_from {
                return serde_json::json!({
                    "path": map_path.display().to_string(),
                    "present": true,
                    "stamp_match": false,
                    "stale": true,
                    "reason": format!(
                        "inventory capped at {} of {total} files; a partial fingerprint is never fresh",
                        listing.files.len()
                    ),
                    "stored": stored,
                    "actual": {
                        "generated_head": actual_head,
                        "indexed_hash": actual_indexed_hash,
                        "content_fingerprint": null,
                    },
                });
            }

            let mut mismatched = Vec::new();
            if let Some(expected) = stored_head.as_deref() {
                if actual_head.as_deref() != Some(expected) {
                    mismatched.push("head");
                }
            }
            if let Some(expected) = stored_indexed_hash.as_deref() {
                if actual_indexed_hash.as_deref() != Some(expected) {
                    mismatched.push("inventory");
                }
            }
            let actual_content_fingerprint =
                if mismatched.is_empty() && stored_content_fingerprint.is_some() {
                    // Strictly read-only: never write cache/content_hashes.json.
                    Some(freshness::content_fingerprint(root, &listing.files, false))
                } else {
                    None
                };
            if let (Some(expected), Some(actual)) = (
                stored_content_fingerprint.as_deref(),
                actual_content_fingerprint.as_deref(),
            ) {
                if expected != actual {
                    mismatched.push("content");
                }
            }

            let stamp_match = mismatched.is_empty();
            let reason = if stamp_match {
                None
            } else {
                Some(format!(
                    "{} changed since repo_map.json was written",
                    mismatched.join(", ")
                ))
            };
            serde_json::json!({
                "path": map_path.display().to_string(),
                "present": true,
                "stamp_match": stamp_match,
                "stale": !stamp_match,
                "reason": reason,
                "stored": stored,
                "actual": {
                    "generated_head": actual_head,
                    "indexed_hash": actual_indexed_hash,
                    "content_fingerprint": actual_content_fingerprint,
                },
            })
        }
    }
}

fn doctor_stacked_lane_freshness(
    db: &Path,
    root: &Path,
    freshness_walk_disabled: bool,
    freshness_walk_budget: std::time::Duration,
) -> serde_json::Value {
    if db.is_file() {
        return serde_json::json!({
            "leased": false,
            "has_delta_changes": false,
            "source_freshness": null,
            "error": null,
        });
    }
    match devmap_query::StackedStore::open_if_leased(root) {
        Ok(Some(stacked)) => {
            if !freshness_walk_disabled {
                stacked
                    .base_store()
                    .enable_lazy_source_verification_with_budget(freshness_walk_budget);
            }
            let has_delta_changes = stacked.has_delta_changes();
            let source_freshness = if has_delta_changes {
                stacked.delta_source_freshness()
            } else {
                devmap_query::SourceFreshness::from_store(
                    stacked.base_store().query_source_freshness(),
                )
            };
            serde_json::json!({
                "leased": true,
                "has_delta_changes": has_delta_changes,
                "source_freshness": source_freshness,
                "error": null,
            })
        }
        Ok(None) => serde_json::json!({
            "leased": false,
            "has_delta_changes": false,
            "source_freshness": null,
            "error": null,
        }),
        Err(err) => serde_json::json!({
            "leased": false,
            "has_delta_changes": false,
            "source_freshness": null,
            "error": err.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_active_warnings_detects_any_warning_and_ignores_cleanup_notes() {
        let clean = serde_json::json!({
            "edge_confidence_warning": null,
            "plugin_warning": null,
            "codex_trust_warning": null,
            "plugin_cleanup_note": "leftover cache version 0.0.1; safe to delete",
            "git": { "warning": null, "error": null },
        });
        assert!(!has_active_warnings(&clean));

        let with_codex = serde_json::json!({
            "edge_confidence_warning": null,
            "plugin_warning": null,
            "codex_trust_warning": "Codex hooks.trust names missing /tmp/hooks.json: stale trust record",
            "git": { "warning": null, "error": null },
        });
        assert!(has_active_warnings(&with_codex));

        let with_git_warning = serde_json::json!({
            "edge_confidence_warning": null,
            "git": { "warning": "git too old", "error": null },
        });
        assert!(has_active_warnings(&with_git_warning));

        let with_clean_freshness = serde_json::json!({
            "edge_confidence_warning": null,
            "plugin_cleanup_note": "leftover cache version 0.0.1; safe to delete",
            "git": { "warning": null, "error": null },
            "freshness": {
                "repo_map": { "stale": false, "reason": null },
                "stacked_lane": { "error": null },
            },
        });
        assert!(!has_active_warnings(&with_clean_freshness));

        let with_stale_repo_map = serde_json::json!({
            "edge_confidence_warning": null,
            "git": { "warning": null, "error": null },
            "freshness": {
                "repo_map": { "stale": true, "reason": "head changed since repo_map.json was written" },
                "stacked_lane": { "error": null },
            },
        });
        assert!(has_active_warnings(&with_stale_repo_map));

        let with_stacked_lane_error = serde_json::json!({
            "edge_confidence_warning": null,
            "git": { "warning": null, "error": null },
            "freshness": {
                "repo_map": { "stale": null, "reason": "repo_map.json not found" },
                "stacked_lane": { "error": "stacked worktree lease is corrupt" },
            },
        });
        assert!(has_active_warnings(&with_stacked_lane_error));
    }

    #[test]
    fn doctor_search_index_health_leaves_missing_declared_indexes_out_of_search_warning() {
        let missing_idx_probe = DoctorStoreProbe::Unreadable {
            reason: "store unreadable: missing declared indexes".to_string(),
            missing_indexes: Some(vec!["idx_unresolved_rows_callee".to_string()]),
            store_index_warning: Some(
                "missing declared index idx_unresolved_rows_callee".to_string(),
            ),
        };
        assert_eq!(doctor_search_index_health(&missing_idx_probe), (None, None));
        assert_eq!(
            doctor_store_index_health(&missing_idx_probe),
            (
                Some(vec!["idx_unresolved_rows_callee".to_string()]),
                Some("missing declared index idx_unresolved_rows_callee".to_string()),
            )
        );

        let generic_unreadable = DoctorStoreProbe::Unreadable {
            reason: "store unreadable: disk I/O error".to_string(),
            missing_indexes: None,
            store_index_warning: None,
        };
        assert_eq!(
            doctor_search_index_health(&generic_unreadable),
            (None, Some("store unreadable: disk I/O error".to_string()))
        );
    }

    #[test]
    fn collect_diagnostics_covers_all_warning_specs_git_and_freshness() {
        let mut obj = serde_json::Map::new();
        for spec in WARNING_DIAGNOSTIC_SPECS {
            obj.insert(
                spec.field.to_string(),
                serde_json::Value::String(format!("msg for {}", spec.code)),
            );
        }
        obj.insert(
            "plugin_cleanup_note".to_string(),
            serde_json::Value::String("housekeeping note".to_string()),
        );
        obj.insert(
            "git".to_string(),
            serde_json::json!({ "warning": "git too old", "error": null }),
        );
        obj.insert(
            "freshness".to_string(),
            serde_json::json!({
                "repo_map": { "stale": true, "reason": "head changed since repo_map.json was written" },
                "stacked_lane": { "error": "lease missing base snapshot" },
            }),
        );

        let diags = collect_diagnostics(&serde_json::Value::Object(obj));
        assert_eq!(
            diags.len(),
            WARNING_DIAGNOSTIC_SPECS.len() + 3,
            "expected all 20 warning specs + git + repo_map_stale + stacked_lane_error"
        );
        for spec in WARNING_DIAGNOSTIC_SPECS {
            let found = diags
                .iter()
                .find(|d| d.code == spec.code)
                .unwrap_or_else(|| panic!("missing diagnostic for {}", spec.field));
            assert_eq!(found.severity, spec.severity);
            assert_eq!(found.category, spec.category);
            assert_eq!(found.message, format!("msg for {}", spec.code));
            assert_eq!(found.remedy, spec.remedy);
        }
        assert!(diags
            .iter()
            .any(|d| d.code == "git_version" && d.message == "git too old"));
        assert!(diags.iter().any(|d| d.code == "repo_map_stale"
            && d.message == "head changed since repo_map.json was written"
            && d.remedy == Some("devmap build")));
        assert!(diags.iter().any(|d| d.code == "stacked_lane_error"
            && d.message == "lease missing base snapshot"
            && d.remedy == Some("devmap build")));
        assert!(
            !diags
                .iter()
                .any(|d| d.message.contains("housekeeping note")),
            "plugin_cleanup_note must not be emitted in diagnostics"
        );
    }

    #[test]
    fn every_warning_key_emitted_by_doctor_report_has_a_canonical_spec() {
        let root =
            std::env::temp_dir().join(format!("devmap-doctor-spec-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = devmap_extract::paths::store_path(&root);
        let report = doctor_report(&db, &root, true, std::time::Duration::from_millis(50))
            .expect("doctor_report succeeds");
        let _ = std::fs::remove_dir_all(&root);

        let fields = report.as_object().expect("report is an object");
        assert!(
            fields
                .get("diagnostics")
                .and_then(serde_json::Value::as_array)
                .is_some(),
            "doctor_report must emit a diagnostics array"
        );
        let spec_fields: std::collections::BTreeSet<&str> =
            WARNING_DIAGNOSTIC_SPECS.iter().map(|s| s.field).collect();
        let report_warning_fields: std::collections::BTreeSet<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|k| k.ends_with("_warning"))
            .collect();
        assert_eq!(
            report_warning_fields, spec_fields,
            "every *_warning key emitted by doctor_report must have a WARNING_DIAGNOSTIC_SPECS entry"
        );
    }

    #[test]
    fn session_attribution_warning_detects_deadlock_and_clears_after_capability() {
        let dir =
            std::env::temp_dir().join(format!("devmap-doctor-attr-warning-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let codeintel = dir.join("codeintel");
        std::fs::create_dir_all(&codeintel).unwrap();
        let db = codeintel.join("devmap.sqlite");

        // No store anchor yet -> no warning.
        assert!(session_attribution_warning_for(&db, true).is_none());

        // Store exists, UserPromptSubmit not configured -> no warning.
        std::fs::write(&db, b"").unwrap();
        assert!(session_attribution_warning_for(&db, false).is_none());

        // Store exists, UserPromptSubmit configured, attribution_seen == false -> warns.
        let warning = session_attribution_warning_for(&db, true)
            .expect("expected attribution deadlock warning");
        assert!(warning.contains("UserPromptSubmit"), "{warning}");
        assert!(warning.contains("attribution_seen"), "{warning}");
        assert!(
            !devmap_serve::session_log::sessions_dir(&db).exists(),
            "doctor attribution check must remain read-only"
        );

        // Recording attribution capability clears the warning.
        assert!(devmap_serve::session_log::record_attribution_capability(&db).unwrap());
        assert!(session_attribution_warning_for(&db, true).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_prompt_submit_configured_in_detects_project_settings_and_plugin_hooks() {
        let dir =
            std::env::temp_dir().join(format!("devmap-doctor-ups-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let settings = dir.join("settings.json");
        let plugin = dir.join("hooks.json");

        assert!(!crate::installation::user_prompt_submit_configured_in(
            std::slice::from_ref(&settings),
            std::slice::from_ref(&plugin),
        ));

        // Non-devmap UserPromptSubmit in settings.json does not match.
        std::fs::write(
            &settings,
            r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#,
        )
        .unwrap();
        assert!(!crate::installation::user_prompt_submit_configured_in(
            std::slice::from_ref(&settings),
            &[],
        ));

        // DevMap UserPromptSubmit in settings.json matches.
        std::fs::write(
            &settings,
            r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"'/usr/local/bin/devmap' hook user-prompt-submit"}]}]}}"#,
        )
        .unwrap();
        assert!(crate::installation::user_prompt_submit_configured_in(
            std::slice::from_ref(&settings),
            &[],
        ));

        // Enabled DevMap plugin hooks.json with UserPromptSubmit matches.
        std::fs::write(&plugin, r#"{"hooks":{"UserPromptSubmit":[]}}"#).unwrap();
        assert!(crate::installation::user_prompt_submit_configured_in(
            &[],
            std::slice::from_ref(&plugin),
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_reports_embedded_contract_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-doctor-contract-meta-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("missing.sqlite");

        let report = doctor_report(&db, &dir, true, std::time::Duration::from_secs(1)).unwrap();
        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/shared-contracts/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();

        assert_eq!(
            report["contract_package_version"].as_str(),
            manifest["version"].as_str(),
            "doctor contract_package_version must match shared contracts manifest"
        );
        assert_eq!(
            report["contract_manifest_digest"].as_str(),
            manifest["digest"].as_str(),
            "doctor contract_manifest_digest must match shared contracts manifest"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_report_emits_full_format_and_reuse_schema_fields() {
        let dir =
            std::env::temp_dir().join(format!("devmap-doctor-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join(".devcouncil/codeintel/devmap.sqlite");

        let report = doctor_report(&db, &dir, true, std::time::Duration::from_millis(50))
            .expect("doctor_report must succeed without an on-disk store");

        assert_eq!(
            report["expected_schema_version"],
            serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION)
        );
        assert_eq!(
            report["min_reader_schema_version"],
            serde_json::json!(devmap_store::schema::MIN_READER_SCHEMA_VERSION)
        );
        assert_eq!(
            report["code_graph_schema_version"],
            serde_json::json!(CODE_GRAPH_SCHEMA_VERSION)
        );
        assert_eq!(
            report["csr_graph_version"],
            serde_json::json!(devmap_store::csr::DC_GRAPH_VERSION)
        );
        assert_eq!(
            report["extraction_schema_version"],
            serde_json::json!(devmap_extract::cache::EXTRACTION_SCHEMA_VERSION)
        );
        assert_eq!(
            report["resolution_reuse_epoch"],
            serde_json::json!(devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            report["stack_lease_format"],
            serde_json::json!(devmap_query::stacked::STACK_FORMAT_VERSION)
        );
        assert_eq!(
            report["host_contract_version"],
            serde_json::json!(devmap_query::contract::HOST_CONTRACT_VERSION)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assert_devmap_command_parses(cmd: &str, context: &str) {
        use clap::Parser;

        if cmd.contains("<host>") {
            for host in crate::integrate::Host::all() {
                let concrete = cmd.replace("<host>", host.as_str());
                let argv: Vec<&str> = concrete.split_whitespace().collect();
                assert!(
                    Cli::try_parse_from(&argv).is_ok(),
                    "{context}: command `{concrete}` failed to parse: {:?}",
                    Cli::try_parse_from(&argv).err()
                );
            }
        } else {
            let argv: Vec<&str> = cmd.split_whitespace().collect();
            assert!(
                Cli::try_parse_from(&argv).is_ok(),
                "{context}: command `{cmd}` failed to parse: {:?}",
                Cli::try_parse_from(&argv).err()
            );
        }
    }

    fn backtick_devmap_commands(text: &str) -> Vec<&str> {
        let mut cmds = Vec::new();
        let mut rest = text;
        while let Some((_, after_open)) = rest.split_once('`') {
            let Some((inside, after_close)) = after_open.split_once('`') else {
                break;
            };
            if inside.starts_with("devmap ") {
                cmds.push(inside);
            }
            rest = after_close;
        }
        cmds
    }

    #[test]
    fn warning_diagnostic_specs_have_valid_actionable_remedies() {
        for spec in WARNING_DIAGNOSTIC_SPECS {
            let remedy = spec
                .remedy
                .unwrap_or_else(|| panic!("spec `{}` is missing a remedy", spec.code));
            assert!(
                !remedy.trim().is_empty(),
                "spec `{}` has an empty remedy",
                spec.code
            );
            assert!(
                !remedy.to_ascii_lowercase().contains("devcouncil"),
                "spec `{}` remedy must not invoke devcouncil: {remedy}",
                spec.code
            );
            assert!(
                remedy != "devmap integrate" && !remedy.contains("`devmap integrate`"),
                "spec `{}` remedy must not emit bare `devmap integrate`: {remedy}",
                spec.code
            );
            assert!(
                remedy != "devmap skills install" && !remedy.contains("`devmap skills install`"),
                "spec `{}` remedy must not emit bare `devmap skills install`: {remedy}",
                spec.code
            );
            if remedy.starts_with("devmap ") {
                assert_devmap_command_parses(remedy, spec.code);
            }
            for cmd in backtick_devmap_commands(remedy) {
                assert_devmap_command_parses(cmd, spec.code);
            }
        }
    }

    #[test]
    fn devmap_skills_remedy_never_emits_bare_integrate_or_bare_skills_install() {
        let cases: &[(&str, &[&str], bool)] = &[
            (
                "claude_only_with_plugin",
                &[".claude/skills/devmap/SKILL.md"],
                true,
            ),
            (
                "non_claude_with_plugin",
                &[
                    ".claude/skills/devmap/SKILL.md",
                    ".cursor/skills/devmap/SKILL.md",
                ],
                true,
            ),
            (
                "custom_dest_without_plugin",
                &["custom/skills/devmap/SKILL.md"],
                false,
            ),
            (
                "default_cursor_without_plugin",
                &[".cursor/skills/devmap/SKILL.md"],
                false,
            ),
            (
                "default_opencode_without_plugin",
                &[".opencode/skills/devmap/SKILL.md"],
                false,
            ),
        ];
        for (name, paths, plugin_enabled) in cases {
            let owned: Vec<String> = paths.iter().map(|s| (*s).to_string()).collect();
            let remedy = devmap_skills_remedy(&owned, *plugin_enabled);
            assert!(
                !remedy.contains("`devmap integrate`"),
                "{name}: remedy emitted bare `devmap integrate`: {remedy}"
            );
            assert!(
                !remedy.contains("`devmap skills install`"),
                "{name}: remedy emitted bare `devmap skills install`: {remedy}"
            );
            let cmds = backtick_devmap_commands(&remedy);
            assert!(
                !cmds.is_empty(),
                "{name}: remedy should include at least one devmap command: {remedy}"
            );
            for cmd in cmds {
                assert_devmap_command_parses(cmd, name);
            }
        }
    }
}
