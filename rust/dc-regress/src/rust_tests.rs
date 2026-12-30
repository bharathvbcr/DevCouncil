//! Shared Rust test widening for `blast` and `affected`.
//!
//! Call-graph walks miss two classes of Rust tests:
//! 1. **Inline tests** (`#[cfg(test)]` / `#[test]`) inside a changed `.rs` file.
//! 2. **Binary integration tests** (`tests/*.rs`, `tests/*/main.rs`, or explicit
//!    `[[test]]` targets) of any crate in the **same Cargo workspace** that
//!    builds a binary and transitively depends on a changed crate.
//!
//! Every file listing and file read is taken at the **indexed commit** through
//! bounded git reads (`git ls-tree` and [`BlobReader`]), never live working-tree
//! disk reads, so symlinks, FIFOs, or stalled subprocesses cannot hang callers.
//! Read or parse failures never abort the base report: they leave base results
//! intact and return diagnostic gaps to record in `unavailable`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use crate::blast::{AffectedTestFile, AffectedTestReason};
use crate::blob::BlobReader;
use crate::history::{commit_oid, run_git};

/// Depth of the deeper fallback walk for a changed Rust file whose initial
/// inbound walk found zero tests.
pub const DEEP_WALK: u32 = 16;

/// Maximum stdout bytes accepted from `git ls-tree -r -z --name-only`.
const LS_TREE_OUTPUT_CAP: usize = 16 * 1024 * 1024;

/// Maximum number of `Cargo.toml` manifests read per widening pass.
const MAX_MANIFESTS: usize = 2_048;

/// Maximum byte size of a single `Cargo.toml` manifest parsed.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Result of widening Rust tests at an indexed commit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WidenOutcome {
    /// Additional test files to merge into the base test list.
    pub added: Vec<AffectedTestFile>,
    /// Non-fatal read/parse/listing gaps that must be surfaced in `unavailable`.
    pub gaps: Vec<String>,
}

/// A dependency declared in `[workspace.dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceDep {
    /// Real package name (`package = "..."` or the dependency table key).
    package_name: String,
    /// Normalized repository-relative directory if `path = "..."` was set.
    path_dir: Option<String>,
}

/// A dependency declared by a package manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DepRef {
    /// Key as written in the member's dependency table.
    key: String,
    /// Explicit `package = "..."` override on the member dependency, if any.
    explicit_package: Option<String>,
    /// Normalized repository-relative directory if `path = "..."` was set.
    path_dir: Option<String>,
    /// True when `workspace = true` was set on the member dependency.
    workspace: bool,
}

/// An explicit `[[test]]` target declared in `Cargo.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplicitTestTarget {
    name: Option<String>,
    path: Option<String>,
}

/// Parsed metadata for a single `Cargo.toml` keyed by its repository-relative
/// manifest path (e.g. `"Cargo.toml"`, `"crates/core/Cargo.toml"`).
#[derive(Debug, Clone)]
struct ManifestInfo {
    /// Repository-relative directory (`""` for the root `Cargo.toml`).
    dir: String,
    /// `[package].name` when this manifest defines a package.
    package_name: Option<String>,
    /// True when this manifest has a `[workspace]` table.
    has_workspace: bool,
    /// `[workspace].members` patterns (relative to `dir`).
    workspace_members: Vec<String>,
    /// `[workspace].exclude` patterns (relative to `dir`).
    workspace_exclude: Vec<String>,
    /// `[workspace.dependencies]` entries keyed by dependency name.
    workspace_deps: BTreeMap<String, WorkspaceDep>,
    /// Package-level dependencies (including dev, build, and target-specific).
    dependencies: Vec<DepRef>,
    /// Whether this package builds at least one binary target.
    builds_binary: bool,
    /// Whether Cargo auto-discovers integration tests under `tests/`.
    autotests: bool,
    /// Explicit `[[test]]` declarations.
    explicit_tests: Vec<ExplicitTestTarget>,
}

fn within(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn join(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_string()
    } else if rest.is_empty() {
        dir.to_string()
    } else {
        format!("{dir}/{rest}")
    }
}

