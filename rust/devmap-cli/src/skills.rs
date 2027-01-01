//! Install skills into host skill directories: DevMap's five embedded ones, or
//! a library a caller passes on stdin.
//!
//! This is the one writer of `.devcouncil-skills.json` and its lock. DevCouncil's
//! Go host used to carry a second installer writing the same receipt; it now
//! hands its embedded domain-skill library to `devmap skills install
//! --library-stdin`, so the receipt has one format because it has one author.
//! Receipt, unowned-file refusal, byte bounds and the lock timeout are ported
//! from the retired Python `scaffold_skills`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Value};

use crate::claude::PLUGIN_SKILLS;

const SKILL_FILE_LIMIT: usize = 256 * 1024;
const SKILL_RECEIPT_LIMIT: usize = 1024 * 1024;
const MAX_RECEIPT_ENTRIES: usize = 4096;
const MAX_DESTINATIONS: usize = 16;
const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
pub const RECEIPT_REL: &str = ".devcouncil-skills.json";
const LOCK_REL: &str = ".devcouncil-skills.lock";

/// Default destinations when the caller names none.
pub const DEFAULT_DESTINATIONS: &[&str] = &[
    ".claude/skills",
    ".cursor/skills",
    ".agents/skills",
    ".opencode/skills",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstallPlan {
    pub target: PathBuf,
    pub relative: String,
    pub content: Vec<u8>,
    pub previous: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstallReport {
    /// Paths that would change (dry-run / check) or did change (apply).
    pub differing: Vec<PathBuf>,
    /// Paths written on a successful apply.
    pub written: Vec<PathBuf>,
    /// Unmanaged, locally modified or symlinked skills left as they are, under
    /// [`ForeignSkills::Keep`]. None of them is installed, so `check_ok` is false.
    pub kept: Vec<PathBuf>,
    pub receipt: PathBuf,
    pub check_ok: bool,
    /// Number of skill targets matched for installation or refresh.
    pub matched: usize,
    /// Informational notes (e.g., skipping `.claude/skills` when an enabled
    /// Claude plugin already provides DevMap skills).
    pub notes: Vec<String>,
}

/// What an install does with a skill file that is unmanaged or was edited
/// since it was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignSkills {
    /// Refuse the whole install.
    Refuse,
    /// Leave the file as it is, report it in `kept`, and install the others.
    /// This covers a symlink, a directory or an oversized file at its place too.
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptVerificationReport {
    /// Recorded DevMap skill entries (relative paths) that are missing, differ
    /// from their recorded SHA-256 digest, or differ from the embedded skill body.
    pub devmap_differing: Vec<String>,
    /// Recorded non-DevMap skill entries (relative paths) that are missing or
    /// differ from their recorded SHA-256 digest.
    pub other_differing: Vec<String>,
    pub receipt: PathBuf,
    pub check_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillRetireReport {
    /// Receipt-verified unmodified plugin skill copies removed (or that would
    /// be removed when `read_only` is true).
    pub retired: Vec<PathBuf>,
    /// Existing plugin skill copies left untouched because they are unowned or
    /// locally modified.
    pub kept: Vec<PathBuf>,
}

/// Bound on a `--library-stdin` document: the 8 MiB batch bound plus room for
/// JSON escaping.
pub const MAX_LIBRARY_BYTES: usize = 2 * MAX_BATCH_BYTES;
const MAX_SKILLS: usize = 256;

/// One skill to install as `<destination>/<name>/SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub content: Vec<u8>,
}

/// Parse `{"skills": [{"name": "...", "content": "..."}]}`.
///
/// Names and sizes are validated by the installer, before anything is
/// written; this only refuses a document it cannot read as a library.
pub fn parse_library(bytes: &[u8]) -> anyhow::Result<Vec<Skill>> {
    if bytes.len() > MAX_LIBRARY_BYTES {
        bail!("skill library exceeds {MAX_LIBRARY_BYTES} bytes");
    }
    let document: Value =
        serde_json::from_slice(bytes).map_err(|err| anyhow!("skill library is not JSON: {err}"))?;
    let object = document
        .as_object()
        .ok_or_else(|| anyhow!("skill library must be a JSON object"))?;
    if let Some(key) = object.keys().find(|key| key.as_str() != "skills") {
        bail!("skill library: unknown key {key:?}");
    }
    let entries = object
        .get("skills")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("skill library needs a `skills` array"))?;
    entries
        .iter()
        .map(|entry| {
            let fields = entry
                .as_object()
                .ok_or_else(|| anyhow!("each skill must be a JSON object"))?;
            if let Some(key) = fields
                .keys()
                .find(|key| !matches!(key.as_str(), "name" | "content"))
            {
                bail!("skill: unknown key {key:?}");
            }
            let text = |key: &str| {
                fields
                    .get(key)
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("skill needs a string `{key}`"))
            };
            Ok(Skill {
                name: text("name")?.to_string(),
                content: text("content")?.as_bytes().to_vec(),
            })
        })
        .collect()
}

fn devmap_skill_content(body: &str) -> Vec<u8> {
    let mut text = body.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.into_bytes()
}

fn embedded_devmap_skill_for_path(relative: &str) -> Option<Vec<u8>> {
    let prefix = relative.strip_suffix("/SKILL.md")?;
    let name = prefix.rsplit('/').next()?;
    if name.is_empty() {
        return None;
    }
    PLUGIN_SKILLS
        .iter()
        .find(|(skill_name, _)| *skill_name == name)
        .map(|(_, body)| devmap_skill_content(body))
}

fn receipt_skill_destination(relative: &str) -> Option<&str> {
    let prefix = relative.strip_suffix("/SKILL.md")?;
    let (dest, _) = prefix.rsplit_once('/')?;
    (!dest.is_empty()).then_some(dest)
}

fn claude_plugin_provides_devmap_skills() -> bool {
    let Some(home) = crate::installation::user_home_dir() else {
        return false;
    };
    let install = crate::claude::claude_plugin_install(&home);
    crate::integrate::claude_plugin_skills(&install).is_some()
}

/// Refresh only DevMap skills already recorded in `.devcouncil-skills.json`.
///
/// Never creates `.devcouncil-skills.json` when absent, never writes to
/// unrecorded skill directories, and skips `.claude/skills` when an enabled
/// Claude plugin already ships DevMap skills. When `destinations` is non-empty,
/// only recorded entries under those destinations are refreshed.
pub fn refresh_devmap_skills(
    project_root: &Path,
    destinations: &[&str],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<SkillInstallReport> {
    refresh_devmap_skills_with_plugin_status(
        project_root,
        destinations,
        dry_run,
        check,
        claude_plugin_provides_devmap_skills(),
    )
}

pub(crate) fn refresh_devmap_skills_with_plugin_status(
    project_root: &Path,
    destinations: &[&str],
    dry_run: bool,
    check: bool,
    claude_plugin_provides_skills: bool,
) -> anyhow::Result<SkillInstallReport> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("skill destination root {}", project_root.display()))?;
    if !root.is_dir() {
        bail!(
            "{}: skill destination root is not a directory",
            root.display()
        );
    }
    if destinations.len() > MAX_DESTINATIONS {
        bail!("Skill install limit: 1–{MAX_DESTINATIONS} destinations");
    }
    let mut allowed_destinations = std::collections::BTreeSet::new();
    for rel in destinations {
        validate_relative(&root, rel)?;
        allowed_destinations.insert((*rel).to_string());
    }

    let receipt = validate_relative(&root, RECEIPT_REL)?;
    match receipt.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SkillInstallReport {
                check_ok: true,
                differing: Vec::new(),
                written: Vec::new(),
                kept: Vec::new(),
                receipt,
                matched: 0,
                notes: Vec::new(),
            });
        }
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }

    let hashes = read_receipt_hashes(&root, &receipt)?;
    let mut rendered: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    let mut notes = Vec::new();
    let mut skipped_claude_for_plugin = false;

    for relative in hashes.keys() {
        let Some(embedded) = embedded_devmap_skill_for_path(relative) else {
            continue;
        };
        let Some(dest) = receipt_skill_destination(relative) else {
            continue;
        };
        if !allowed_destinations.is_empty() && !allowed_destinations.contains(dest) {
            continue;
        }
        if claude_plugin_provides_skills && dest == ".claude/skills" {
            skipped_claude_for_plugin = true;
            continue;
        }
        let target = validate_relative(&root, relative)?;
        rendered.insert(target, embedded);
    }

    if skipped_claude_for_plugin {
        notes.push(
            "skipped .claude/skills DevMap skill refresh (enabled Claude plugin already ships \
             DevMap skills)"
                .to_string(),
        );
    }

    let matched = rendered.len();
    let batch: usize = rendered.values().map(Vec::len).sum();
    if batch > MAX_BATCH_BYTES {
        bail!("Skill install exceeds 8 MiB batch limit");
    }

    if rendered.is_empty() {
        return Ok(SkillInstallReport {
            check_ok: true,
            differing: Vec::new(),
            written: Vec::new(),
            kept: Vec::new(),
            receipt,
            matched: 0,
            notes,
        });
    }

    apply_rendered_skills(
        &root,
        &receipt,
        &rendered,
        dry_run,
        check,
        ForeignSkills::Refuse,
        matched,
        notes,
        LOCK_TIMEOUT,
    )
}

