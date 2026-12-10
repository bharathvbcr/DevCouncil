//! Auditable, reversible migration from project/user-scope Claude Code wiring
//! to the enabled Dev Map Claude plugin.
//!
//! Snapshots every file it will modify or remove into
//! `.devcouncil/backups/claude-plugin-migration-<timestamp>/` (with no-follow
//! symlink checks and atomic writes) before retiring owned duplicate MCP
//! registrations and receipt-verified `.claude/skills/` copies.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Value};

use crate::claude::{self, MCP_SERVER_NAME, PLUGIN_SKILLS};
use crate::integrate;
use crate::skills;

#[derive(Debug, Clone)]
pub struct RetiredMcpEntry {
    pub path: String,
    pub scope: String,
    pub reason: String,
    pub removed: bool,
}

#[derive(Debug, Clone)]
pub struct RetiredSkillFile {
    pub path: String,
    pub skill: String,
    pub removed: bool,
}

#[derive(Debug, Clone)]
pub struct ManualFollowup {
    pub path: String,
    pub kind: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct ClaudePluginMigrationReport {
    pub mode: String,
    pub project_root: String,
    pub plugin_mcp: String,
    pub plugin_skills: Option<String>,
    pub backup_dir: Option<String>,
    pub backups: BTreeMap<String, String>,
    pub retired_mcp: Vec<RetiredMcpEntry>,
    pub retired_skills: Vec<RetiredSkillFile>,
    pub receipt_updated: bool,
    pub manual_followups: Vec<ManualFollowup>,
    pub ok: bool,
}

impl ClaudePluginMigrationReport {
    pub fn to_json(&self) -> Value {
        let retired_mcp: Vec<Value> = self
            .retired_mcp
            .iter()
            .map(|e| {
                json!({
                    "path": e.path,
                    "scope": e.scope,
                    "reason": e.reason,
                    "removed": e.removed,
                })
            })
            .collect();
        let retired_skills: Vec<Value> = self
            .retired_skills
            .iter()
            .map(|s| {
                json!({
                    "path": s.path,
                    "skill": s.skill,
                    "removed": s.removed,
                })
            })
            .collect();
        let manual_followups: Vec<Value> = self
            .manual_followups
            .iter()
            .map(|f| {
                json!({
                    "path": f.path,
                    "kind": f.kind,
                    "reason": f.reason,
                })
            })
            .collect();
        json!({
            "mode": self.mode,
            "project_root": self.project_root,
            "plugin_mcp": self.plugin_mcp,
            "plugin_skills": self.plugin_skills,
            "backup_dir": self.backup_dir,
            "backups": self.backups,
            "retired_mcp": retired_mcp,
            "retired_skills": retired_skills,
            "receipt_updated": self.receipt_updated,
            "manual_followups": manual_followups,
            "ok": self.ok,
        })
    }
}

struct PlannedMcp {
    path: PathBuf,
    scope: &'static str,
    backup_rel: &'static str,
    reason: &'static str,
    raw_bytes: Vec<u8>,
}

struct PlannedSkill {
    path: PathBuf,
    relative: String,
    skill: &'static str,
    sha256: String,
    raw_bytes: Vec<u8>,
}

/// Preview (`apply = false`) or execute (`apply = true`) the Claude plugin
/// migration for `project_root`.
pub fn migrate_claude_plugin(
    project_root: &Path,
    apply: bool,
) -> anyhow::Result<ClaudePluginMigrationReport> {
    let canonical_root = project_root
        .canonicalize()
        .with_context(|| format!("project root {}", project_root.display()))?;
    if !canonical_root.is_dir() {
        bail!(
            "{}: project root is not a directory",
            canonical_root.display()
        );
    }

    let home = integrate::dirs_home()?;
    let install = claude::claude_plugin_install(&home);
    if install.enabled != Some(true) {
        bail!(
            "cannot migrate: the Dev Map Claude plugin is not installed and enabled; \
             install and enable the plugin before retiring project-scope wiring"
        );
    }
    let plugin_mcp = integrate::claude_plugin_registration(&install).ok_or_else(|| {
        anyhow!(
            "cannot migrate: the enabled Dev Map Claude plugin does not register a `devmap` \
             MCP server; refusing to retire existing wiring"
        )
    })?;
    let plugin_skills = integrate::claude_plugin_skills(&install);

    let mut planned_mcp: Vec<PlannedMcp> = Vec::new();
    let mut planned_skills: Vec<PlannedSkill> = Vec::new();
    let mut manual_followups: Vec<ManualFollowup> = Vec::new();

    // 1. Inspect user-scope `~/.claude.json`.
    let user_mcp_path = claude::claude_global_config(&home);
    if user_mcp_path.exists() {
        let document = integrate::read_json_object(&user_mcp_path)?;
        if let Some(existing) = document
            .get("mcpServers")
            .and_then(|servers| servers.get(MCP_SERVER_NAME))
        {
            if !integrate::is_owned_devmap_entry(existing) {
                manual_followups.push(ManualFollowup {
                    path: user_mcp_path.display().to_string(),
                    kind: "mcp".to_string(),
                    reason:
                        "user-scope devmap entry is not owned by this installer; left unchanged"
                            .to_string(),
                });
            } else if integrate::entry_is_pinned(existing) {
                manual_followups.push(ManualFollowup {
                    path: user_mcp_path.display().to_string(),
                    kind: "mcp".to_string(),
                    reason: "pinned (--root/--db) user-scope devmap entry left unchanged; remove manually if unneeded"
                        .to_string(),
                });
            } else {
                let raw_bytes = integrate::read_host_config(&user_mcp_path)
                    .with_context(|| format!("reading {}", user_mcp_path.display()))?
                    .into_bytes();
                planned_mcp.push(PlannedMcp {
                    path: user_mcp_path,
                    scope: "user-scope",
                    backup_rel: "user/claude.json",
                    reason: "unpinned user-scope devmap entry duplicates enabled Claude plugin",
                    raw_bytes,
                });
            }
        }
    }

    // 2. Inspect project-scope `<project_root>/.mcp.json`.
    let project_mcp_path = canonical_root.join(".mcp.json");
    if project_mcp_path.exists() {
        let document = integrate::read_json_object(&project_mcp_path)?;
        if let Some(existing) = document
            .get("mcpServers")
            .and_then(|servers| servers.get(MCP_SERVER_NAME))
        {
            if !integrate::is_owned_devmap_entry(existing) {
                manual_followups.push(ManualFollowup {
                    path: project_mcp_path.display().to_string(),
                    kind: "mcp".to_string(),
                    reason:
                        "project-scope devmap entry is not owned by this installer; left unchanged"
                            .to_string(),
                });
            } else if !integrate::entry_is_pinned(existing) {
                let raw_bytes = integrate::read_host_config(&project_mcp_path)
                    .with_context(|| format!("reading {}", project_mcp_path.display()))?
                    .into_bytes();
                planned_mcp.push(PlannedMcp {
                    path: project_mcp_path,
                    scope: "project-scope",
                    backup_rel: "project/.mcp.json",
                    reason: "unpinned project-scope devmap entry duplicates enabled Claude plugin",
                    raw_bytes,
                });
            } else if entry_is_self_owned_root_pin(existing, &canonical_root, project_root) {
                let raw_bytes = integrate::read_host_config(&project_mcp_path)
                    .with_context(|| format!("reading {}", project_mcp_path.display()))?
                    .into_bytes();
                planned_mcp.push(PlannedMcp {
                    path: project_mcp_path,
                    scope: "project-scope",
                    backup_rel: "project/.mcp.json",
                    reason:
                        "self-owned --root project-scope devmap entry duplicates enabled Claude plugin",
                    raw_bytes,
                });
            } else if entry_has_db_flag(existing) {
                manual_followups.push(ManualFollowup {
                    path: project_mcp_path.display().to_string(),
                    kind: "mcp".to_string(),
                    reason: "custom --db pinned devmap entry left unchanged; review manually"
                        .to_string(),
                });
            } else {
                manual_followups.push(ManualFollowup {
                    path: project_mcp_path.display().to_string(),
                    kind: "mcp".to_string(),
                    reason: "cross-repo --root pinned devmap entry left unchanged; review manually"
                        .to_string(),
                });
            }
        }
    }

    // 3. Inspect project `.claude/skills/` copies when the enabled plugin ships them.
    let receipt_path = skills::validate_relative(&canonical_root, skills::RECEIPT_REL)?;
    let receipt_bytes = skills::read_bounded(&receipt_path, skills::SKILL_RECEIPT_LIMIT)?;
    if plugin_skills.is_some() {
        let receipt_hashes = if receipt_bytes.is_some() {
            Some(skills::load_receipt_hashes(&canonical_root, &receipt_path)?)
        } else {
            None
        };
        for &(skill_name, _) in PLUGIN_SKILLS {
            let relative = format!(".claude/skills/{skill_name}/SKILL.md");
            let target = match skills::validate_relative(&canonical_root, &relative) {
                Ok(path) => path,
                Err(err) => {
                    manual_followups.push(ManualFollowup {
                        path: canonical_root.join(&relative).display().to_string(),
                        kind: "skill".to_string(),
                        reason: format!("skipped unsafe skill path: {err}"),
                    });
                    continue;
                }
            };
            let Some(bytes) = skills::read_bounded(&target, skills::SKILL_FILE_LIMIT)? else {
                continue;
            };
            let actual = skills::sha256_hex(&bytes);
            let verified = receipt_hashes
                .as_ref()
                .and_then(|hashes| hashes.get(&relative))
                .is_some_and(|recorded| recorded == &actual);
            if verified {
                planned_skills.push(PlannedSkill {
                    path: target,
                    relative,
                    skill: skill_name,
                    sha256: actual,
                    raw_bytes: bytes,
                });
            } else {
                manual_followups.push(ManualFollowup {
                    path: target.display().to_string(),
                    kind: "skill".to_string(),
                    reason:
                        "locally modified or unreceipted skill file; left unchanged for manual review"
                            .to_string(),
                });
            }
        }
    }

    if !apply {
        return Ok(ClaudePluginMigrationReport {
            mode: "dry-run".to_string(),
            project_root: canonical_root.display().to_string(),
            plugin_mcp: plugin_mcp.display().to_string(),
            plugin_skills: plugin_skills.map(|p| p.display().to_string()),
            backup_dir: None,
            backups: BTreeMap::new(),
            retired_mcp: planned_mcp
                .iter()
                .map(|m| RetiredMcpEntry {
                    path: m.path.display().to_string(),
                    scope: m.scope.to_string(),
                    reason: m.reason.to_string(),
                    removed: false,
                })
                .collect(),
            retired_skills: planned_skills
                .iter()
                .map(|s| RetiredSkillFile {
                    path: s.path.display().to_string(),
                    skill: s.skill.to_string(),
                    removed: false,
                })
                .collect(),
            receipt_updated: false,
            manual_followups,
            ok: true,
        });
    }

    // Nothing to modify: return cleanly without creating an empty backup directory.
    if planned_mcp.is_empty() && planned_skills.is_empty() {
        return Ok(ClaudePluginMigrationReport {
            mode: "apply".to_string(),
            project_root: canonical_root.display().to_string(),
            plugin_mcp: plugin_mcp.display().to_string(),
            plugin_skills: plugin_skills.map(|p| p.display().to_string()),
            backup_dir: None,
            backups: BTreeMap::new(),
            retired_mcp: Vec::new(),
            retired_skills: Vec::new(),
            receipt_updated: false,
            manual_followups,
            ok: true,
        });
    }

    // Preflight all target writes before creating backups or modifying disk.
    for item in &planned_mcp {
        integrate::preflight_repo_write(&item.path)?;
    }
    if !planned_skills.is_empty() {
        integrate::preflight_repo_write(&receipt_path)?;
    }

    // Create timestamped backup directory under `.devcouncil/backups/` with
    // no-follow symlink checks and atomic writes.
    let (backup_dir_rel, backup_dir) = allocate_backup_dir(&canonical_root)?;
    let mut backups: BTreeMap<String, String> = BTreeMap::new();

    for item in &planned_mcp {
        let dest_rel = format!("{backup_dir_rel}/{}", item.backup_rel);
        let dest_path = write_backup_file(&canonical_root, &dest_rel, &item.raw_bytes)?;
        backups.insert(
            item.path.display().to_string(),
            dest_path.display().to_string(),
        );
    }
    if !planned_skills.is_empty() {
        if let Some(raw_receipt) = &receipt_bytes {
            let dest_rel = format!("{backup_dir_rel}/project/{}", skills::RECEIPT_REL);
            let dest_path = write_backup_file(&canonical_root, &dest_rel, raw_receipt)?;
            backups.insert(
                receipt_path.display().to_string(),
                dest_path.display().to_string(),
            );
        }
        for skill in &planned_skills {
            let dest_rel = format!("{backup_dir_rel}/project/{}", skill.relative);
            let dest_path = write_backup_file(&canonical_root, &dest_rel, &skill.raw_bytes)?;
            backups.insert(
                skill.path.display().to_string(),
                dest_path.display().to_string(),
            );
        }
    }

    // Apply skill retirements and receipt update under `.devcouncil-skills.lock`.
    let mut retired_skills = Vec::with_capacity(planned_skills.len());
    let mut receipt_updated = false;
    if !planned_skills.is_empty() {
        let lock = canonical_root.join(skills::LOCK_REL);
        skills::acquire_lock(&lock)?;
        let skill_result = (|| -> anyhow::Result<()> {
            let mut hashes = skills::load_receipt_hashes(&canonical_root, &receipt_path)?;
            // Re-verify all planned skills under the lock before deleting any.
            for skill in &planned_skills {
                let _ = skills::validate_relative(&canonical_root, &skill.relative)?;
                let current = skills::read_bounded(&skill.path, skills::SKILL_FILE_LIMIT)?;
                let current_hash = current.as_deref().map(skills::sha256_hex);
                let recorded = hashes.get(&skill.relative).map(String::as_str);
                if current_hash.as_deref() != Some(skill.sha256.as_str())
                    || recorded != Some(skill.sha256.as_str())
                {
                    bail!(
                        "{}: skill file or receipt changed during migration; aborting before deletion",
                        skill.path.display()
                    );
                }
            }
            for skill in &planned_skills {
                fs::remove_file(&skill.path)
                    .with_context(|| format!("removing {}", skill.path.display()))?;
                if let Some(parent) = skill.path.parent() {
                    let _ = fs::remove_dir(parent);
                }
                hashes.remove(&skill.relative);
                retired_skills.push(RetiredSkillFile {
                    path: skill.path.display().to_string(),
                    skill: skill.skill.to_string(),
                    removed: true,
                });
            }
            let document = json!({"schema": 1, "files": hashes});
            let encoded = serde_json::to_vec_pretty(&document)?;
            skills::write_atomic_bytes(&receipt_path, &encoded)?;
            receipt_updated = true;
            Ok(())
        })();
        let _ = fs::remove_dir(&lock);
        skill_result?;
    }

    // Apply MCP retirements atomically.
    let mut retired_mcp = Vec::with_capacity(planned_mcp.len());
    for item in &planned_mcp {
        let mut document = integrate::read_json_object(&item.path)?;
        integrate::mcp_servers_mut(&mut document)?.remove(MCP_SERVER_NAME);
        integrate::write_json_pretty(&item.path, &document)?;
        retired_mcp.push(RetiredMcpEntry {
            path: item.path.display().to_string(),
            scope: item.scope.to_string(),
            reason: item.reason.to_string(),
            removed: true,
        });
    }

    Ok(ClaudePluginMigrationReport {
        mode: "apply".to_string(),
        project_root: canonical_root.display().to_string(),
        plugin_mcp: plugin_mcp.display().to_string(),
        plugin_skills: plugin_skills.map(|p| p.display().to_string()),
        backup_dir: Some(backup_dir.display().to_string()),
        backups,
        retired_mcp,
        retired_skills,
        receipt_updated,
        manual_followups,
        ok: true,
    })
}

/// True when `entry` carries a `--db` / `-d` flag (in either two-token or `=` form).
fn entry_has_db_flag(entry: &Value) -> bool {
    integrate::entry_has_db_arg(entry)
        || entry
            .get("args")
            .and_then(Value::as_array)
            .is_some_and(|args| {
                args.iter()
                    .filter_map(Value::as_str)
                    .any(|arg| arg == "-d" || arg.starts_with("--db=") || arg.starts_with("-d="))
            })
}

/// True when `entry` is an owned `devmap` MCP registration pinned only by
/// `--root <this_project_root>` (and not `--db`).
fn entry_is_self_owned_root_pin(entry: &Value, canonical_root: &Path, raw_root: &Path) -> bool {
    if !integrate::is_owned_devmap_entry(entry) || entry_has_db_flag(entry) {
        return false;
    }
    let Some(args) = entry.get("args").and_then(Value::as_array) else {
        return false;
    };
    let strs: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
    if strs.len() != args.len() {
        return false;
    }
    let mut root_values: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < strs.len() {
        if strs[i] == "--root" {
            let Some(val) = strs.get(i + 1) else {
                return false;
            };
            root_values.push(val);
            i += 2;
        } else if let Some(val) = strs[i].strip_prefix("--root=") {
            root_values.push(val);
            i += 1;
        } else {
            i += 1;
        }
    }
    if root_values.len() != 1 {
        return false;
    }
    let pinned = Path::new(root_values[0]);
    if pinned == canonical_root || pinned == raw_root {
        return true;
    }
    pinned
        .canonicalize()
        .is_ok_and(|resolved| resolved == canonical_root)
}

fn allocate_backup_dir(canonical_root: &Path) -> anyhow::Result<(String, PathBuf)> {
    // Validate `.devcouncil` and `.devcouncil/backups` have no symlinks.
    let _ = skills::validate_relative(canonical_root, ".devcouncil/backups")?;
    let ts = utc_timestamp_compact();
    let base_rel = format!(".devcouncil/backups/claude-plugin-migration-{ts}");
    let mut candidate_rel = base_rel.clone();
    for attempt in 0..100u32 {
        if attempt > 0 {
            candidate_rel = format!("{base_rel}-{attempt}");
        }
        let path = skills::validate_relative(canonical_root, &candidate_rel)?;
        if !path.exists() {
            return Ok((candidate_rel, path));
        }
    }
    bail!(
        "{}: could not allocate a unique backup directory",
        canonical_root.join(".devcouncil/backups").display()
    );
}

fn write_backup_file(
    canonical_root: &Path,
    dest_rel: &str,
    bytes: &[u8],
) -> anyhow::Result<PathBuf> {
    let dest_path = skills::validate_relative(canonical_root, dest_rel)?;
    devmap_query::write_atomic(&dest_path, bytes)
        .with_context(|| format!("writing backup snapshot {}", dest_path.display()))?;
    Ok(dest_path)
}

/// Compact UTC timestamp (`YYYYMMDDTHHMMSSZ`) without extra crate dependencies.
fn utc_timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{min:02}{sec:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