/// Normalize a relative path `rel` resolved against repository-relative `base_dir`.
/// Returns `None` if the normalized path would escape above the repository root.
fn normalize_rel_path(base_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if !base_dir.is_empty() {
        for seg in base_dir.split('/') {
            if !seg.is_empty() && seg != "." {
                parts.push(seg);
            }
        }
    }
    let rel = rel.replace('\\', "/");
    if rel.starts_with('/') {
        return None;
    }
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn manifest_dir(manifest_path: &str) -> String {
    manifest_path
        .strip_suffix("Cargo.toml")
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string()
}

fn dir_to_manifest_path(dir: &str) -> String {
    join(dir, "Cargo.toml")
}

/// Collect package-level dependency entries from a manifest or target table.
fn collect_dep_refs(table: &toml::Table, pkg_dir: &str, into: &mut Vec<DepRef>) {
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(entries) = table.get(key).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, spec) in entries {
            let explicit_package = spec
                .get("package")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            let path_dir = spec
                .get("path")
                .and_then(toml::Value::as_str)
                .and_then(|rel| normalize_rel_path(pkg_dir, rel));
            let workspace = spec
                .get("workspace")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            into.push(DepRef {
                key: dep_key.clone(),
                explicit_package,
                path_dir,
                workspace,
            });
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            collect_dep_refs(target, pkg_dir, into);
        }
    }
}

/// Parse `[workspace.dependencies]` from a workspace table.
fn parse_workspace_deps(ws_table: &toml::Table, ws_dir: &str) -> BTreeMap<String, WorkspaceDep> {
    let mut out = BTreeMap::new();
    let Some(deps) = ws_table.get("dependencies").and_then(toml::Value::as_table) else {
        return out;
    };
    for (dep_key, spec) in deps {
        let package_name = spec
            .get("package")
            .and_then(toml::Value::as_str)
            .unwrap_or(dep_key)
            .to_string();
        let path_dir = spec
            .get("path")
            .and_then(toml::Value::as_str)
            .and_then(|rel| normalize_rel_path(ws_dir, rel));
        out.insert(
            dep_key.clone(),
            WorkspaceDep {
                package_name,
                path_dir,
            },
        );
    }
    out
}