/// Install the five embedded DevMap skills under each destination.
pub fn install_devmap_skills(
    project_root: &Path,
    destinations: &[&str],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<SkillInstallReport> {
    install_skills(project_root, destinations, &devmap_skills(), dry_run, check)
}

/// [`install_devmap_skills`] that leaves an unmanaged or edited skill as it is,
/// reports it in `kept`, and installs the others.
pub fn install_devmap_skills_keeping_foreign(
    project_root: &Path,
    destinations: &[&str],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<SkillInstallReport> {
    install_skills_waiting(
        project_root,
        destinations,
        &devmap_skills(),
        dry_run,
        check,
        ForeignSkills::Keep,
        LOCK_TIMEOUT,
    )
}

fn devmap_skills() -> Vec<Skill> {
    PLUGIN_SKILLS
        .iter()
        .map(|(name, body)| Skill {
            name: (*name).to_string(),
            content: devmap_skill_content(body),
        })
        .collect()
}

/// Verify every file recorded in `.devcouncil-skills.json` against its recorded
/// SHA-256 digest, and compare recorded DevMap skills against the bodies this
/// binary embeds. Read-only: never writes files or acquires the install lock.
pub fn verify_receipt(project_root: &Path) -> anyhow::Result<ReceiptVerificationReport> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("skill destination root {}", project_root.display()))?;
    if !root.is_dir() {
        bail!(
            "{}: skill destination root is not a directory",
            root.display()
        );
    }
    let receipt = validate_relative(&root, RECEIPT_REL)?;
    let hashes = read_receipt_hashes(&root, &receipt)?;

    let mut devmap_differing = Vec::new();
    let mut other_differing = Vec::new();
    for (relative, expected_digest) in &hashes {
        let target = validate_relative(&root, relative)?;
        let current = read_bounded(&target, SKILL_FILE_LIMIT)?;
        if let Some(embedded) = embedded_devmap_skill_for_path(relative) {
            let matches = current
                .as_deref()
                .is_some_and(|bytes| sha256_hex(bytes) == *expected_digest && bytes == embedded);
            if !matches {
                devmap_differing.push(relative.clone());
            }
        } else {
            let matches = current
                .as_deref()
                .is_some_and(|bytes| sha256_hex(bytes) == *expected_digest);
            if !matches {
                other_differing.push(relative.clone());
            }
        }
    }

    let check_ok = devmap_differing.is_empty() && other_differing.is_empty();
    Ok(ReceiptVerificationReport {
        devmap_differing,
        other_differing,
        receipt,
        check_ok,
    })
}

/// Install `skills` under each destination, all or nothing.
///
/// Every name, path and size is checked, and every destination planned, before
/// the first write: several agent hosts share one corpus, and a run that
/// upgrades one host and then refuses the next leaves them disagreeing about
/// what the guidance says.
pub fn install_skills(
    project_root: &Path,
    destinations: &[&str],
    skills: &[Skill],
    dry_run: bool,
    check: bool,
) -> anyhow::Result<SkillInstallReport> {
    install_skills_waiting(
        project_root,
        destinations,
        skills,
        dry_run,
        check,
        ForeignSkills::Refuse,
        LOCK_TIMEOUT,
    )
}