fn string_array(table: &toml::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Parse all `Cargo.toml` manifests keyed by manifest path.
/// Invalid manifests are recorded in `gaps` instead of aborting.
fn parse_manifests(
    manifests: &[(String, String)],
    files: &[String],
    gaps: &mut Vec<String>,
) -> BTreeMap<String, ManifestInfo> {
    let mut parsed = BTreeMap::new();
    for (path, text) in manifests {
        let table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(err) => {
                gaps.push(format!("rust test widening: failed to parse {path}: {err}"));
                continue;
            }
        };
        let dir = manifest_dir(path);
        let package_table = table.get("package").and_then(toml::Value::as_table);
        let package_name = package_table
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .map(str::to_string);
        let autotests = package_table
            .and_then(|pkg| pkg.get("autotests"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(true);
        let autobins = package_table
            .and_then(|pkg| pkg.get("autobins"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(true);

        let workspace_table = table.get("workspace").and_then(toml::Value::as_table);
        let has_workspace = workspace_table.is_some();
        let workspace_members = workspace_table
            .map(|ws| string_array(ws, "members"))
            .unwrap_or_default();
        let workspace_exclude = workspace_table
            .map(|ws| string_array(ws, "exclude"))
            .unwrap_or_default();
        let workspace_deps = workspace_table
            .map(|ws| parse_workspace_deps(ws, &dir))
            .unwrap_or_default();

        let mut dependencies = Vec::new();
        collect_dep_refs(&table, &dir, &mut dependencies);

        let explicit_bins = table
            .get("bin")
            .and_then(toml::Value::as_array)
            .is_some_and(|bins| !bins.is_empty());
        let builds_binary = if package_name.is_some() {
            explicit_bins || (autobins && has_auto_bin_target(&dir, files))
        } else {
            false
        };

        let explicit_tests = table
            .get("test")
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(toml::Value::as_table)
                    .map(|t| ExplicitTestTarget {
                        name: t
                            .get("name")
                            .and_then(toml::Value::as_str)
                            .map(str::to_string),
                        path: t
                            .get("path")
                            .and_then(toml::Value::as_str)
                            .map(str::to_string),
                    })
                    .collect()
            })
            .unwrap_or_default();

        parsed.insert(
            path.clone(),
            ManifestInfo {
                dir,
                package_name,
                has_workspace,
                workspace_members,
                workspace_exclude,
                workspace_deps,
                dependencies,
                builds_binary,
                autotests,
                explicit_tests,
            },
        );
    }
    parsed
}

fn has_auto_bin_target(pkg_dir: &str, files: &[String]) -> bool {
    let main = join(pkg_dir, "src/main.rs");
    let bin_prefix = join(pkg_dir, "src/bin/");
    files.iter().any(|f| {
        if *f == main {
            return true;
        }
        let Some(rest) = f.strip_prefix(&bin_prefix) else {
            return false;
        };
        if !rest.ends_with(".rs") {
            return false;
        }
        match rest.split_once('/') {
            None => true,
            Some((_, tail)) => tail == "main.rs",
        }
    })
}

/// Match a single path segment against a Cargo glob pattern supporting `*` and `?`.
fn glob_segment_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match a path against a Cargo workspace member/exclude glob pattern.
fn glob_path_match(pattern: &str, candidate: &str) -> bool {
    let p_segs: Vec<&str> = pattern
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let c_segs: Vec<&str> = candidate
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    glob_segments_match(&p_segs, &c_segs)
}

fn glob_segments_match(pattern: &[&str], candidate: &[&str]) -> bool {
    if pattern.is_empty() {
        return candidate.is_empty();
    }
    if pattern[0] == "**" {
        if glob_segments_match(&pattern[1..], candidate) {
            return true;
        }
        return !candidate.is_empty() && glob_segments_match(pattern, &candidate[1..]);
    }
    if candidate.is_empty() {
        return false;
    }
    glob_segment_match(pattern[0], candidate[0])
        && glob_segments_match(&pattern[1..], &candidate[1..])
}

/// True if `candidate_dir` (relative to repo root) is excluded by `ws`.
fn is_excluded_by_workspace(ws: &ManifestInfo, candidate_dir: &str) -> bool {
    if candidate_dir == ws.dir {
        return false;
    }
    for pat in &ws.workspace_exclude {
        let Some(full_pat) = normalize_rel_path(&ws.dir, pat) else {
            continue;
        };
        if full_pat.is_empty() {
            continue;
        }
        if glob_path_match(&full_pat, candidate_dir) || within(candidate_dir, &full_pat) {
            return true;
        }
    }
    false
}

/// True if `candidate_dir` (relative to repo root) matches `ws.workspace_members`.
fn matches_workspace_members(ws: &ManifestInfo, candidate_dir: &str) -> bool {
    for pat in &ws.workspace_members {
        let Some(full_pat) = normalize_rel_path(&ws.dir, pat) else {
            continue;
        };
        if glob_path_match(&full_pat, candidate_dir) {
            return true;
        }
    }
    false
}

/// Compute the set of member manifest paths belonging to workspace `ws_manifest_path`.
fn workspace_member_manifests(
    ws_manifest_path: &str,
    manifests: &BTreeMap<String, ManifestInfo>,
) -> BTreeSet<String> {
    let Some(ws) = manifests.get(ws_manifest_path) else {
        return BTreeSet::new();
    };
    let mut members: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();

    if ws.package_name.is_some() {
        members.insert(ws_manifest_path.to_string());
        queue.push(ws_manifest_path.to_string());
    }

    // Explicit `workspace.members` globs.
    for (mpath, info) in manifests {
        if mpath == ws_manifest_path || info.package_name.is_none() || info.has_workspace {
            continue;
        }
        if is_excluded_by_workspace(ws, &info.dir) {
            continue;
        }
        if matches_workspace_members(ws, &info.dir) && members.insert(mpath.clone()) {
            queue.push(mpath.clone());
        }
    }

    // Implicit workspace members: non-excluded path dependencies of members
    // (including path dependencies inherited from `[workspace.dependencies]`)
    // that do not declare their own `[workspace]`.
    while let Some(cur_path) = queue.pop() {
        let Some(cur) = manifests.get(&cur_path) else {
            continue;
        };
        for dep in &cur.dependencies {
            let target_dir = dep.path_dir.as_deref().or_else(|| {
                if dep.workspace {
                    ws.workspace_deps
                        .get(&dep.key)
                        .and_then(|wd| wd.path_dir.as_deref())
                } else {
                    None
                }
            });
            let Some(target_dir) = target_dir else {
                continue;
            };
            let target_manifest = dir_to_manifest_path(target_dir);
            let Some(target_info) = manifests.get(&target_manifest) else {
                continue;
            };
            if target_info.package_name.is_none() || target_info.has_workspace {
                continue;
            }
            if is_excluded_by_workspace(ws, &target_info.dir) {
                continue;
            }
            if members.insert(target_manifest.clone()) {
                queue.push(target_manifest);
            }
        }
    }

    members
}

/// Find the owning package manifest path for `file_path` (the package whose
/// directory is the longest ancestor of `file_path`).
fn owner_manifest<'a>(
    manifests: &'a BTreeMap<String, ManifestInfo>,
    file_path: &str,
) -> Option<&'a str> {
    manifests
        .iter()
        .filter(|(_, info)| info.package_name.is_some() && within(file_path, &info.dir))
        .max_by_key(|(_, info)| info.dir.len())
        .map(|(path, _)| path.as_str())
}

/// Find the active Cargo workspace for `pkg_manifest_path` and return
/// `(optional_workspace_manifest_path, member_manifest_paths)`.
///
/// If `pkg_manifest_path` is a member of an ancestor `[workspace]` (or declares
/// `[workspace]` itself), that nearest enclosing workspace's member set is
/// returned. Otherwise `pkg_manifest_path` is treated as a standalone single-crate
/// workspace so out-of-workspace crates never bleed into or out of it.
fn active_workspace_for<'a>(
    pkg_manifest_path: &str,
    manifests: &'a BTreeMap<String, ManifestInfo>,
) -> (Option<&'a str>, BTreeSet<String>) {
    let Some(pkg) = manifests.get(pkg_manifest_path) else {
        return (None, BTreeSet::new());
    };

    // Candidate ancestor workspaces ordered nearest (longest dir) first.
    let mut ancestor_workspaces: Vec<(&'a str, usize)> = manifests
        .iter()
        .filter(|(_, info)| info.has_workspace && within(&pkg.dir, &info.dir))
        .map(|(path, info)| (path.as_str(), info.dir.len()))
        .collect();
    ancestor_workspaces.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    for (ws_path, _) in ancestor_workspaces {
        let members = workspace_member_manifests(ws_path, manifests);
        if members.contains(pkg_manifest_path) {
            return (Some(ws_path), members);
        }
    }

    // Standalone crate (not a member of any enclosing workspace).
    let mut single = BTreeSet::new();
    single.insert(pkg_manifest_path.to_string());
    (None, single)
}

/// Resolve all dependency targets of `pkg` within `workspace_members` (returning
/// target manifest paths).
fn resolved_workspace_deps(
    pkg: &ManifestInfo,
    ws_deps: Option<&BTreeMap<String, WorkspaceDep>>,
    workspace_members: &BTreeSet<String>,
    manifests: &BTreeMap<String, ManifestInfo>,
) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();
    for dep in &pkg.dependencies {
        let inherited = if dep.workspace {
            ws_deps.and_then(|map| map.get(&dep.key))
        } else {
            None
        };
        let path_dir = dep
            .path_dir
            .as_deref()
            .or_else(|| inherited.and_then(|w| w.path_dir.as_deref()));

        if let Some(target_dir) = path_dir {
            let target_manifest = dir_to_manifest_path(target_dir);
            if workspace_members.contains(&target_manifest) {
                targets.insert(target_manifest);
                continue;
            }
        }

        let real_name = dep
            .explicit_package
            .as_deref()
            .or_else(|| inherited.map(|w| w.package_name.as_str()))
            .unwrap_or(dep.key.as_str());

        for member_path in workspace_members {
            if let Some(member) = manifests.get(member_path) {
                if member.package_name.as_deref() == Some(real_name) {
                    targets.insert(member_path.clone());
                }
            }
        }
    }
    targets
}