/// [`install_skills`] that waits at most `lock_timeout` for another installer's
/// `.devcouncil-skills.lock` before refusing as busy.
fn install_skills_waiting(
    project_root: &Path,
    destinations: &[&str],
    skills: &[Skill],
    dry_run: bool,
    check: bool,
    foreign: ForeignSkills,
    lock_timeout: Duration,
) -> anyhow::Result<SkillInstallReport> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("skill destination root {}", project_root.display()))?;
    if !root.is_dir() {
        bail!(
            "{}: skill destination root is not a directory",
            root.display()
        );
    }
    if destinations.is_empty() || destinations.len() > MAX_DESTINATIONS {
        bail!("Skill install limit: 1–{MAX_DESTINATIONS} destinations");
    }
    if skills.len() > MAX_SKILLS {
        bail!("Skill install limit: at most {MAX_SKILLS} skills");
    }

    let mut rendered: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    // Under `Keep` a symlink on the way is not refused here: the plan reports
    // the skill behind it as kept.
    let resolve = |relative: &str| match foreign {
        ForeignSkills::Refuse => validate_relative(&root, relative),
        ForeignSkills::Keep => Ok(join_parts(&root, &relative_parts(relative)?)),
    };
    for rel in destinations {
        resolve(rel)?;
    }
    let mut names = std::collections::BTreeSet::new();
    for Skill { name, content } in skills {
        validate_skill_name(name)?;
        if !names.insert(name.as_str()) {
            bail!("Conflicting duplicate skill name: {name}");
        }
        if content.len() > SKILL_FILE_LIMIT {
            bail!("{name}: skill exceeds byte limit");
        }
        for rel in destinations {
            let relative = format!("{rel}/{name}/SKILL.md");
            rendered.insert(resolve(&relative)?, content.clone());
        }
    }
    let batch: usize = rendered.values().map(Vec::len).sum();
    if batch > MAX_BATCH_BYTES {
        bail!("Skill install exceeds 8 MiB batch limit");
    }

    let receipt = validate_relative(&root, RECEIPT_REL)?;
    let matched = rendered.len();
    apply_rendered_skills(
        &root,
        &receipt,
        &rendered,
        dry_run,
        check,
        foreign,
        matched,
        Vec::new(),
        lock_timeout,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_rendered_skills(
    root: &Path,
    receipt: &Path,
    rendered: &BTreeMap<PathBuf, Vec<u8>>,
    dry_run: bool,
    check: bool,
    foreign: ForeignSkills,
    matched: usize,
    notes: Vec<String>,
    lock_timeout: Duration,
) -> anyhow::Result<SkillInstallReport> {
    let planned = scaffold_plan(root, rendered, receipt, dry_run || check, foreign)?;

    if dry_run || check || rendered.is_empty() {
        let differing: Vec<PathBuf> = planned.steps.iter().map(|p| p.target.clone()).collect();
        return Ok(SkillInstallReport {
            check_ok: differing.is_empty() && planned.kept.is_empty(),
            differing,
            written: Vec::new(),
            kept: planned.kept,
            receipt: receipt.to_path_buf(),
            matched,
            notes,
        });
    }

    let lock = root.join(LOCK_REL);
    acquire_lock(&lock, lock_timeout)?;
    let result = (|| -> anyhow::Result<SkillInstallReport> {
        let planned = scaffold_plan(root, rendered, receipt, false, foreign)?;
        let written = write_scaffold(root, receipt, &planned)?;
        Ok(SkillInstallReport {
            check_ok: planned.kept.is_empty(),
            differing: written.clone(),
            written,
            kept: planned.kept,
            receipt: receipt.to_path_buf(),
            matched,
            notes,
        })
    })();
    let _ = fs::remove_dir(&lock);
    result
}

/// Write the planned skills and then the receipt. An error after the first
/// write names the skills already written.
fn write_scaffold(
    root: &Path,
    receipt: &Path,
    planned: &ScaffoldPlan,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut written = Vec::with_capacity(planned.steps.len());
    let result = (|| -> anyhow::Result<()> {
        for step in &planned.steps {
            validate_relative(root, &step.relative)?;
            if read_bounded(&step.target, SKILL_FILE_LIMIT)? != step.previous {
                bail!(
                    "{}: modified while installing skills",
                    step.target.display()
                );
            }
            if let Some(parent) = step.target.parent() {
                fs::create_dir_all(parent)?;
            }
            write_atomic_bytes(&step.target, &step.content)?;
            written.push(step.target.clone());
        }
        let document = json!({"schema": 1, "files": planned.hashes});
        let encoded = serde_json::to_vec_pretty(&document)?;
        let prior = read_bounded(receipt, SKILL_RECEIPT_LIMIT)?;
        if prior.as_deref() != Some(encoded.as_slice()) {
            if let Some(parent) = receipt.parent() {
                fs::create_dir_all(parent)?;
            }
            write_atomic_bytes(receipt, &encoded)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(written),
        Err(err) if written.is_empty() => Err(err),
        Err(err) => Err(err.context(format!(
            "skill install stopped part-way; skills already written: {}",
            written
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Find existing project copies of `PLUGIN_SKILLS` under `destinations`.
///
/// Validates every destination and skill path with [`validate_relative`] so
/// symlinks in `.claude/skills/` are rejected rather than followed.
pub fn find_duplicate_plugin_skills(
    project_root: &Path,
    destinations: &[&str],
) -> anyhow::Result<Vec<PathBuf>> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("skill destination root {}", project_root.display()))?;
    if !root.is_dir() {
        bail!(
            "{}: skill destination root is not a directory",
            root.display()
        );
    }
    if destinations.len() > MAX_DESTINATIONS {
        bail!("Skill install limit: 1–{MAX_DESTINATIONS} destinations");
    }
    let mut found = Vec::new();
    for rel in destinations {
        validate_relative(&root, rel)?;
        for (name, _) in PLUGIN_SKILLS {
            let relative = format!("{rel}/{name}/SKILL.md");
            let target = validate_relative(&root, &relative)?;
            if read_bounded(&target, SKILL_FILE_LIMIT)?.is_some() {
                found.push(target);
            }
        }
    }
    Ok(found)
}

/// Retire receipt-verified unmodified `PLUGIN_SKILLS` copies under
/// `destinations` and prune `.devcouncil-skills.json` under
/// `.devcouncil-skills.lock`.
///
/// Any skill file that is missing from `.devcouncil-skills.json` or whose
/// SHA-256 differs from the recorded receipt digest is treated as unowned or
/// locally modified and left untouched in `kept`. Symlinks anywhere in the
/// destination tree or receipt path are rejected.
pub fn retire_plugin_skills(
    project_root: &Path,
    destinations: &[&str],
    read_only: bool,
) -> anyhow::Result<SkillRetireReport> {
    let root = project_root
        .canonicalize()
        .with_context(|| format!("skill destination root {}", project_root.display()))?;
    if !root.is_dir() {
        bail!(
            "{}: skill destination root is not a directory",
            root.display()
        );
    }
    if destinations.len() > MAX_DESTINATIONS {
        bail!("Skill install limit: 1–{MAX_DESTINATIONS} destinations");
    }
    for rel in destinations {
        validate_relative(&root, rel)?;
    }
    let receipt = validate_relative(&root, RECEIPT_REL)?;
    let hashes = read_receipt_hashes(&root, &receipt)?;

    let mut planned: Vec<(PathBuf, String, Vec<u8>)> = Vec::new();
    let mut kept = Vec::new();
    for rel in destinations {
        for (name, _) in PLUGIN_SKILLS {
            let relative = format!("{rel}/{name}/SKILL.md");
            let target = validate_relative(&root, &relative)?;
            let Some(existing) = read_bounded(&target, SKILL_FILE_LIMIT)? else {
                continue;
            };
            let prior = hashes.get(&relative).map(String::as_str);
            let actual = sha256_hex(&existing);
            if prior == Some(actual.as_str()) {
                planned.push((target, relative, existing));
            } else {
                kept.push(target);
            }
        }
    }

    if read_only || planned.is_empty() {
        return Ok(SkillRetireReport {
            retired: planned.into_iter().map(|(target, _, _)| target).collect(),
            kept,
        });
    }

    let lock = root.join(LOCK_REL);
    acquire_lock(&lock, LOCK_TIMEOUT)?;
    let result = (|| -> anyhow::Result<SkillRetireReport> {
        let mut hashes = read_receipt_hashes(&root, &receipt)?;
        let mut retired = Vec::with_capacity(planned.len());
        for (target, relative, expected) in &planned {
            validate_relative(&root, relative)?;
            let current = read_bounded(target, SKILL_FILE_LIMIT)?;
            if current.as_deref() != Some(expected.as_slice()) {
                bail!("{}: modified while retiring skills", target.display());
            }
            let prior = hashes.get(relative).map(String::as_str);
            let actual = sha256_hex(expected);
            if prior != Some(actual.as_str()) {
                bail!(
                    "{}: receipt changed while retiring skills",
                    target.display()
                );
            }
            fs::remove_file(target)?;
            if let Some(parent) = target.parent() {
                let _ = fs::remove_dir(parent);
            }
            hashes.remove(relative);
            retired.push(target.clone());
        }
        let document = json!({"schema": 1, "files": hashes});
        let encoded = serde_json::to_vec_pretty(&document)?;
        let prior = read_bounded(&receipt, SKILL_RECEIPT_LIMIT)?;
        if prior.as_deref() != Some(encoded.as_slice()) {
            write_atomic_bytes(&receipt, &encoded)?;
        }
        Ok(SkillRetireReport { retired, kept })
    })();
    let _ = fs::remove_dir(&lock);
    result
}

fn validate_skill_name(name: &str) -> anyhow::Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().enumerate().all(|(i, c)| match (i, c) {
            (0, c) => c.is_ascii_lowercase() || c.is_ascii_digit(),
            (_, c) => c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-',
        });
    let reserved = matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    );
    if !ok || reserved {
        bail!("Invalid skill name: {name:?}");
    }
    Ok(())
}

/// The components of a skill destination, refused if any could leave the root.
fn relative_parts(relative: &str) -> anyhow::Result<Vec<&str>> {
    if relative.is_empty()
        || relative.contains('\\')
        || relative.contains(':')
        || relative.starts_with('/')
    {
        bail!("Invalid skill destination: {relative:?}");
    }
    let parts: Vec<&str> = relative.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        bail!("Invalid skill destination: {relative:?}");
    }
    Ok(parts)
}

fn join_parts(root: &Path, parts: &[&str]) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(parts);
    path
}

/// Whether something DevMap never installs stands at `relative`: a symlink or
/// a file on the way to it, or a skill that is not a regular file of legal size.
fn foreign_destination(root: &Path, relative: &str) -> anyhow::Result<bool> {
    let parts = relative_parts(relative)?;
    for end in 1..=parts.len() {
        let meta = match join_parts(root, &parts[..end]).symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let expected = if end < parts.len() {
            meta.is_dir()
        } else {
            meta.is_file() && meta.len() <= SKILL_FILE_LIMIT as u64
        };
        if !expected {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_relative(root: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let parts = relative_parts(relative)?;
    let mut path = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        match path.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("{}: refusing symlink in skill destination", path.display());
                }
                if index + 1 < parts.len() && !meta.is_dir() {
                    bail!("{}: skill parent is not a directory", path.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(path)
}

fn read_receipt_hashes(root: &Path, receipt: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    let _ = validate_relative(root, RECEIPT_REL)?;
    let saved = match read_bounded(receipt, SKILL_RECEIPT_LIMIT)? {
        None => json!({"schema": 1, "files": {}}),
        Some(raw) => serde_json::from_slice(&raw)
            .map_err(|_| anyhow!("{}: invalid skill installation receipt", receipt.display()))?,
    };
    let schema = saved
        .get("schema")
        .and_then(Value::as_u64)
        .filter(|n| *n == 1);
    let files = saved.get("files").and_then(Value::as_object);
    if schema.is_none() || files.is_none() {
        // Reject JSON `true` masquerading as schema 1 via loose equality.
        bail!("{}: invalid skill installation receipt", receipt.display());
    }
    let mut hashes: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in files.unwrap() {
        let digest = value
            .as_str()
            .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| {
                anyhow!(
                    "{}: invalid or oversized skill installation receipt",
                    receipt.display()
                )
            })?;
        hashes.insert(key.clone(), digest.to_ascii_lowercase());
    }
    if hashes.len() > MAX_RECEIPT_ENTRIES {
        bail!(
            "{}: skill installation receipt exceeds limit",
            receipt.display()
        );
    }
    Ok(hashes)
}

/// What an install would write, and what it leaves alone.
struct ScaffoldPlan {
    steps: Vec<SkillInstallPlan>,
    kept: Vec<PathBuf>,
    /// The receipt's digests once every step is written.
    hashes: BTreeMap<String, String>,
}

fn scaffold_plan(
    root: &Path,
    rendered: &BTreeMap<PathBuf, Vec<u8>>,
    receipt: &Path,
    check_only: bool,
    foreign: ForeignSkills,
) -> anyhow::Result<ScaffoldPlan> {
    let mut hashes = read_receipt_hashes(root, receipt)?;

    let mut steps = Vec::new();
    let mut kept = Vec::new();
    for (target, content) in rendered {
        let key = target
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| target.display().to_string());
        if foreign == ForeignSkills::Keep && foreign_destination(root, &key)? {
            kept.push(target.clone());
            continue;
        }
        let _ = validate_relative(root, &key)?;
        let current = read_bounded(target, SKILL_FILE_LIMIT)?;
        if current.as_deref() != Some(content.as_slice()) {
            if let Some(existing) = &current {
                let prior = hashes.get(&key).map(String::as_str);
                if prior != Some(sha256_hex(existing).as_str()) {
                    match foreign {
                        // Its receipt entry stays too: undoing the edit makes
                        // the file DevMap's again.
                        ForeignSkills::Keep => {
                            kept.push(target.clone());
                            continue;
                        }
                        ForeignSkills::Refuse if !check_only => bail!(
                            "{}: unmanaged or locally modified skill; preserve or move it before installing",
                            target.display()
                        ),
                        ForeignSkills::Refuse => {}
                    }
                }
            }
            steps.push(SkillInstallPlan {
                target: target.clone(),
                relative: key.clone(),
                content: content.clone(),
                previous: current,
            });
        }
        hashes.insert(key, sha256_hex(content));
    }
    let encoded = serde_json::to_vec(&json!({"schema": 1, "files": hashes}))?;
    if hashes.len() > MAX_RECEIPT_ENTRIES || encoded.len() > SKILL_RECEIPT_LIMIT {
        bail!(
            "{}: skill installation receipt exceeds limit",
            receipt.display()
        );
    }
    Ok(ScaffoldPlan {
        steps,
        kept,
        hashes,
    })
}

/// Whether a failed `create_dir` of the lock means another installer holds it.
///
/// `AlreadyExists` everywhere. On Windows a directory its holder has just
/// removed stays delete-pending until the last handle closes, and creating it
/// in that window fails with `PermissionDenied` ("Access is denied", os error
/// 5), not `AlreadyExists`. Treating that as fatal made 36 concurrent
/// installers fail with a spurious error; it is retried until the deadline,
/// after which the real error is returned.
fn lock_is_contended(err: &std::io::Error, windows: bool) -> bool {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => true,
        std::io::ErrorKind::PermissionDenied => windows,
        _ => false,
    }
}

fn acquire_lock(lock: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match fs::create_dir(lock) {
            Ok(()) => return Ok(()),
            Err(err) if lock_is_contended(&err, cfg!(windows)) => {
                if Instant::now() >= deadline {
                    // A refusal that is not "someone holds it" keeps its own
                    // error, so a read-only root is not reported as busy.
                    if err.kind() == std::io::ErrorKind::AlreadyExists {
                        bail!("Skill installer is busy: {}", lock.display());
                    }
                    return Err(err.into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn read_bounded(path: &Path, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "{}: not a regular file within the {limit} byte limit",
            path.display()
        );
    }
    if meta.len() as usize > limit {
        bail!(
            "{}: not a regular file within the {limit} byte limit",
            path.display()
        );
    }
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take((limit as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        bail!("{}: file grew beyond byte limit", path.display());
    }
    Ok(Some(buf))
}

fn write_atomic_bytes(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        "{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("skill"),
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let result = (|| -> anyhow::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// SHA-256 hex digest for the receipt format, re-exported from [`dc_evidence`].
pub use crate::sha256::sha256_hex;
#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-skills-{label}-{}-{:?}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The corpus contract, ported from the retired
    /// `tests/unit/test_devmap_skill_delivery.py`.
    ///
    /// That test compared two distributions of these five skills — the DevMap
    /// crate's own copy and DevCouncil's Python skill library — and asserted
    /// they were byte-identical. The Python library was deleted in 3286db5 and
    /// its Go replacement carries the 17 domain skills, not these, so there is
    /// now one distribution and the parity half is retired. What survives is
    /// what the parity check was protecting: that each shipped skill is
    /// addressable under the name a host is told to look for, and that its body
    /// still points at the command an agent runs first.
    #[test]
    fn every_shipped_skill_is_named_and_points_at_a_real_command() {
        let names: Vec<&str> = PLUGIN_SKILLS.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "devmap",
                "devmap-exploring",
                "devmap-debugging",
                "devmap-impact",
                "devmap-refactoring"
            ],
            "the shipped skill set changed; hosts are configured for these names"
        );

        for (name, body) in PLUGIN_SKILLS {
            validate_skill_name(name).unwrap_or_else(|err| panic!("{name}: {err}"));

            let front = body
                .strip_prefix("---\n")
                .and_then(|rest| rest.split_once("\n---\n"))
                .unwrap_or_else(|| panic!("{name}: SKILL.md has no terminated frontmatter"))
                .0;
            let declared = front
                .lines()
                .find_map(|line| line.strip_prefix("name:"))
                .map(str::trim)
                .unwrap_or_else(|| panic!("{name}: frontmatter declares no name"));
            assert_eq!(
                declared, *name,
                "a skill installed as {name}/SKILL.md that calls itself {declared} is \
                 invisible to a host asking for either"
            );
            let description = front
                .lines()
                .find_map(|line| line.strip_prefix("description:"))
                .map(str::trim)
                .unwrap_or_else(|| panic!("{name}: frontmatter declares no description"));
            assert!(
                !description.is_empty(),
                "{name}: the description is what a host matches on"
            );

            // `devmap paths --json` is the first command generated guidance
            // tells an agent to run; a skill that omits it sends the agent
            // straight to the fallback it exists to avoid.
            assert!(
                body.contains("devmap paths --json"),
                "{name}: no `devmap paths --json`"
            );
            // `devmap status --summary` (< 2 KiB) is the quick index check
            // recommended by `QUERY_PREFLIGHT_RULE`; omitting it drifts back
            // to the ~27 KB `devmap status --json` dump.
            assert!(
                body.contains("devmap status --summary"),
                "{name}: no `devmap status --summary`"
            );
            // Two phrasings retired on purpose: guidance that forbids another
            // tool outright, and guidance that predicts breakage it cannot
            // observe. Both were removed from the corpus; neither may return.
            for banned in ["Do not use GitNexus", "will break"] {
                assert!(
                    !body.contains(banned),
                    "{name}: retired phrasing {banned:?} is back in the shipped skill"
                );
            }
        }
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn install_writes_five_skills_and_is_idempotent() {
        let dir = scratch("install");
        let report = install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap();
        assert_eq!(report.written.len(), 5);
        assert!((dir.join(".agents/skills/devmap/SKILL.md")).is_file());
        assert!((dir.join(RECEIPT_REL)).is_file());

        let again = install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap();
        assert!(again.written.is_empty());

        let check = install_devmap_skills(&dir, &[".agents/skills"], false, true).unwrap();
        assert!(check.check_ok);
        assert!(check.differing.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_unowned_local_edit() {
        let dir = scratch("unowned");
        install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap();
        let path = dir.join(".agents/skills/devmap/SKILL.md");
        fs::write(&path, "locally edited\n").unwrap();
        let err = install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap_err();
        assert!(
            err.to_string().contains("unmanaged or locally modified"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeping_foreign_skills_installs_the_others_and_plans_the_same() {
        let dir = scratch("keep-foreign");
        let install = |dry_run, check| {
            install_devmap_skills_keeping_foreign(&dir, &["skills"], dry_run, check).unwrap()
        };
        assert_eq!(install(false, false).written.len(), 5);
        let root = dir.canonicalize().unwrap();
        let edited = root.join("skills/devmap/SKILL.md");
        let shipped = fs::read(&edited).unwrap();
        fs::write(&edited, "locally edited\n").unwrap();
        let removed = root.join("skills/devmap-impact/SKILL.md");
        fs::remove_file(&removed).unwrap();
        let receipt = fs::read(dir.join(RECEIPT_REL)).unwrap();

        for (dry_run, check) in [(true, false), (false, true), (false, false)] {
            let report = install(dry_run, check);
            assert_eq!(report.kept, std::slice::from_ref(&edited), "{report:?}");
            assert_eq!(
                report.differing,
                std::slice::from_ref(&removed),
                "{report:?}"
            );
            assert!(!report.check_ok, "{report:?}");
        }
        assert!(removed.is_file());
        assert_eq!(fs::read(&edited).unwrap(), b"locally edited\n");
        // The receipt still names the shipped text, so undoing the edit is
        // enough to make the file current again.
        assert_eq!(fs::read(dir.join(RECEIPT_REL)).unwrap(), receipt);
        fs::write(&edited, shipped).unwrap();
        assert!(install(false, true).check_ok);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A symlink, a directory or an oversized file is as much the user's own as
    /// a plain file is, so it does not stop the others either.
    #[test]
    fn keeping_foreign_skills_keeps_what_is_not_a_plain_file() {
        let dir = scratch("keep-odd").canonicalize().unwrap();
        let skill = |name: &str| dir.join("skills").join(name).join("SKILL.md");
        fs::create_dir_all(skill("devmap")).unwrap();
        fs::create_dir_all(skill("devmap-impact").parent().unwrap()).unwrap();
        fs::write(skill("devmap-impact"), vec![b'x'; SKILL_FILE_LIMIT + 1]).unwrap();
        #[cfg(unix)]
        {
            let own = dir.join("own");
            fs::create_dir(&own).unwrap();
            std::os::unix::fs::symlink(&own, dir.join("skills/devmap-refactoring")).unwrap();
        }
        let expected = [
            skill("devmap"),
            skill("devmap-impact"),
            #[cfg(unix)]
            skill("devmap-refactoring"),
        ];
        for (dry_run, check) in [(true, false), (false, true), (false, false)] {
            let report =
                install_devmap_skills_keeping_foreign(&dir, &["skills"], dry_run, check).unwrap();
            assert_eq!(report.kept, expected, "{report:?}");
            assert_eq!(report.differing.len(), 5 - expected.len(), "{report:?}");
            assert!(!report.check_ok, "{report:?}");
        }
        #[cfg(unix)]
        {
            assert_eq!(fs::read_dir(dir.join("own")).unwrap().count(), 0);
            // The whole skills directory may be a link, too.
            let linked = scratch("keep-linked").canonicalize().unwrap();
            std::os::unix::fs::symlink(dir.join("own"), linked.join("skills")).unwrap();
            for dry_run in [true, false] {
                let report =
                    install_devmap_skills_keeping_foreign(&linked, &["skills"], dry_run, false)
                        .unwrap();
                assert_eq!(report.kept.len(), 5, "{report:?}");
                assert!(report.written.is_empty(), "{report:?}");
            }
            assert_eq!(fs::read_dir(dir.join("own")).unwrap().count(), 0);
            let _ = fs::remove_dir_all(&linked);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_after_the_first_skill_names_what_was_written() {
        let dir = scratch("part-way");
        let step = |name: &str, previous: Option<Vec<u8>>| SkillInstallPlan {
            target: dir.join(format!("skills/{name}/SKILL.md")),
            relative: format!("skills/{name}/SKILL.md"),
            content: b"new\n".to_vec(),
            previous,
        };
        // The second file is not what the plan saw.
        let mut planned = ScaffoldPlan {
            steps: vec![step("first", None), step("second", Some(b"old\n".to_vec()))],
            kept: Vec::new(),
            hashes: BTreeMap::new(),
        };
        let err = write_scaffold(&dir, &dir.join(RECEIPT_REL), &planned).unwrap_err();
        let text = format!("{err:#}");
        let first = planned.steps[0].target.display().to_string();
        assert!(
            text.contains(&format!("skills already written: {first}: ")),
            "{text}"
        );
        assert!(text.contains("modified while installing skills"), "{text}");

        // With nothing written there is nothing to list.
        planned.steps.remove(0);
        let err = write_scaffold(&dir, &dir.join(RECEIPT_REL), &planned).unwrap_err();
        assert!(!format!("{err:#}").contains("already written"), "{err:#}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delete_pending_lock_is_contended_on_windows_only() {
        use std::io::{Error, ErrorKind};
        let denied = Error::from(ErrorKind::PermissionDenied);
        assert!(lock_is_contended(
            &Error::from(ErrorKind::AlreadyExists),
            false
        ));
        assert!(lock_is_contended(
            &Error::from(ErrorKind::AlreadyExists),
            true
        ));
        assert!(lock_is_contended(&denied, true));
        assert!(
            !lock_is_contended(&denied, false),
            "a refusal on Unix is a real permission error, not contention"
        );
        assert!(!lock_is_contended(&Error::from(ErrorKind::NotFound), true));
    }

    #[test]
    fn lock_timeout_when_busy() {
        let dir = scratch("lock");
        fs::create_dir(dir.join(LOCK_REL)).unwrap();
        let err = install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap_err();
        assert!(err.to_string().contains("busy"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_json_true_as_schema() {
        let dir = scratch("schema-true");
        fs::write(dir.join(RECEIPT_REL), r#"{"schema":true,"files":{}}"#).unwrap();
        let err = install_devmap_skills(&dir, &[".agents/skills"], false, false).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid skill installation receipt"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // --- Library installs (`--library-stdin`) -----------------------------
    //
    // Ported from DevCouncil's Go installer (`devcouncil/skills/delivery_test.go`),
    // retired when it began handing its library here. The through-line is that
    // a refusal happens before any destination is touched.

    const HOSTS: &[&str] = &[".claude/skills", ".cursor/skills", ".agents/skills"];

    fn example(name: &str, body: &str) -> Skill {
        Skill {
            name: name.into(),
            content: format!("---\nname: {name}\ndescription: Example workflow\n---\n{body}\n")
                .into_bytes(),
        }
    }

    fn entries(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_library_document_is_read_strictly() {
        let library = parse_library(br#"{"skills":[{"name":"a","content":"x\n"}]}"#).unwrap();
        assert_eq!(
            library,
            [Skill {
                name: "a".into(),
                content: b"x\n".to_vec()
            }]
        );
        for bad in [
            "{",
            "[]",
            "{}",
            r#"{"skills":[],"more":1}"#,
            r#"{"skills":[{"name":"a"}]}"#,
            r#"{"skills":[{"name":"a","content":1}]}"#,
            r#"{"skills":[{"name":"a","content":"x","extra":1}]}"#,
        ] {
            assert!(parse_library(bad.as_bytes()).is_err(), "accepted {bad}");
        }
        let oversized = vec![b' '; MAX_LIBRARY_BYTES + 1];
        assert!(parse_library(&oversized).is_err());
    }

    #[test]
    fn unsafe_names_fail_before_any_write() {
        for name in [
            "../escape",
            "/absolute",
            "a/b",
            "a\\b",
            "..",
            "",
            "CON",
            "con",
            "lpt1",
            &"a".repeat(65),
        ] {
            let root = scratch("unsafe-name");
            // A valid skill first, so a refusal cannot be "nothing to install".
            let err = install_skills(
                &root,
                HOSTS,
                &[example("example", "Original"), example(name, "Original")],
                false,
                false,
            );
            assert!(err.is_err(), "accepted unsafe skill name {name:?}");
            assert!(entries(&root).is_empty(), "wrote before refusing {name:?}");
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn destinations_stay_inside_the_repository() {
        for dest in [
            "../escape",
            "/absolute",
            "C:\\escape",
            "a/../../escape",
            "a\\..\\escape",
        ] {
            let root = scratch("unsafe-dest");
            assert!(
                install_skills(&root, &[dest], &[example("example", "x")], false, false).is_err(),
                "accepted destination {dest:?}"
            );
            assert!(entries(&root).is_empty(), "wrote before refusing {dest:?}");
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn conflicting_duplicates_fail_before_any_write() {
        let root = scratch("duplicate");
        let err = install_skills(
            &root,
            HOSTS,
            &[
                example("example", "Original"),
                example("example", "Different"),
            ],
            false,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
        assert!(entries(&root).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    /// A user edit in one host directory is not overwritten, and does not cost
    /// the other hosts a half-applied upgrade.
    #[test]
    fn a_managed_upgrade_preserves_user_edits_and_preflights_every_destination() {
        let root = scratch("upgrade");
        install_skills(
            &root,
            HOSTS,
            &[example("example", "Original")],
            false,
            false,
        )
        .unwrap();
        let edited = root.join(".cursor/skills/example/SKILL.md");
        fs::write(&edited, "user edit\n").unwrap();
        let err = install_skills(
            &root,
            HOSTS,
            &[example("example", "Upgraded")],
            false,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unmanaged or locally modified"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&edited).unwrap(), "user edit\n");
        for host in [".claude/skills", ".agents/skills"] {
            let body = fs::read_to_string(root.join(host).join("example/SKILL.md")).unwrap();
            assert!(
                body.contains("Original"),
                "{host} was upgraded before the refusal"
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn concurrent_installs_converge_without_partial_files() {
        // The 36 installs queue on one lock, and the 5 s LOCK_TIMEOUT is a
        // per-caller wall-clock bound: on a loaded host the queue ahead of the
        // last callers takes longer than that, and they refuse as busy (the
        // behaviour `lock_timeout_when_busy` covers). This test is about what
        // the installs leave behind, so each waits as long as the queue takes,
        // bounded only so a lock that is never released fails the test.
        let queue_wait = Duration::from_secs(120);
        let root = scratch("concurrent");
        let chosen: Vec<Skill> = (0..20u8)
            .map(|i| example(&format!("example-{}", (b'a' + i) as char), "Original"))
            .collect();
        let written: usize = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..36)
                .map(|_| {
                    scope.spawn(|| {
                        install_skills_waiting(
                            &root,
                            HOSTS,
                            &chosen,
                            false,
                            false,
                            ForeignSkills::Refuse,
                            queue_wait,
                        )
                        .unwrap()
                        .written
                        .len()
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        // 20 skills x 3 hosts, each written exactly once across every caller.
        assert_eq!(written, 60);
        let again = install_skills(&root, HOSTS, &chosen, false, false).unwrap();
        assert!(again.written.is_empty(), "a converged tree reported work");
        let mut installed = 0;
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().unwrap() == "SKILL.md" {
                    installed += 1;
                } else {
                    assert!(
                        !path.to_string_lossy().ends_with(".tmp"),
                        "left a partial file: {}",
                        path.display()
                    );
                }
            }
        }
        assert_eq!(installed, 60);
        fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_destination_does_not_redirect_installation() {
        let base = scratch("symlink");
        let outside = base.join("outside");
        let root = base.join("repo");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".agents")).unwrap();
        let err =
            install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(entries(&outside).is_empty(), "followed the link");
        assert!(
            !root.join(".claude").exists(),
            "a refused install wrote another host"
        );
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn an_oversized_existing_skill_is_refused_by_its_size() {
        let root = scratch("oversized");
        let target = root.join(".agents/skills/example/SKILL.md");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::File::create(&target)
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
        let err =
            install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");
        assert!(
            !root.join(".claude").exists(),
            "a refused install wrote another host"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A receipt that cannot be read is not a receipt saying "we own these".
    #[test]
    fn a_corrupt_receipt_is_not_permission_to_overwrite() {
        for raw in [
            "{broken",
            "[]",
            r#"{"schema":2,"files":{}}"#,
            r#"{"schema":true,"files":{}}"#,
            r#"{"schema":1,"files":{"x":1}}"#,
        ] {
            let root = scratch("corrupt-receipt");
            fs::write(root.join(RECEIPT_REL), raw).unwrap();
            let err =
                install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap_err();
            assert!(err.to_string().contains("receipt"), "{raw}: {err}");
            assert_eq!(
                entries(&root),
                [RECEIPT_REL],
                "{raw}: wrote past a corrupt receipt"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    /// A write that fails partway leaves a tree the next run can finish: no
    /// receipt claiming files that are not there, and no abandoned lock.
    #[cfg(unix)]
    #[test]
    fn a_partial_io_failure_is_visible_recoverable_and_releases_the_lock() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the mode bits this injection depends on
        }
        let root = scratch("partial");
        let blocked = root.join(".cursor/skills");
        fs::create_dir_all(&blocked).unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
        let result = install_skills(&root, HOSTS, &[example("example", "x")], false, false);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            result.is_err(),
            "an unwritable destination reported success"
        );
        assert!(
            !root.join(LOCK_REL).exists(),
            "the lock outlived the failure"
        );
        assert!(
            !root.join(RECEIPT_REL).exists(),
            "a failed install wrote a receipt"
        );

        let recovered =
            install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap();
        assert_eq!(
            recovered.written.len(),
            1,
            "recovery should finish only the unwritten host"
        );
        let again = install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap();
        assert!(again.written.is_empty(), "recovery did not converge");
        fs::remove_dir_all(&root).ok();
    }

    /// The wait is bounded *and* real: a lock refused instantly would pass an
    /// "it errors" assertion while stealing every concurrent install.
    #[test]
    fn a_busy_lock_is_waited_out_within_its_bound_and_not_stolen() {
        let root = scratch("busy");
        fs::create_dir(root.join(LOCK_REL)).unwrap();
        let start = Instant::now();
        let err =
            install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap_err();
        let elapsed = start.elapsed();
        assert!(err.to_string().contains("busy"), "{err}");
        assert!(elapsed >= LOCK_TIMEOUT, "gave up after {elapsed:?}");
        assert!(elapsed <= LOCK_TIMEOUT * 4, "waited {elapsed:?}");
        assert_eq!(
            entries(&root),
            [LOCK_REL],
            "stole the lock or wrote past it"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A held lock does not block a read-only plan: `--dry-run` and `--check`
    /// answer questions and write nothing.
    #[test]
    fn a_dry_run_does_not_wait_on_a_held_lock() {
        let root = scratch("dry-lock");
        fs::create_dir(root.join(LOCK_REL)).unwrap();
        let start = Instant::now();
        let report = install_skills(&root, HOSTS, &[example("example", "x")], true, false).unwrap();
        assert!(
            start.elapsed() < LOCK_TIMEOUT,
            "a dry run waited on the lock"
        );
        assert_eq!(report.differing.len(), 3);
        assert_eq!(entries(&root), [LOCK_REL]);
        fs::remove_dir_all(&root).ok();
    }

    /// `.devcouncil/` is how DevCouncil's tooling decides a project opted in;
    /// installing skills must not create it.
    #[test]
    fn an_install_does_not_create_a_state_marker() {
        let root = scratch("marker");
        install_skills(&root, HOSTS, &[example("example", "x")], false, false).unwrap();
        assert!(!root.join(".devcouncil").exists());
        fs::remove_dir_all(&root).ok();
    }

    /// The receipt's bytes, pinned. This file is the one shared format between
    /// every installer that has ever written it, so a change here is a format
    /// change and must be made on purpose.
    #[test]
    fn the_receipt_format_is_pinned() {
        let root = scratch("receipt-format");
        install_skills(
            &root,
            &[".agents/skills"],
            &[example("a", "x")],
            false,
            false,
        )
        .unwrap();
        let digest = sha256_hex(&example("a", "x").content);
        assert_eq!(
            fs::read_to_string(root.join(RECEIPT_REL)).unwrap(),
            format!(
                "{{\n  \"files\": {{\n    \".agents/skills/a/SKILL.md\": \"{digest}\"\n  }},\n  \"schema\": 1\n}}"
            )
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A receipt the retired Go installer wrote — same keys, a trailing
    /// newline, and entries for skills this run does not install — is read as
    /// ownership, and its other entries survive the next write.
    #[test]
    fn a_receipt_written_by_the_retired_go_installer_is_honoured() {
        let root = scratch("go-receipt");
        let old = example("a", "old");
        let target = root.join(".agents/skills/a/SKILL.md");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, &old.content).unwrap();
        let other = "f".repeat(64);
        fs::write(
            root.join(RECEIPT_REL),
            format!(
                "{{\n  \"files\": {{\n    \".agents/skills/a/SKILL.md\": \"{}\",\n    \
                 \".claude/skills/other/SKILL.md\": \"{other}\"\n  }},\n  \"schema\": 1\n}}\n",
                sha256_hex(&old.content)
            ),
        )
        .unwrap();
        let report = install_skills(
            &root,
            &[".agents/skills"],
            &[example("a", "new")],
            false,
            false,
        )
        .unwrap();
        assert_eq!(report.written, [target.canonicalize().unwrap()]);
        let receipt: Value =
            serde_json::from_slice(&fs::read(root.join(RECEIPT_REL)).unwrap()).unwrap();
        assert_eq!(receipt["files"][".claude/skills/other/SKILL.md"], other);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_handles_empty_files_map() {
        let root = scratch("verify-empty");
        fs::write(root.join(RECEIPT_REL), r#"{"schema":1,"files":{}}"#).unwrap();
        let report = verify_receipt(&root).unwrap();
        assert!(report.check_ok);
        assert!(report.devmap_differing.is_empty());
        assert!(report.other_differing.is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_checks_devcouncil_only_skills_and_detects_drift() {
        let root = scratch("verify-devcouncil-only");
        install_skills(
            &root,
            &[".claude/skills", ".cursor/skills"],
            &[example("architecture", "Domain guidance")],
            false,
            false,
        )
        .unwrap();

        let clean = verify_receipt(&root).unwrap();
        assert!(clean.check_ok);
        assert!(clean.devmap_differing.is_empty());
        assert!(clean.other_differing.is_empty());

        fs::write(
            root.join(".claude/skills/architecture/SKILL.md"),
            "corrupted\n",
        )
        .unwrap();
        fs::remove_file(root.join(".cursor/skills/architecture/SKILL.md")).unwrap();

        let drifted = verify_receipt(&root).unwrap();
        assert!(!drifted.check_ok);
        assert!(drifted.devmap_differing.is_empty());
        assert_eq!(
            drifted.other_differing,
            vec![
                ".claude/skills/architecture/SKILL.md".to_string(),
                ".cursor/skills/architecture/SKILL.md".to_string(),
            ]
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_checks_custom_destination() {
        let root = scratch("verify-custom-dest");
        install_devmap_skills(&root, &["custom/skills"], false, false).unwrap();

        let clean = verify_receipt(&root).unwrap();
        assert!(clean.check_ok);
        assert!(clean.devmap_differing.is_empty());
        assert!(clean.other_differing.is_empty());

        fs::write(root.join("custom/skills/devmap/SKILL.md"), "edited\n").unwrap();
        let drifted = verify_receipt(&root).unwrap();
        assert!(!drifted.check_ok);
        assert_eq!(
            drifted.devmap_differing,
            vec!["custom/skills/devmap/SKILL.md".to_string()]
        );
        assert!(drifted.other_differing.is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_detects_upgraded_devmap_skill() {
        let root = scratch("verify-upgraded-devmap");
        let stale_body = b"---\nname: devmap\ndescription: Old version\n---\nold body\n";
        let rel = ".cursor/skills/devmap/SKILL.md";
        let target = root.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, stale_body).unwrap();
        let digest = sha256_hex(stale_body);
        fs::write(
            root.join(RECEIPT_REL),
            json!({"schema": 1, "files": { rel: digest }}).to_string(),
        )
        .unwrap();

        let report = verify_receipt(&root).unwrap();
        assert!(!report.check_ok);
        assert_eq!(report.devmap_differing, vec![rel.to_string()]);
        assert!(report.other_differing.is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_separates_devmap_and_other_drift() {
        let root = scratch("verify-mixed");
        install_devmap_skills(&root, &[".agents/skills"], false, false).unwrap();
        install_skills(
            &root,
            &[".agents/skills"],
            &[example("security-review", "Domain guidance")],
            false,
            false,
        )
        .unwrap();

        fs::write(root.join(".agents/skills/devmap-impact/SKILL.md"), "x\n").unwrap();
        fs::write(root.join(".agents/skills/security-review/SKILL.md"), "y\n").unwrap();

        let report = verify_receipt(&root).unwrap();
        assert!(!report.check_ok);
        assert_eq!(
            report.devmap_differing,
            vec![".agents/skills/devmap-impact/SKILL.md".to_string()]
        );
        assert_eq!(
            report.other_differing,
            vec![".agents/skills/security-review/SKILL.md".to_string()]
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_receipt_rejects_corrupt_receipt_invalid_path_and_oversized_file() {
        let root = scratch("verify-corrupt");
        fs::write(root.join(RECEIPT_REL), "{broken").unwrap();
        assert!(verify_receipt(&root).is_err());

        let digest = sha256_hex(b"ok");
        fs::write(
            root.join(RECEIPT_REL),
            json!({"schema": 1, "files": { "../escape/SKILL.md": digest }}).to_string(),
        )
        .unwrap();
        assert!(verify_receipt(&root).is_err());

        let oversized_rel = ".agents/skills/big/SKILL.md";
        let oversized = root.join(oversized_rel);
        fs::create_dir_all(oversized.parent().unwrap()).unwrap();
        fs::File::create(&oversized)
            .unwrap()
            .set_len((SKILL_FILE_LIMIT + 1) as u64)
            .unwrap();
        fs::write(
            root.join(RECEIPT_REL),
            json!({"schema": 1, "files": { oversized_rel: digest }}).to_string(),
        )
        .unwrap();
        assert!(verify_receipt(&root).is_err());

        #[cfg(unix)]
        {
            let link_root = scratch("verify-symlink");
            let outside = link_root.join("outside.md");
            fs::write(&outside, "secret\n").unwrap();
            let repo = link_root.join("repo");
            fs::create_dir_all(repo.join(".agents/skills/sym")).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join(".agents/skills/sym/SKILL.md")).unwrap();
            fs::write(
                repo.join(RECEIPT_REL),
                json!({"schema": 1, "files": { ".agents/skills/sym/SKILL.md": sha256_hex(b"secret\n") }}).to_string(),
            )
            .unwrap();
            assert!(verify_receipt(&repo).is_err());
            fs::remove_dir_all(&link_root).ok();
        }

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn retire_plugin_skills_removes_unmodified_and_prunes_receipt() {
        let root = scratch("retire-clean");
        install_devmap_skills(&root, &[".claude/skills", ".cursor/skills"], false, false).unwrap();
        let report = retire_plugin_skills(&root, &[".claude/skills"], false).unwrap();
        assert_eq!(report.retired.len(), PLUGIN_SKILLS.len());
        assert!(report.kept.is_empty());
        for (name, _) in PLUGIN_SKILLS {
            assert!(!root
                .join(".claude/skills")
                .join(name)
                .join("SKILL.md")
                .exists());
            assert!(root
                .join(".cursor/skills")
                .join(name)
                .join("SKILL.md")
                .is_file());
        }
        let receipt: Value =
            serde_json::from_slice(&fs::read(root.join(RECEIPT_REL)).unwrap()).unwrap();
        let files = receipt["files"].as_object().unwrap();
        for (name, _) in PLUGIN_SKILLS {
            assert!(!files.contains_key(&format!(".claude/skills/{name}/SKILL.md")));
            assert!(files.contains_key(&format!(".cursor/skills/{name}/SKILL.md")));
        }
        assert!(!root.join(LOCK_REL).exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn retire_plugin_skills_preserves_modified_and_unowned_skills() {
        let root = scratch("retire-preserve");
        install_devmap_skills(&root, &[".claude/skills"], false, false).unwrap();
        // Locally modify one installed skill.
        let modified = root.join(".claude/skills/devmap/SKILL.md");
        fs::write(&modified, "locally modified content\n").unwrap();
        // Remove receipt entry for another skill so it is unowned.
        let receipt_path = root.join(RECEIPT_REL);
        let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt["files"]
            .as_object_mut()
            .unwrap()
            .remove(".claude/skills/devmap-impact/SKILL.md");
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();

        let report = retire_plugin_skills(&root, &[".claude/skills"], false).unwrap();
        assert_eq!(report.retired.len(), PLUGIN_SKILLS.len() - 2);
        assert_eq!(report.kept.len(), 2);
        assert_eq!(
            fs::read_to_string(&modified).unwrap(),
            "locally modified content\n"
        );
        assert!(root.join(".claude/skills/devmap-impact/SKILL.md").is_file());
        assert!(!root
            .join(".claude/skills/devmap-debugging/SKILL.md")
            .exists());
        fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn retire_plugin_skills_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let root = scratch("retire-symlink");
        let outside = scratch("retire-symlink-outside");
        let victim = outside.join("victim.md");
        fs::write(&victim, "do not touch").unwrap();
        let skill_dir = root.join(".claude/skills/devmap");
        fs::create_dir_all(&skill_dir).unwrap();
        symlink(&victim, skill_dir.join("SKILL.md")).unwrap();

        let find_err = find_duplicate_plugin_skills(&root, &[".claude/skills"]).unwrap_err();
        assert!(
            find_err.to_string().contains("symlink"),
            "unexpected error: {find_err}"
        );
        let retire_err = retire_plugin_skills(&root, &[".claude/skills"], false).unwrap_err();
        assert!(
            retire_err.to_string().contains("symlink"),
            "unexpected error: {retire_err}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch");
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn refresh_devmap_skills_is_receipt_scoped_and_ignores_unrecorded_dirs() {
        let root = scratch("refresh-receipt-scoped");
        // Missing receipt -> no-op, no receipt created.
        let empty = refresh_devmap_skills_with_plugin_status(&root, &[], false, false, false)
            .expect("missing receipt should succeed");
        assert!(empty.check_ok);
        assert_eq!(empty.matched, 0);
        assert!(empty.written.is_empty());
        assert!(!root.join(RECEIPT_REL).exists());

        // Install DevMap skills only into .cursor/skills, and a custom domain skill into .agents/skills.
        install_devmap_skills(&root, &[".cursor/skills"], false, false).unwrap();
        let domain = vec![Skill {
            name: "my-domain-skill".to_string(),
            content: b"domain skill body\n".to_vec(),
        }];
        install_skills(&root, &[".agents/skills"], &domain, false, false).unwrap();

        // Create an unrelated .claude/skills directory on disk that is not in the receipt.
        fs::create_dir_all(root.join(".claude/skills/user-authored")).unwrap();
        fs::write(
            root.join(".claude/skills/user-authored/SKILL.md"),
            "user content\n",
        )
        .unwrap();

        // Simulate a stale DevMap skill file whose receipt hash matches the old body.
        let stale_rel = ".cursor/skills/devmap/SKILL.md";
        let stale_path = root.join(stale_rel);
        let old_body = b"old devmap skill content\n";
        fs::write(&stale_path, old_body).unwrap();
        let receipt_path = root.join(RECEIPT_REL);
        let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt["files"][stale_rel] = Value::String(sha256_hex(old_body));
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();

        // Refresh should update only the stale recorded DevMap skill under .cursor/skills.
        let report =
            refresh_devmap_skills_with_plugin_status(&root, &[], false, false, false).unwrap();
        assert!(report.check_ok);
        assert_eq!(report.matched, PLUGIN_SKILLS.len());
        assert_eq!(report.written.len(), 1);
        assert!(report.written[0].ends_with("devmap/SKILL.md"));
        assert!(report.notes.is_empty());

        // Unrecorded .claude/skills and .agents/skills must not receive DevMap skills.
        assert!(!root.join(".claude/skills/devmap/SKILL.md").exists());
        assert!(!root.join(".agents/skills/devmap/SKILL.md").exists());
        assert_eq!(
            fs::read_to_string(root.join(".claude/skills/user-authored/SKILL.md")).unwrap(),
            "user content\n"
        );
        // Domain skill in receipt and on disk must remain untouched.
        assert_eq!(
            fs::read_to_string(root.join(".agents/skills/my-domain-skill/SKILL.md")).unwrap(),
            "domain skill body\n"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refresh_devmap_skills_skips_claude_skills_when_plugin_is_enabled() {
        let root = scratch("refresh-plugin-skip");
        install_devmap_skills(&root, &[".claude/skills", ".cursor/skills"], false, false).unwrap();

        // Remove the .claude/skills copy (as if retired) and make .cursor/skills stale.
        let claude_skill = root.join(".claude/skills/devmap/SKILL.md");
        fs::remove_file(&claude_skill).unwrap();

        let cursor_rel = ".cursor/skills/devmap/SKILL.md";
        let cursor_skill = root.join(cursor_rel);
        let old_body = b"old cursor skill\n";
        fs::write(&cursor_skill, old_body).unwrap();
        let receipt_path = root.join(RECEIPT_REL);
        let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt["files"][cursor_rel] = Value::String(sha256_hex(old_body));
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();

        // With Claude plugin enabled, .claude/skills must be skipped and not re-created,
        // while .cursor/skills is refreshed.
        let report =
            refresh_devmap_skills_with_plugin_status(&root, &[], false, false, true).unwrap();
        assert!(report.check_ok);
        assert_eq!(report.matched, PLUGIN_SKILLS.len());
        assert_eq!(report.written.len(), 1);
        assert!(report.written[0].ends_with(".cursor/skills/devmap/SKILL.md"));
        assert!(
            !claude_skill.exists(),
            ".claude/skills must not be recreated"
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains(".claude/skills") && n.contains("Claude plugin")),
            "expected note about skipping .claude/skills, got: {:?}",
            report.notes
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn default_destinations_cover_every_host_skill_destination() {
        for host in crate::integrate::Host::all() {
            for dest in host.skill_destinations() {
                assert!(
                    DEFAULT_DESTINATIONS.contains(dest),
                    "DEFAULT_DESTINATIONS is missing `{dest}` required by host `{}`",
                    host.as_str()
                );
            }
        }
    }
}