/// Return integration test targets for a single package, respecting `[[test]]`
/// and `autotests = false`, and excluding helper modules under `tests/`.
fn package_integration_test_targets(
    pkg: &ManifestInfo,
    files: &[String],
    file_set: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();

    // 1. Explicit `[[test]]` targets.
    for explicit in &pkg.explicit_tests {
        if let Some(rel_path) = explicit.path.as_deref() {
            if let Some(normalized) = normalize_rel_path(&pkg.dir, rel_path) {
                if file_set.contains(normalized.as_str()) {
                    targets.insert(normalized);
                }
            }
        } else if let Some(name) = explicit.name.as_deref() {
            let direct = join(&pkg.dir, &format!("tests/{name}.rs"));
            let nested = join(&pkg.dir, &format!("tests/{name}/main.rs"));
            if file_set.contains(direct.as_str()) {
                targets.insert(direct);
            } else if file_set.contains(nested.as_str()) {
                targets.insert(nested);
            }
        }
    }

    // 2. Auto-discovered Cargo integration test targets when `autotests != false`:
    //    only `tests/<name>.rs` and `tests/<subdir>/main.rs`.
    if pkg.autotests {
        let tests_prefix = join(&pkg.dir, "tests/");
        for f in files {
            let Some(rest) = f.strip_prefix(&tests_prefix) else {
                continue;
            };
            if !rest.ends_with(".rs") {
                continue;
            }
            let is_target = match rest.split_once('/') {
                // `tests/<name>.rs`
                None => true,
                // `tests/<subdir>/main.rs` (only first-level subdir main.rs)
                Some((_, tail)) => tail == "main.rs",
            };
            if is_target {
                targets.insert(f.clone());
            }
        }
    }

    targets
}

/// Integration test targets of binary crates in the same active Cargo workspace
/// that transitively depend on any changed Rust file's crate.
fn black_box_tests(
    manifests: &BTreeMap<String, ManifestInfo>,
    files: &[String],
    changed: &[String],
) -> BTreeSet<String> {
    let file_set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut tests = BTreeSet::new();

    // Group changed Rust files by their owning package manifest path.
    let changed_owners: BTreeSet<&str> = changed
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .filter_map(|path| owner_manifest(manifests, path))
        .collect();

    for owner_path in changed_owners {
        let (ws_path, members) = active_workspace_for(owner_path, manifests);
        let ws_deps = ws_path
            .and_then(|p| manifests.get(p))
            .map(|m| &m.workspace_deps);

        // Precompute workspace-internal dependencies for every member of this workspace.
        let mut member_deps: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for member_path in &members {
            if let Some(member) = manifests.get(member_path) {
                member_deps.insert(
                    member_path.as_str(),
                    resolved_workspace_deps(member, ws_deps, &members, manifests),
                );
            }
        }

        // Reverse-dependency BFS strictly within `members`.
        let mut reached: BTreeSet<&str> = BTreeSet::new();
        reached.insert(owner_path);
        let mut queue: Vec<&str> = vec![owner_path];
        while let Some(cur) = queue.pop() {
            for (user_path, deps) in &member_deps {
                if deps.contains(cur) && reached.insert(*user_path) {
                    queue.push(*user_path);
                }
            }
        }

        for member_path in reached {
            if let Some(pkg) = manifests.get(member_path) {
                if pkg.builds_binary {
                    tests.extend(package_integration_test_targets(pkg, files, &file_set));
                }
            }
        }
    }

    tests
}

/// True when Rust source contains inline unit tests.
pub fn has_inline_tests(source: &str) -> bool {
    source.contains("#[cfg(test)]") || source.contains("#[test]")
}

/// List all tracked files at `rev` using a bounded `git ls-tree` call.
fn list_tree_files(program: &OsStr, repo: &Path, rev: &str) -> Result<Vec<String>, String> {
    let oid = commit_oid(program, repo, rev).map_err(|e| e.describe())?;
    let captured = run_git(
        program,
        repo,
        &["ls-tree", "-r", "-z", "--name-only", &oid],
        "git ls-tree",
        LS_TREE_OUTPUT_CAP,
    )
    .map_err(|e| e.describe())?;
    Ok(String::from_utf8_lossy(&captured.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// Compute widened Rust tests for `changed` files at the indexed commit `rev`.
///
/// Never aborts on read/parse failures: keeps whatever tests were discovered
/// and records diagnostics in [`WidenOutcome::gaps`].
pub fn widen_at_commit(
    program: &OsStr,
    repo: &Path,
    blobs: &BlobReader,
    rev: &str,
    changed: &[String],
    depth: u32,
) -> WidenOutcome {
    let mut outcome = WidenOutcome::default();
    let rust_changed: Vec<&String> = changed.iter().filter(|p| p.ends_with(".rs")).collect();
    if rust_changed.is_empty() {
        return outcome;
    }

    let mut added: BTreeMap<String, (u32, AffectedTestReason)> = BTreeMap::new();

    // 1. Binary integration tests in the same active Cargo workspace.
    match list_tree_files(program, repo, rev) {
        Ok(files) => {
            let manifest_paths: Vec<&String> = files
                .iter()
                .filter(|path| *path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
                .collect();
            if manifest_paths.len() > MAX_MANIFESTS {
                outcome.gaps.push(format!(
                    "rust test widening: {} Cargo.toml manifests exceed cap ({MAX_MANIFESTS}); only first {MAX_MANIFESTS} read",
                    manifest_paths.len()
                ));
            }
            let mut manifests: Vec<(String, String)> = Vec::new();
            for path in manifest_paths.into_iter().take(MAX_MANIFESTS) {
                match blobs.read(rev, path) {
                    Ok(resolved) => {
                        if resolved.content.len() > MAX_MANIFEST_BYTES {
                            outcome.gaps.push(format!(
                                "rust test widening: {path} exceeds {MAX_MANIFEST_BYTES} bytes"
                            ));
                            continue;
                        }
                        manifests.push((path.clone(), resolved.content));
                    }
                    Err(refusal) => {
                        outcome.gaps.push(format!(
                            "rust test widening: could not read {path} at {rev}: {}",
                            refusal.describe()
                        ));
                    }
                }
            }
            let parsed = parse_manifests(&manifests, &files, &mut outcome.gaps);
            let binary_tests = black_box_tests(&parsed, &files, changed);
            let dist = depth.saturating_add(1);
            for path in binary_tests {
                added.insert(path, (dist, AffectedTestReason::CargoBinaryIntegration));
            }
        }
        Err(reason) => {
            outcome.gaps.push(format!(
                "rust test widening: could not list tree at {rev}: {reason}"
            ));
        }
    }

    // 2. Inline tests in changed Rust files (read at the indexed commit).
    for path in rust_changed {
        match blobs.read(rev, path) {
            Ok(resolved) => {
                if has_inline_tests(&resolved.content) {
                    // Distance 0 beats any binary-integration distance if the same file
                    // was also somehow listed.
                    added.insert(path.clone(), (0, AffectedTestReason::InlineTests));
                }
            }
            Err(refusal) => {
                outcome.gaps.push(format!(
                    "rust test widening: could not read {path} at {rev} for inline tests: {}",
                    refusal.describe()
                ));
            }
        }
    }

    outcome.added = added
        .into_iter()
        .map(|(path, (distance, reason))| AffectedTestFile {
            path,
            distance,
            reason: Some(reason),
        })
        .collect();
    outcome
}

/// Merge widened tests into `tests`, preserving any test already reached by the
/// base call-graph walk (so base entries keep `reason: None` and their original
/// distance), and re-sort nearest first then alphabetically.
pub fn merge_widened_tests(tests: &mut Vec<AffectedTestFile>, added: Vec<AffectedTestFile>) {
    let held: BTreeSet<String> = tests.iter().map(|test| test.path.clone()).collect();
    tests.extend(added.into_iter().filter(|test| !held.contains(&test.path)));
    tests.sort_by(|a, b| a.distance.cmp(&b.distance).then(a.path.cmp(&b.path)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn parse_fixture(
        manifests: &[(&str, &str)],
        files: &[&str],
    ) -> (BTreeMap<String, ManifestInfo>, Vec<String>, Vec<String>) {
        let files = strings(files);
        let owned: Vec<(String, String)> = manifests
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let mut gaps = Vec::new();
        let parsed = parse_manifests(&owned, &files, &mut gaps);
        (parsed, files, gaps)
    }

    #[test]
    fn library_change_selects_workspace_binary_tests() {
        let (manifests, files, gaps) = parse_fixture(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\n[package]\nname = 'app'\n[target.'cfg(unix)'.dependencies]\nmid = { path = 'crates/mid' }\n",
                ),
                (
                    "crates/mid/Cargo.toml",
                    "[package]\nname = 'mid'\n[dependencies]\nalias = { package = 'core-lib', path = '../core' }\n",
                ),
                ("crates/core/Cargo.toml", "[package]\nname = 'core-lib'\n"),
                (
                    "crates/other/Cargo.toml",
                    "[package]\nname = 'other'\n[dependencies]\ncore-lib = '1'\n",
                ),
            ],
            &[
                "crates/core/src/lib.rs",
                "crates/other/src/lib.rs",
                "crates/other/tests/api.rs",
                "src/main.rs",
                "tests/cli.rs",
                "tests/data/input.txt",
            ],
        );
        assert!(gaps.is_empty(), "unexpected gaps: {gaps:?}");
        let got = black_box_tests(&manifests, &files, &strings(&["crates/core/src/lib.rs"]));
        assert_eq!(got.into_iter().collect::<Vec<_>>(), ["tests/cli.rs"]);

        // `other` depends on the library too, but builds no binary and no binary
        // contains it; prose belongs to no crate's binary either.
        for unbuilt in ["crates/other/src/lib.rs", "README.txt.rs.md"] {
            let got = black_box_tests(&manifests, &files, &strings(&[unbuilt]));
            assert!(got.is_empty(), "{unbuilt}: {got:?}");
        }
        // The nearest package owns a file: `crates/corex` has no manifest, so
        // it is the root package's and not `crates/core`'s.
        let got = black_box_tests(&manifests, &files, &strings(&["crates/corex/src/lib.rs"]));
        assert_eq!(got.into_iter().collect::<Vec<_>>(), ["tests/cli.rs"]);
    }

    #[test]
    fn manifest_path_keying_prevents_fixture_name_collision() {
        // A fixture manifest with the same package name `core-lib` must NOT
        // overwrite the real workspace package `crates/core/Cargo.toml`.
        let (manifests, files, gaps) = parse_fixture(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\n[package]\nname = 'app'\n[dependencies]\ncore-lib = { path = 'crates/core' }\n",
                ),
                ("crates/core/Cargo.toml", "[package]\nname = 'core-lib'\n"),
                // Sorts lexicographically AFTER `crates/core/Cargo.toml`!
                (
                    "tests/fixtures/fake/Cargo.toml",
                    "[package]\nname = 'core-lib'\n",
                ),
            ],
            &[
                "crates/core/src/lib.rs",
                "src/main.rs",
                "tests/cli.rs",
                "tests/fixtures/fake/src/lib.rs",
            ],
        );
        assert!(gaps.is_empty());
        let got = black_box_tests(&manifests, &files, &strings(&["crates/core/src/lib.rs"]));
        assert_eq!(got.into_iter().collect::<Vec<_>>(), ["tests/cli.rs"]);
    }

    #[test]
    fn workspace_dependencies_renames_are_resolved() {
        let (manifests, files, gaps) = parse_fixture(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nmy_alias = { package = 'real-core', path = 'crates/core' }\n",
                ),
                ("crates/core/Cargo.toml", "[package]\nname = 'real-core'\n"),
                (
                    "crates/cli/Cargo.toml",
                    "[package]\nname = 'cli-bin'\n[dependencies]\nmy_alias = { workspace = true }\n",
                ),
            ],
            &[
                "crates/core/src/lib.rs",
                "crates/cli/src/main.rs",
                "crates/cli/tests/e2e.rs",
            ],
        );
        assert!(gaps.is_empty());
        let got = black_box_tests(&manifests, &files, &strings(&["crates/core/src/lib.rs"]));
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            ["crates/cli/tests/e2e.rs"]
        );
    }

    #[test]
    fn respects_explicit_test_targets_autotests_false_and_skips_helpers() {
        let (manifests, files, gaps) = parse_fixture(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\n",
                ),
                ("crates/core/Cargo.toml", "[package]\nname = 'core'\n"),
                (
                    "crates/auto/Cargo.toml",
                    "[package]\nname = 'auto-bin'\n[dependencies]\ncore = { path = '../core' }\n",
                ),
                (
                    "crates/explicit/Cargo.toml",
                    "[package]\nname = 'explicit-bin'\nautotests = false\n[dependencies]\ncore = { path = '../core' }\n[[test]]\nname = 'custom'\npath = 'integration/run.rs'\n[[test]]\nname = 'by_name'\n",
                ),
            ],
            &[
                "crates/core/src/lib.rs",
                "crates/auto/src/main.rs",
                "crates/auto/tests/smoke.rs",
                "crates/auto/tests/suite/main.rs",
                "crates/auto/tests/common/mod.rs",
                "crates/auto/tests/suite/helper.rs",
                "crates/explicit/src/main.rs",
                "crates/explicit/integration/run.rs",
                "crates/explicit/tests/by_name.rs",
                "crates/explicit/tests/ignored_because_autotests_false.rs",
            ],
        );
        assert!(gaps.is_empty());
        let got: Vec<String> =
            black_box_tests(&manifests, &files, &strings(&["crates/core/src/lib.rs"]))
                .into_iter()
                .collect();
        assert_eq!(
            got,
            vec![
                "crates/auto/tests/smoke.rs",
                "crates/auto/tests/suite/main.rs",
                "crates/explicit/integration/run.rs",
                "crates/explicit/tests/by_name.rs",
            ]
        );
    }

    #[test]
    fn excludes_out_of_workspace_crates_like_snapbox_demo_trycmd() {
        let (manifests, files, gaps) = parse_fixture(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"examples/demo_trycmd\"]\n",
                ),
                ("crates/snapbox/Cargo.toml", "[package]\nname = 'snapbox'\n"),
                (
                    "crates/trycmd/Cargo.toml",
                    "[package]\nname = 'trycmd'\n[dependencies]\nsnapbox = { path = '../snapbox' }\n",
                ),
                // Out-of-workspace standalone example crate (both excluded AND own [workspace])
                (
                    "examples/demo_trycmd/Cargo.toml",
                    "[workspace]\n[package]\nname = 'demo_trycmd'\n[dependencies]\nsnapbox = { path = '../../crates/snapbox' }\n",
                ),
                // Also test an unreferenced sibling example crate not in `members`
                (
                    "examples/unlisted/Cargo.toml",
                    "[package]\nname = 'unlisted'\n[dependencies]\nsnapbox = { path = '../../crates/snapbox' }\n",
                ),
            ],
            &[
                "crates/snapbox/src/lib.rs",
                "crates/trycmd/src/main.rs",
                "crates/trycmd/tests/cli.rs",
                "examples/demo_trycmd/src/main.rs",
                "examples/demo_trycmd/tests/demo.rs",
                "examples/unlisted/src/main.rs",
                "examples/unlisted/tests/unlisted.rs",
            ],
        );
        assert!(gaps.is_empty());
        let got: Vec<String> =
            black_box_tests(&manifests, &files, &strings(&["crates/snapbox/src/lib.rs"]))
                .into_iter()
                .collect();
        assert_eq!(got, vec!["crates/trycmd/tests/cli.rs"]);
    }

    #[test]
    fn invalid_manifest_records_gap_without_dropping_valid_packages() {
        let (manifests, files, gaps) = parse_fixture(
            &[
                ("Cargo.toml", "[package]\nname = 'app'\n"),
                ("broken/Cargo.toml", "[package\nnot valid toml"),
            ],
            &["src/main.rs", "tests/cli.rs"],
        );
        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].contains("broken/Cargo.toml"));
        let got: Vec<String> = black_box_tests(&manifests, &files, &strings(&["src/main.rs"]))
            .into_iter()
            .collect();
        assert_eq!(got, vec!["tests/cli.rs"]);
    }
}
