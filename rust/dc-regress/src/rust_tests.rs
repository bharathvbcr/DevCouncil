//! Shared Rust test widening for `blast` and `affected`.
//!
//! Call-graph walks miss two classes of Rust tests:
//! 1. **Inline tests** (`#[cfg(test)]` / `#[test]`) inside a changed `.rs` file.
//! 2. **Binary integration tests** (`tests/*.rs`, `tests/*/main.rs`, or explicit
//!    `[[test]]` targets) of any crate in the repository that builds a binary
//!    and is built from the changed crate, however many path dependencies lie
//!    between them and whether or not they share a Cargo workspace.
//!
//! The manifests decide the second class, so this module reads them as Cargo
//! does (membership, `exclude`, `package.workspace`, inherited and patched
//! dependencies). A crate Cargo itself refuses to build is left out silently,
//! because none of its tests can run. A crate the changed crate's workspace
//! *excludes* is left out too, but named, because its tests can.
//!
//! What is read from is a [`RustTree`]: `blast` answers about a commit and reads
//! [`CommitTree`] through bounded git reads; `affected` answers about the
//! indexed working tree and supplies its own. Read or parse failures never abort
//! the base report: they leave base results intact and return diagnostic gaps to
//! record in `unavailable`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::ops::Bound;
use std::path::Path;

use crate::blast::{AffectedTestFile, AffectedTestReason};
use crate::blob::BlobReader;
use crate::history::{commit_oid, run_git};

/// Depth of the deeper fallback walk for a changed Rust file whose initial
/// inbound walk found zero tests.
pub const DEEP_WALK: u32 = 16;

/// Maximum stdout bytes accepted from `git ls-tree -r -z`, whose entries carry
/// a mode, a type and an object id beside each path.
const LS_TREE_OUTPUT_CAP: usize = 64 * 1024 * 1024;

/// Maximum number of `Cargo.toml` manifests read per widening pass.
const MAX_MANIFESTS: usize = 2_048;

/// Maximum byte size of a single `Cargo.toml` manifest parsed.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Steps the `[workspace].members` glob matcher may take in one widening pass.
///
/// The patterns come from the repository. Matching one is linear in pattern
/// times path, but a manifest can hold very many of them, and nothing else here
/// bounds how long comparing them all takes.
const MAX_GLOB_STEPS: u64 = 20_000_000;

/// Links followed from a committed `Cargo.toml` before it counts as unreadable.
const MAX_LINK_HOPS: usize = 8;

/// Names listed in one gap before the rest are only counted.
const GAP_SAMPLE: usize = 3;

/// Result of widening Rust tests over one tree.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WidenOutcome {
    /// Additional test files to merge into the base test list.
    pub added: Vec<AffectedTestFile>,
    /// Non-fatal read/parse/listing gaps that must be surfaced in `unavailable`.
    pub gaps: Vec<String>,
    /// Changed Rust files the tree does not hold, whose inline tests are
    /// therefore unknown. Not a gap by itself: a caller may already have said
    /// that nothing by that name exists.
    pub absent: Vec<String>,
}

/// A tree the widening reads manifests and sources from.
pub trait RustTree {
    /// Every file in the tree, relative to its root.
    fn files(&self) -> Result<BTreeSet<String>, String>;
    /// The text of `path`, bounded in size and time.
    fn read(&self, path: &str) -> Result<String, String>;
    /// Whether the tree starts where the repository does. When it does not,
    /// manifests above it are out of sight.
    fn is_whole_repository(&self) -> bool;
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
    /// True when `path` leads out of the tree, so what it names is not read.
    outside: bool,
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
    /// `package.workspace`: the manifest naming this package's workspace root,
    /// when it is not found by walking up. `Some(None)` leads out of the tree.
    workspace_pointer: Option<Option<String>>,
    /// True when this manifest has a `[workspace]` table.
    has_workspace: bool,
    /// `[workspace].members` patterns (relative to `dir`).
    workspace_members: Vec<String>,
    /// `[workspace].exclude` patterns (relative to `dir`).
    workspace_exclude: Vec<String>,
    /// `[workspace.dependencies]` entries keyed by dependency name.
    workspace_deps: BTreeMap<String, WorkspaceDep>,
    /// Directories `[patch.*]` and `[replace]` put in place of a dependency.
    patch_dirs: BTreeSet<String>,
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
    for key in [
        "dependencies",
        "dev-dependencies",
        "dev_dependencies",
        "build-dependencies",
        "build_dependencies",
    ] {
        let Some(entries) = table.get(key).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, spec) in entries {
            let explicit_package = spec
                .get("package")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            let path = spec.get("path").and_then(toml::Value::as_str);
            let path_dir = path.and_then(|rel| normalize_rel_path(pkg_dir, rel));
            let outside = path.is_some() && path_dir.is_none();
            let workspace = spec
                .get("workspace")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            into.push(DepRef {
                key: dep_key.clone(),
                explicit_package,
                path_dir,
                workspace,
                outside,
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

/// Directories `[patch.<source>]` and `[replace]` entries point at.
fn parse_patch_dirs(table: &toml::Table, dir: &str) -> BTreeSet<String> {
    let patches = table
        .get("patch")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(toml::Table::values);
    patches
        .chain(table.get("replace"))
        .filter_map(toml::Value::as_table)
        .flat_map(toml::Table::values)
        .filter_map(|spec| spec.get("path").and_then(toml::Value::as_str))
        .filter_map(|rel| normalize_rel_path(dir, rel))
        .collect()
}

/// Every `Cargo.toml` in the tree: what each says, and why the rest say nothing.
#[derive(Debug, Default)]
struct Manifests {
    parsed: BTreeMap<String, ManifestInfo>,
    /// Manifests that are not TOML, with the parser's reason. Cargo refuses
    /// these too, so one matters only where the change depends on it.
    malformed: BTreeMap<String, String>,
}

/// Parse all `Cargo.toml` manifests keyed by manifest path.
fn parse_manifests(manifests: &[(String, String)], files: &BTreeSet<String>) -> Manifests {
    let mut parsed = BTreeMap::new();
    let mut malformed = BTreeMap::new();
    for (path, text) in manifests {
        let table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(err) => {
                malformed.insert(path.clone(), err.message().to_string());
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

        let workspace_pointer = package_table
            .and_then(|pkg| pkg.get("workspace"))
            .and_then(toml::Value::as_str)
            .map(|rel| normalize_rel_path(&dir, rel).map(|root| dir_to_manifest_path(&root)));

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

        let patch_dirs = parse_patch_dirs(&table, &dir);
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
                workspace_pointer,
                has_workspace,
                workspace_members,
                workspace_exclude,
                workspace_deps,
                patch_dirs,
                dependencies,
                builds_binary,
                autotests,
                explicit_tests,
            },
        );
    }
    Manifests { parsed, malformed }
}

/// The files of `files` that start with `prefix`, found without visiting others.
fn starting_with<'a>(
    files: &'a BTreeSet<String>,
    prefix: &'a str,
) -> impl Iterator<Item = &'a String> {
    files
        .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .take_while(move |file| file.starts_with(prefix))
}

fn has_auto_bin_target(pkg_dir: &str, files: &BTreeSet<String>) -> bool {
    if files.contains(&join(pkg_dir, "src/main.rs")) {
        return true;
    }
    let bin_prefix = join(pkg_dir, "src/bin/");
    let found = starting_with(files, &bin_prefix).any(|file| {
        let rest = &file[bin_prefix.len()..];
        rest.ends_with(".rs")
            && match rest.split_once('/') {
                None => true,
                Some((_, tail)) => tail == "main.rs",
            }
    });
    found
}

/// One token of a glob path segment.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobChar {
    Exact(char),
    /// `?`
    One,
    /// `*`
    Many,
    /// `[a-z]`, or `[!a-z]` when `negated`.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

/// One path segment of a glob.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobSegment {
    /// `**`: any number of segments, none included.
    AnyDepth,
    Name(Vec<GlobChar>),
}

fn compile_segment(segment: &str) -> GlobSegment {
    if segment == "**" {
        return GlobSegment::AnyDepth;
    }
    let chars: Vec<char> = segment.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '?' => out.push(GlobChar::One),
            '*' => out.push(GlobChar::Many),
            '[' => {
                let negated = chars.get(at + 1) == Some(&'!');
                let first = at + 1 + usize::from(negated);
                // A `]` straight after the opening is a member of the class.
                let close = (first + 1..chars.len()).find(|&i| chars[i] == ']');
                if let Some(close) = close {
                    let mut ranges = Vec::new();
                    let mut i = first;
                    while i < close {
                        if i + 2 < close && chars[i + 1] == '-' {
                            ranges.push((chars[i], chars[i + 2]));
                            i += 3;
                        } else {
                            ranges.push((chars[i], chars[i]));
                            i += 1;
                        }
                    }
                    out.push(GlobChar::Class { negated, ranges });
                    at = close;
                } else {
                    out.push(GlobChar::Exact('['));
                }
            }
            other => out.push(GlobChar::Exact(other)),
        }
        at += 1;
    }
    GlobSegment::Name(out)
}

/// Work left for glob matching. Once it is spent every match answers no, and
/// the caller has to say so.
struct GlobSteps(u64);

impl GlobSteps {
    fn spend(&mut self) -> bool {
        self.spend_many(1)
    }

    fn spend_many(&mut self, steps: usize) -> bool {
        self.0 = self
            .0
            .saturating_sub(u64::try_from(steps).unwrap_or(u64::MAX));
        self.0 > 0
    }
}

/// Match `text` against `pattern`, where `any` marks a pattern element standing
/// for any run and `one` compares a single element.
///
/// Only the latest run is ever retried, because an earlier one gains nothing
/// from growing once a later one has been reached. That bounds the work by
/// pattern times text however many runs there are, where trying each run's every
/// length in turn is exponential in them.
fn wildcard_match<P, T>(
    pattern: &[P],
    text: &[T],
    steps: &mut GlobSteps,
    any: impl Fn(&P) -> bool,
    mut one: impl FnMut(&P, &T, &mut GlobSteps) -> bool,
) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        if !steps.spend() {
            return false;
        }
        if pattern.get(p).is_some_and(&any) {
            p += 1;
            retry = Some((p, t));
        } else if pattern
            .get(p)
            .is_some_and(|item| one(item, &text[t], steps))
        {
            p += 1;
            t += 1;
        } else if let Some((after, from)) = retry {
            p = after;
            t = from + 1;
            retry = Some((after, t));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(any)
}

fn glob_segment_match(pattern: &[GlobChar], text: &str, steps: &mut GlobSteps) -> bool {
    let text: Vec<char> = text.chars().collect();
    wildcard_match(
        pattern,
        &text,
        steps,
        |item| *item == GlobChar::Many,
        |item, &c, steps| match item {
            GlobChar::Exact(want) => *want == c,
            GlobChar::One => true,
            GlobChar::Many => false,
            // A class can be as long as the manifest, so it costs what it holds.
            GlobChar::Class { negated, ranges } => {
                steps.spend_many(ranges.len())
                    && ranges.iter().any(|&(low, high)| low <= c && c <= high) != *negated
            }
        },
    )
}

fn glob_path_match(pattern: &[GlobSegment], candidate: &str, steps: &mut GlobSteps) -> bool {
    let candidate: Vec<&str> = candidate.split('/').filter(|s| !s.is_empty()).collect();
    wildcard_match(
        pattern,
        &candidate,
        steps,
        |item| *item == GlobSegment::AnyDepth,
        |item, segment, steps| match item {
            GlobSegment::AnyDepth => false,
            GlobSegment::Name(name) => glob_segment_match(name, segment, steps),
        },
    )
}

/// `dir` and every directory above it, up to the root (`""`).
fn self_and_ancestors(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |dir| match dir.rsplit_once('/') {
        Some((parent, _)) => Some(parent),
        None if dir.is_empty() => None,
        None => Some(""),
    })
}

/// A workspace root's `members` and `exclude`, resolved against its directory.
struct WorkspaceRules<'a> {
    dir: &'a str,
    /// `members` as written, each one directory or a glob's text.
    member_dirs: BTreeSet<String>,
    member_globs: Vec<Vec<GlobSegment>>,
    excluded_dirs: BTreeSet<String>,
}

impl<'a> WorkspaceRules<'a> {
    fn new(ws: &'a ManifestInfo) -> Self {
        let resolve = |entries: &[String]| -> BTreeSet<String> {
            entries
                .iter()
                .filter_map(|entry| normalize_rel_path(&ws.dir, entry))
                .collect()
        };
        let member_dirs = resolve(&ws.workspace_members);
        let member_globs = member_dirs
            .iter()
            .filter(|entry| entry.contains(['*', '?', '[']))
            .map(|entry| entry.split('/').map(compile_segment).collect())
            .collect();
        let mut excluded_dirs = resolve(&ws.workspace_exclude);
        excluded_dirs.remove("");
        Self {
            dir: &ws.dir,
            member_dirs,
            member_globs,
            excluded_dirs,
        }
    }

    /// Cargo's rule: `exclude` entries are directories, never globs, and one
    /// does not apply below a directory `members` spells out.
    fn excludes(&self, dir: &str) -> bool {
        dir != self.dir
            && self_and_ancestors(dir).any(|d| self.excluded_dirs.contains(d))
            && !self_and_ancestors(dir).any(|d| self.member_dirs.contains(d))
    }

    /// Whether `members` names `dir` and `exclude` does not take it out again.
    fn lists(&self, dir: &str, steps: &mut GlobSteps) -> bool {
        !self.excludes(dir)
            && (self.member_dirs.contains(dir)
                || self
                    .member_globs
                    .iter()
                    .any(|glob| glob_path_match(glob, dir, steps)))
    }
}

/// Compute the set of member manifest paths belonging to workspace `ws_path`.
fn workspace_member_manifests(
    ws_path: &str,
    ws: &ManifestInfo,
    rules: &WorkspaceRules<'_>,
    manifests: &BTreeMap<String, ManifestInfo>,
    steps: &mut GlobSteps,
) -> BTreeSet<String> {
    let mut members: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();

    if ws.package_name.is_some() {
        members.insert(ws_path.to_string());
        queue.push(ws_path.to_string());
    }

    // Explicit `workspace.members`. A member outside the root's directory has
    // to point back at it.
    for (mpath, info) in manifests {
        if info.package_name.is_none() || info.has_workspace {
            continue;
        }
        let points_here = info
            .workspace_pointer
            .as_ref()
            .is_some_and(|root| root.as_deref() == Some(ws_path));
        if (points_here || within(&info.dir, &ws.dir))
            && rules.lists(&info.dir, steps)
            && members.insert(mpath.clone())
        {
            queue.push(mpath.clone());
        }
    }

    // Implicit members: path dependencies of members (inherited from
    // `[workspace.dependencies]` included) that lie in the root's directory,
    // are not excluded, and declare no `[workspace]` of their own.
    while let Some(cur) = queue.pop().and_then(|path| manifests.get(&path)) {
        for dep in &cur.dependencies {
            let Some(target_dir) = dependency_dir(dep, Some(ws)) else {
                continue;
            };
            let target_manifest = dir_to_manifest_path(target_dir);
            let Some(target) = manifests.get(&target_manifest) else {
                continue;
            };
            if target.package_name.is_some()
                && !target.has_workspace
                && within(&target.dir, &ws.dir)
                && !rules.excludes(&target.dir)
                && members.insert(target_manifest.clone())
            {
                queue.push(target_manifest);
            }
        }
    }

    members
}

/// The directory `dep` is built from, when its manifest or the workspace root
/// it inherits from gives one.
fn dependency_dir<'a>(dep: &'a DepRef, root: Option<&'a ManifestInfo>) -> Option<&'a str> {
    dep.path_dir.as_deref().or_else(|| {
        let inherited = root
            .filter(|_| dep.workspace)?
            .workspace_deps
            .get(&dep.key)?;
        inherited.path_dir.as_deref()
    })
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

/// Where Cargo would build a package from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Home {
    /// The workspace with this root manifest.
    Workspace(String),
    /// On its own, as a package outside every workspace.
    Alone,
    /// Nowhere: it sits in a workspace that does not list it, which Cargo
    /// reports as "believes it's in a workspace when it's not". It can still be
    /// a path dependency of a package elsewhere, and then inherits from the
    /// workspace with this root manifest.
    Refused(String),
}

/// How the packages of a tree are grouped and which are built from which.
struct PackageGraph<'a> {
    manifests: &'a Manifests,
    /// Rules of every workspace root, by manifest path.
    rules: BTreeMap<&'a str, WorkspaceRules<'a>>,
    homes: BTreeMap<&'a str, Home>,
    /// Manifest path to the manifest paths it is built from. A target may be
    /// malformed; it is then a dead end worth reporting.
    dependencies: BTreeMap<&'a str, BTreeSet<String>>,
    /// [`Self::dependencies`] turned round.
    users: BTreeMap<String, Vec<&'a str>>,
    /// Packages depending on something out of the tree's sight.
    out_of_sight: BTreeSet<&'a str>,
    globs_exhausted: bool,
}

impl<'a> PackageGraph<'a> {
    fn new(manifests: &'a Manifests) -> Self {
        let parsed = &manifests.parsed;
        let mut steps = GlobSteps(MAX_GLOB_STEPS);
        let mut rules = BTreeMap::new();
        let mut members: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (path, info) in parsed.iter().filter(|(_, info)| info.has_workspace) {
            let own = WorkspaceRules::new(info);
            members.insert(
                path,
                workspace_member_manifests(path, info, &own, parsed, &mut steps),
            );
            rules.insert(path.as_str(), own);
        }
        let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (path, info) in parsed {
            if let Some(name) = &info.package_name {
                by_name.entry(name).or_default().push(path);
            }
        }
        let mut graph = Self {
            manifests,
            rules,
            homes: BTreeMap::new(),
            dependencies: BTreeMap::new(),
            users: BTreeMap::new(),
            out_of_sight: BTreeSet::new(),
            globs_exhausted: false,
        };
        for (path, info) in parsed
            .iter()
            .filter(|(_, info)| info.package_name.is_some())
        {
            let home = graph.home_of(path, info, &members);
            graph.link(path, info, &home, &members, &by_name);
            graph.homes.insert(path, home);
        }
        graph.globs_exhausted = steps.0 == 0;
        graph
    }

    fn home_of(
        &self,
        path: &str,
        info: &ManifestInfo,
        members: &BTreeMap<&str, BTreeSet<String>>,
    ) -> Home {
        if info.has_workspace {
            return Home::Workspace(path.to_string());
        }
        let holds = |root: &str| members.get(root).is_some_and(|m| m.contains(path));
        if let Some(pointer) = &info.workspace_pointer {
            return match pointer {
                Some(root) if holds(root) => Home::Workspace(root.clone()),
                Some(root) if self.manifests.parsed.contains_key(root) => {
                    Home::Refused(root.clone())
                }
                _ => Home::Alone,
            };
        }
        let mut refused = None;
        for dir in self_and_ancestors(&info.dir) {
            let root = dir_to_manifest_path(dir);
            if holds(&root) {
                return Home::Workspace(root);
            }
            if refused.is_none()
                && self
                    .rules
                    .get(root.as_str())
                    .is_some_and(|rules| !rules.excludes(&info.dir))
            {
                refused = Some(root);
            }
        }
        refused.map_or(Home::Alone, Home::Refused)
    }

    /// Record what the package at `path` is built from.
    fn link(
        &mut self,
        path: &'a str,
        info: &'a ManifestInfo,
        home: &Home,
        members: &BTreeMap<&str, BTreeSet<String>>,
        by_name: &BTreeMap<&str, Vec<&str>>,
    ) {
        let parsed = &self.manifests.parsed;
        let root = match home {
            Home::Workspace(root) | Home::Refused(root) => parsed.get(root),
            Home::Alone => None,
        };
        let mates = match home {
            Home::Workspace(root) => members.get(root.as_str()),
            Home::Alone | Home::Refused(_) => None,
        };
        let mut targets = BTreeSet::new();
        for dep in &info.dependencies {
            if let Some(dir) = dependency_dir(dep, root) {
                let target = dir_to_manifest_path(dir);
                if parsed.contains_key(&target) || self.manifests.malformed.contains_key(&target) {
                    targets.insert(target);
                    continue;
                }
            }
            if dep.outside || (dep.workspace && root.is_none()) {
                self.out_of_sight.insert(path);
            }
            // A version requirement is met by the registry unless a workspace
            // mate of that name is patched in.
            let inherited = root
                .filter(|_| dep.workspace)
                .and_then(|root| root.workspace_deps.get(&dep.key));
            let name = dep
                .explicit_package
                .as_deref()
                .or_else(|| inherited.map(|dep| dep.package_name.as_str()))
                .unwrap_or(&dep.key);
            for candidate in by_name.get(name).into_iter().flatten() {
                if mates.is_some_and(|mates| mates.contains(*candidate)) {
                    targets.insert((*candidate).to_string());
                }
            }
        }
        // A patch also reaches a member through registry crates, whose own
        // dependencies are not in the tree to read.
        let patches = root.filter(|_| mates.is_some()).unwrap_or(info);
        for dir in &patches.patch_dirs {
            let target = dir_to_manifest_path(dir);
            if parsed.contains_key(&target) && target != path {
                targets.insert(target);
            }
        }
        for target in &targets {
            self.users.entry(target.clone()).or_default().push(path);
        }
        self.dependencies.insert(path, targets);
    }

    /// `owner` and every package built from it, however indirectly.
    fn built_from(&self, owner: &'a str) -> BTreeSet<&'a str> {
        let mut reached = BTreeSet::from([owner]);
        let mut queue = vec![owner];
        while let Some(current) = queue.pop() {
            for user in self.users.get(current).into_iter().flatten() {
                if reached.insert(user) {
                    queue.push(user);
                }
            }
        }
        reached
    }

    /// Whether Cargo refuses to build the package at `path` by itself.
    fn is_refused(&self, path: &str) -> bool {
        matches!(self.homes.get(path), Some(Home::Refused(_)))
    }

    /// Whether the workspace `owner` is built in excludes the package at `path`.
    fn is_excluded_for(&self, owner: &str, path: &str) -> bool {
        let Some(Home::Workspace(root)) = self.homes.get(owner) else {
            return false;
        };
        let (Some(rules), Some(info)) = (
            self.rules.get(root.as_str()),
            self.manifests.parsed.get(path),
        ) else {
            return false;
        };
        rules.excludes(&info.dir)
    }
}

/// Return integration test targets for a single package, respecting `[[test]]`
/// and `autotests = false`, and excluding helper modules under `tests/`.
fn package_integration_test_targets(
    pkg: &ManifestInfo,
    files: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();

    // 1. Explicit `[[test]]` targets.
    for explicit in &pkg.explicit_tests {
        if let Some(rel_path) = explicit.path.as_deref() {
            if let Some(normalized) = normalize_rel_path(&pkg.dir, rel_path) {
                if files.contains(&normalized) {
                    targets.insert(normalized);
                }
            }
        } else if let Some(name) = explicit.name.as_deref() {
            let direct = join(&pkg.dir, &format!("tests/{name}.rs"));
            let nested = join(&pkg.dir, &format!("tests/{name}/main.rs"));
            if files.contains(&direct) {
                targets.insert(direct);
            } else if files.contains(&nested) {
                targets.insert(nested);
            }
        }
    }

    // 2. Auto-discovered Cargo integration test targets when `autotests != false`:
    //    only `tests/<name>.rs` and `tests/<subdir>/main.rs`.
    if pkg.autotests {
        let tests_prefix = join(&pkg.dir, "tests/");
        for f in starting_with(files, &tests_prefix) {
            let rest = &f[tests_prefix.len()..];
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

/// Binary integration tests a change needs, and what is known to be missing.
#[derive(Debug, Default)]
struct BinaryTests {
    tests: BTreeSet<String>,
    gaps: Vec<String>,
}

/// `what: a; b; c; and 4 more`, so that a repository full of broken fixtures
/// costs one line.
fn sampled(what: &str, items: &BTreeSet<String>) -> String {
    let mut shown: Vec<&str> = items.iter().take(GAP_SAMPLE).map(String::as_str).collect();
    let more = format!("and {} more", items.len().saturating_sub(GAP_SAMPLE));
    if items.len() > GAP_SAMPLE {
        shown.push(&more);
    }
    format!("rust test widening: {what}: {}", shown.join("; "))
}

/// Integration test targets of the binary crates built from any changed Rust
/// file's crate.
fn binary_tests(
    manifests: &Manifests,
    files: &BTreeSet<String>,
    changed: &[String],
    whole_repository: bool,
) -> BinaryTests {
    let graph = PackageGraph::new(manifests);
    let mut out = BinaryTests::default();
    let mut involved: BTreeSet<&str> = BTreeSet::new();
    let mut left_out: BTreeSet<String> = BTreeSet::new();

    let changed: Vec<&String> = changed.iter().filter(|p| p.ends_with(".rs")).collect();
    let owners: BTreeSet<&str> = changed
        .iter()
        .filter_map(|path| owner_manifest(&manifests.parsed, path))
        .collect();
    for owner in owners {
        let reached = graph.built_from(owner);
        for &path in &reached {
            let Some(pkg) = manifests.parsed.get(path).filter(|pkg| pkg.builds_binary) else {
                continue;
            };
            if path != owner && graph.is_refused(path) {
                continue;
            }
            let tests = package_integration_test_targets(pkg, files);
            if path != owner && graph.is_excluded_for(owner, path) {
                if !tests.is_empty() {
                    left_out.insert(format!("{path} ({} test file(s))", tests.len()));
                }
                continue;
            }
            out.tests.extend(tests);
        }
        involved.extend(reached);
    }

    if !left_out.is_empty() {
        out.gaps.push(sampled(
            "crates excluded from the workspace are built from this change and their tests are not listed",
            &left_out,
        ));
    }
    out.gaps
        .extend(report_gaps(&graph, &involved, &changed, whole_repository));
    out
}

/// What the manifests leave unknown about a change that involves the packages
/// `involved`.
fn report_gaps(
    graph: &PackageGraph<'_>,
    involved: &BTreeSet<&str>,
    changed: &[&String],
    whole_repository: bool,
) -> Vec<String> {
    let mut gaps = Vec::new();
    let mut steps = GlobSteps(MAX_GLOB_STEPS);
    let unparsed = malformed_that_matter(graph, involved, changed, &mut steps);
    if !unparsed.is_empty() {
        gaps.push(sampled(
            "manifests this change may depend on did not parse",
            &unparsed,
        ));
    }
    if !whole_repository {
        let hidden: BTreeSet<String> = graph
            .out_of_sight
            .iter()
            .filter(|path| !graph.is_refused(path))
            .map(|path| (*path).to_string())
            .collect();
        if !hidden.is_empty() {
            gaps.push(sampled(
                "manifests depend on something above the indexed directory",
                &hidden,
            ));
        }
    }
    if graph.globs_exhausted || steps.0 == 0 {
        gaps.push(
            "rust test widening: matching [workspace] member globs took too long; members may be missing"
                .to_string(),
        );
    }
    gaps
}

/// The malformed manifests that could stand between the change and a test.
///
/// A repository may hold any number of manifests that are not TOML: templates,
/// and fixtures broken on purpose. Cargo builds nothing from one, so it hides a
/// test only when something this change involves is meant to be built with it.
fn malformed_that_matter(
    graph: &PackageGraph<'_>,
    involved: &BTreeSet<&str>,
    changed: &[&String],
    steps: &mut GlobSteps,
) -> BTreeSet<String> {
    let mut needed: BTreeSet<&str> = BTreeSet::new();
    for (path, targets) in &graph.dependencies {
        if !graph.is_refused(path) {
            needed.extend(targets.iter().map(String::as_str));
        }
    }
    let mut roots: BTreeSet<&str> = BTreeSet::new();
    for path in involved {
        if let Some(Home::Workspace(root)) = graph.homes.get(path) {
            roots.insert(root);
        }
        if let Some(Some(root)) = graph
            .manifests
            .parsed
            .get(*path)
            .and_then(|info| info.workspace_pointer.as_ref())
        {
            needed.insert(root);
        }
    }
    graph
        .manifests
        .malformed
        .iter()
        .filter(|(path, _)| {
            let dir = manifest_dir(path);
            needed.contains(path.as_str())
                || changed.iter().any(|file| within(file, &dir))
                || roots
                    .iter()
                    .filter_map(|root| graph.rules.get(root))
                    .any(|rules| rules.lists(&dir, steps))
        })
        .map(|(path, reason)| format!("{path}: {reason}"))
        .collect()
}

/// True when Rust source contains inline unit tests.
pub fn has_inline_tests(source: &str) -> bool {
    source.contains("#[cfg(test)]") || source.contains("#[test]")
}

/// One commit, read through git with bounded reads: never the working tree, so
/// neither a link nor a pipe left there can redirect or hang the caller.
pub struct CommitTree<'a> {
    program: &'a OsStr,
    repo: &'a Path,
    blobs: &'a BlobReader,
    rev: &'a str,
    /// Paths [`RustTree::files`] saw as links. A link's blob holds where it
    /// points, not what is there.
    links: RefCell<BTreeSet<String>>,
}

impl<'a> CommitTree<'a> {
    pub fn new(program: &'a OsStr, repo: &'a Path, blobs: &'a BlobReader, rev: &'a str) -> Self {
        Self {
            program,
            repo,
            blobs,
            rev,
            links: RefCell::default(),
        }
    }
}

impl RustTree for CommitTree<'_> {
    fn files(&self) -> Result<BTreeSet<String>, String> {
        let oid = commit_oid(self.program, self.repo, self.rev).map_err(|e| e.describe())?;
        let captured = run_git(
            self.program,
            self.repo,
            &["ls-tree", "-r", "-z", &oid],
            "git ls-tree",
            LS_TREE_OUTPUT_CAP,
        )
        .map_err(|e| e.describe())?;
        let mut files = BTreeSet::new();
        let mut links = self.links.borrow_mut();
        for entry in String::from_utf8_lossy(&captured.stdout).split('\0') {
            let Some((head, path)) = entry.split_once('\t') else {
                continue;
            };
            if head.starts_with("120000 ") {
                links.insert(path.to_string());
            } else if !head.contains(" blob ") {
                continue;
            }
            files.insert(path.to_string());
        }
        Ok(files)
    }

    fn read(&self, path: &str) -> Result<String, String> {
        let links = self.links.borrow();
        let mut path = path.to_string();
        for _ in 0..MAX_LINK_HOPS {
            let content = self
                .blobs
                .read(self.rev, &path)
                .map_err(|refusal| refusal.describe())?
                .content;
            if !links.contains(&path) {
                return Ok(content);
            }
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            path = normalize_rel_path(dir, &content)
                .ok_or_else(|| "it links out of the repository".to_string())?;
        }
        Err("it links through too many other links".to_string())
    }

    fn is_whole_repository(&self) -> bool {
        self.repo.join(".git").exists()
    }
}

/// Compute widened Rust tests for `changed` files at the indexed commit `rev`.
///
/// `gone` names the changed files the change itself took away. Their crates are
/// tested, and that `rev` does not hold them is no gap.
///
/// Never aborts on read/parse failures: keeps whatever tests were discovered
/// and records diagnostics in [`WidenOutcome::gaps`].
pub fn widen_at_commit(
    program: &OsStr,
    repo: &Path,
    blobs: &BlobReader,
    rev: &str,
    changed: &[String],
    gone: &BTreeSet<String>,
    depth: u32,
) -> WidenOutcome {
    let mut outcome = widen(&CommitTree::new(program, repo, blobs, rev), changed, depth);
    let absent: BTreeSet<String> = std::mem::take(&mut outcome.absent)
        .into_iter()
        .filter(|path| !gone.contains(path))
        .collect();
    if !absent.is_empty() {
        outcome.gaps.push(sampled(
            &format!("inline tests unknown for files not in {rev}"),
            &absent,
        ));
    }
    outcome
}

/// [`binary_tests`] over the manifests of `tree`.
fn tree_binary_tests(
    tree: &dyn RustTree,
    files: &BTreeSet<String>,
    changed: &[String],
) -> BinaryTests {
    let mut gaps = Vec::new();
    let manifest_paths: Vec<&String> = files
        .iter()
        .filter(|path| *path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
        .collect();
    if manifest_paths.len() > MAX_MANIFESTS {
        gaps.push(format!(
            "rust test widening: {} Cargo.toml manifests exceed cap ({MAX_MANIFESTS}); only first {MAX_MANIFESTS} read",
            manifest_paths.len()
        ));
    }
    let mut manifests: Vec<(String, String)> = Vec::new();
    // Unlike a malformed manifest, one that could not be read here may be one
    // Cargo reads well, so it always counts.
    let mut unread: BTreeSet<String> = BTreeSet::new();
    for path in manifest_paths.into_iter().take(MAX_MANIFESTS) {
        match tree.read(path) {
            Ok(content) if content.len() > MAX_MANIFEST_BYTES => {
                unread.insert(format!("{path}: exceeds {MAX_MANIFEST_BYTES} bytes"));
            }
            Ok(content) => manifests.push((path.clone(), content)),
            Err(reason) => {
                unread.insert(format!("{path}: {reason}"));
            }
        }
    }
    if !unread.is_empty() {
        gaps.push(sampled("could not read manifests", &unread));
    }
    let mut selected = binary_tests(
        &parse_manifests(&manifests, files),
        files,
        changed,
        tree.is_whole_repository(),
    );
    gaps.append(&mut selected.gaps);
    selected.gaps = gaps;
    selected
}

/// Compute widened Rust tests for `changed` files over `tree`.
pub fn widen(tree: &dyn RustTree, changed: &[String], depth: u32) -> WidenOutcome {
    let mut outcome = WidenOutcome::default();
    let rust_changed: Vec<&String> = changed.iter().filter(|p| p.ends_with(".rs")).collect();
    if rust_changed.is_empty() {
        return outcome;
    }

    let mut added: BTreeMap<String, (u32, AffectedTestReason)> = BTreeMap::new();

    // 1. Integration tests of every binary built from a changed crate.
    let files = match tree.files() {
        Ok(files) => {
            let selected = tree_binary_tests(tree, &files, changed);
            outcome.gaps.extend(selected.gaps);
            let distance = depth.saturating_add(1);
            for path in selected.tests {
                added.insert(path, (distance, AffectedTestReason::CargoBinaryIntegration));
            }
            Some(files)
        }
        Err(reason) => {
            outcome.gaps.push(format!(
                "rust test widening: could not list the tree: {reason}"
            ));
            None
        }
    };

    // 2. Inline tests in changed Rust files.
    let mut unread: BTreeSet<String> = BTreeSet::new();
    for path in rust_changed {
        if files.as_ref().is_some_and(|files| !files.contains(path)) {
            outcome.absent.push(path.clone());
            continue;
        }
        match tree.read(path) {
            Ok(source) => {
                if has_inline_tests(&source) {
                    // Distance 0 beats any binary-integration distance if the same file
                    // was also somehow listed.
                    added.insert(path.clone(), (0, AffectedTestReason::InlineTests));
                }
            }
            Err(reason) => {
                unread.insert(format!("{path}: {reason}"));
            }
        }
    }
    if !unread.is_empty() {
        outcome.gaps.push(sampled(
            "could not read changed files for inline tests",
            &unread,
        ));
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
    ) -> (Manifests, BTreeSet<String>, Vec<String>) {
        let files: BTreeSet<String> = strings(files).into_iter().collect();
        let owned: Vec<(String, String)> = manifests
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let manifests = parse_manifests(&owned, &files);
        let gaps = manifests
            .malformed
            .iter()
            .map(|(path, reason)| format!("{path}: {reason}"))
            .collect();
        (manifests, files, gaps)
    }

    fn black_box_tests(
        manifests: &Manifests,
        files: &BTreeSet<String>,
        changed: &[String],
    ) -> BTreeSet<String> {
        binary_tests(manifests, files, changed, true).tests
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

        // `other` builds no binary and no binary contains it; prose belongs to no
        // crate's binary either.
        for unbuilt in ["crates/other/src/lib.rs", "README.txt.rs.md"] {
            let got = black_box_tests(&manifests, &files, &strings(&[unbuilt]));
            assert!(got.is_empty(), "{unbuilt}: {got:?}");
        }
        // The nearest package owns a file. These two directories have no manifest,
        // so they are the root package's, and not `core`'s or `other`'s.
        for unowned in ["crates/corex/src/lib.rs", "crates/otherx/src/lib.rs"] {
            let got = black_box_tests(&manifests, &files, &strings(&[unowned]));
            assert_eq!(
                got.into_iter().collect::<Vec<_>>(),
                ["tests/cli.rs"],
                "{unowned}"
            );
        }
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

    /// Selected tests and reported gaps for one changed file.
    fn select(
        manifests: &[(&str, &str)],
        files: &[&str],
        changed: &str,
    ) -> (Vec<String>, Vec<String>) {
        let (manifests, files, _) = parse_fixture(manifests, files);
        let out = binary_tests(&manifests, &files, &strings(&[changed]), true);
        (out.tests.into_iter().collect(), out.gaps)
    }

    const CLI_ON_CORE: &str =
        "[package]\nname = 'cli'\n[dependencies]\ncore1 = { path = '../core' }\n";
    const CORE: &str = "[package]\nname = 'core1'\n";

    /// Each `**` used to multiply the work: twelve took half a minute.
    #[test]
    fn a_member_glob_of_many_double_stars_is_matched_in_bounded_time() {
        let deep = vec!["d"; 40].join("/");
        let root = format!(
            "[workspace]\nmembers = ['{}zzz', '{}*a*a*a*a*b']\n",
            "**/".repeat(20),
            "*/**/".repeat(10)
        );
        let started = std::time::Instant::now();
        let (tests, gaps) = select(
            &[
                ("Cargo.toml", root.as_str()),
                (&format!("{deep}/Cargo.toml"), CORE),
            ],
            &[&format!("{deep}/src/lib.rs")],
            &format!("{deep}/src/lib.rs"),
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(tests.is_empty() && gaps.is_empty(), "{tests:?} {gaps:?}");
    }

    #[test]
    fn running_out_of_glob_steps_is_reported() {
        let root = format!("[workspace]\nmembers = ['{}']\n", "*a".repeat(200));
        let name = "a".repeat(150);
        let (manifests, _, _) = parse_fixture(
            &[("Cargo.toml", &root), (&format!("{name}/Cargo.toml"), CORE)],
            &[],
        );
        let rules = WorkspaceRules::new(&manifests.parsed["Cargo.toml"]);
        let mut steps = GlobSteps(100);
        assert!(!rules.lists(&name, &mut steps));
        assert_eq!(steps.0, 0);

        let mut graph = PackageGraph::new(&manifests);
        assert!(!graph.globs_exhausted, "a real budget is enough here");
        graph.globs_exhausted = true;
        let gaps = report_gaps(&graph, &BTreeSet::new(), &[], true);
        assert!(gaps.iter().any(|g| g.contains("globs")), "{gaps:?}");
    }

    /// One class as long as the manifest, tried at every character of a name.
    #[test]
    fn a_long_glob_class_spends_what_it_holds() {
        let glob = vec![compile_segment(&format!("*[{}]", "b".repeat(1_000)))];
        let mut steps = GlobSteps(MAX_GLOB_STEPS);
        assert!(!glob_path_match(&glob, &"a".repeat(100), &mut steps));
        assert!(MAX_GLOB_STEPS - steps.0 >= 100_000, "{}", steps.0);
        assert!(!glob_path_match(
            &glob,
            &"a".repeat(100),
            &mut GlobSteps(50_000)
        ));
    }

    #[test]
    fn member_globs_follow_cargo() {
        let matches = |pattern: &str, path: &str| {
            let glob: Vec<GlobSegment> = pattern.split('/').map(compile_segment).collect();
            glob_path_match(&glob, path, &mut GlobSteps(MAX_GLOB_STEPS))
        };
        for (pattern, path, want) in [
            ("crates/*", "crates/a", true),
            ("crates/*", "crates/a/b", false),
            ("crates/**", "crates/a/b", true),
            ("**/cli", "a/b/cli", true),
            ("**/cli", "cli", true),
            ("**/x/**/cli", "a/x/b/x/cli", true),
            ("**/x/**/cli", "a/b/cli", false),
            ("a/**/b/c", "a/b/b/c", true),
            ("lib-?", "lib-a", true),
            ("lib-?", "lib-", false),
            ("*-core-*", "x-core-core-y", true),
            ("lib-[ab]", "lib-b", true),
            ("lib-[ab]", "lib-c", false),
            ("lib-[!a-c]", "lib-d", true),
            ("lib-[!a-c]", "lib-b", false),
            ("lib-[", "lib-[", true),
        ] {
            assert_eq!(matches(pattern, path), want, "{pattern} on {path}");
        }
    }

    /// Two crates tied by a path and no `[workspace]` anywhere: Cargo builds
    /// `cli` from `core`, and its tests run the changed code.
    #[test]
    fn a_binary_built_from_the_change_without_a_workspace_is_selected() {
        let files = [
            "core/src/lib.rs",
            "mid/src/lib.rs",
            "cli/src/main.rs",
            "cli/tests/e2e.rs",
            "far/src/main.rs",
            "far/tests/far.rs",
        ];
        let (tests, gaps) = select(
            &[
                ("core/Cargo.toml", CORE),
                ("cli/Cargo.toml", CLI_ON_CORE),
                (
                    "mid/Cargo.toml",
                    "[package]\nname = 'mid'\n[dependencies]\nc = { path = '../core' }\n",
                ),
                // A workspace of its own, two steps away.
                (
                    "far/Cargo.toml",
                    "[workspace]\n[package]\nname = 'far'\n[dependencies]\nmid = { path = '../mid' }\n",
                ),
            ],
            &files,
            "core/src/lib.rs",
        );
        assert_eq!(tests, ["cli/tests/e2e.rs", "far/tests/far.rs"]);
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    #[test]
    fn package_workspace_names_a_root_that_is_not_above() {
        let (tests, gaps) = select(
            &[
                (
                    "ws/Cargo.toml",
                    "[workspace]\nmembers = ['../core', '../cli']\n[workspace.dependencies]\nshared = { path = '../core', package = 'core1' }\n",
                ),
                (
                    "core/Cargo.toml",
                    "[package]\nname = 'core1'\nworkspace = '../ws'\n",
                ),
                (
                    "cli/Cargo.toml",
                    "[package]\nname = 'cli'\nworkspace = '../ws'\n[dependencies]\nshared.workspace = true\n",
                ),
            ],
            &["core/src/lib.rs", "cli/src/main.rs", "cli/tests/e2e.rs"],
            "core/src/lib.rs",
        );
        assert_eq!(tests, ["cli/tests/e2e.rs"]);
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    /// Checked against `cargo metadata`: `helper` cannot be built by itself, as
    /// its workspace does not list it, but `app` builds it as a dependency, and
    /// what it inherits is read from that workspace all the same.
    #[test]
    fn an_unlisted_crate_still_inherits_what_it_passes_on() {
        let (tests, gaps) = select(
            &[
                (
                    "root/Cargo.toml",
                    "[workspace]\nmembers = ['core']\n[workspace.dependencies]\ncore1 = { path = 'core' }\n",
                ),
                ("root/core/Cargo.toml", CORE),
                (
                    "root/helper/Cargo.toml",
                    "[package]\nname = 'helper'\n[dependencies]\ncore1.workspace = true\n",
                ),
                (
                    "app/Cargo.toml",
                    "[package]\nname = 'app'\n[dependencies]\nhelper = { path = '../root/helper' }\n",
                ),
            ],
            &[
                "root/core/src/lib.rs",
                "root/helper/src/main.rs",
                "root/helper/tests/never.rs",
                "app/src/main.rs",
                "app/tests/run.rs",
            ],
            "root/core/src/lib.rs",
        );
        assert_eq!(tests, ["app/tests/run.rs"]);
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    #[test]
    fn a_patched_dependency_is_followed_across_workspaces() {
        let (tests, gaps) = select(
            &[
                ("core/Cargo.toml", CORE),
                (
                    "app/Cargo.toml",
                    "[workspace]\n[package]\nname = 'app'\n[dependencies]\ncore1 = '1'\n[patch.crates-io]\ncore1 = { path = '../core' }\n",
                ),
            ],
            &["core/src/lib.rs", "app/src/main.rs", "app/tests/run.rs"],
            "core/src/lib.rs",
        );
        assert_eq!(tests, ["app/tests/run.rs"]);
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    /// Checked against `cargo metadata`: a directory `members` spells out is a
    /// member whatever `exclude` says, and `exclude` takes no globs.
    #[test]
    fn exclude_yields_to_a_literal_member_and_is_never_a_glob() {
        let cli = "[package]\nname = 'cli'\n[dependencies]\ncore1 = { path = '../../core' }\n";
        let files = [
            "core/src/lib.rs",
            "crates/cli/src/main.rs",
            "crates/cli/tests/e2e.rs",
        ];
        for root in [
            "[workspace]\nmembers = ['crates/cli', 'core']\nexclude = ['crates']\n",
            "[workspace]\nmembers = ['crates/*', 'core']\nexclude = ['crates/c*']\n",
        ] {
            let (tests, gaps) = select(
                &[
                    ("Cargo.toml", root),
                    ("core/Cargo.toml", CORE),
                    ("crates/cli/Cargo.toml", cli),
                ],
                &files,
                "core/src/lib.rs",
            );
            assert_eq!(tests, ["crates/cli/tests/e2e.rs"], "{root}");
            assert!(gaps.is_empty(), "{root}: {gaps:?}");
        }
    }

    /// An excluded crate's tests are left out by design, but they do run the
    /// changed code, so the list is not complete without them.
    #[test]
    fn an_excluded_crate_with_tests_is_named_and_passed_through() {
        let (tests, gaps) = select(
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = ['core', 'cli']\nexclude = ['demo', 'fuzz']\n",
                ),
                ("core/Cargo.toml", CORE),
                (
                    "demo/Cargo.toml",
                    "[package]\nname = 'demo'\n[dependencies]\ncore1 = { path = '../core' }\n",
                ),
                // Excluded and built from the change, but it has no tests to miss.
                (
                    "fuzz/Cargo.toml",
                    "[package]\nname = 'fuzz'\n[dependencies]\ncore1 = { path = '../core' }\n",
                ),
                // In the workspace, and reaches the change only through `demo`.
                (
                    "cli/Cargo.toml",
                    "[package]\nname = 'cli'\n[dependencies]\ndemo = { path = '../demo' }\n",
                ),
            ],
            &[
                "core/src/lib.rs",
                "demo/src/main.rs",
                "demo/tests/demo.rs",
                "fuzz/src/main.rs",
                "cli/src/main.rs",
                "cli/tests/e2e.rs",
            ],
            "core/src/lib.rs",
        );
        assert_eq!(tests, ["cli/tests/e2e.rs"]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("demo/Cargo.toml (1 test file(s))"));
        assert!(!gaps[0].contains("fuzz"));
    }

    #[test]
    fn a_broken_manifest_is_a_gap_only_where_the_change_depends_on_it() {
        let root = "[workspace]\nmembers = ['core', 'cli', 'crates/*']\nexclude = ['crates/off']\n";
        let files = ["core/src/lib.rs", "cli/src/main.rs", "cli/tests/e2e.rs"];
        let broken = |path: &'static str, cli: &str, changed: &str| {
            let (_, gaps) = select(
                &[
                    ("Cargo.toml", root),
                    ("core/Cargo.toml", CORE),
                    ("cli/Cargo.toml", cli),
                    (path, "[package\nname = {{ name }}"),
                ],
                &files,
                changed,
            );
            gaps
        };
        let lib = "core/src/lib.rs";
        for unrelated in [
            "x/Cargo.toml",
            "tests/fixtures/bad/Cargo.toml",
            "crates/off/Cargo.toml",
        ] {
            let gaps = broken(unrelated, CLI_ON_CORE, lib);
            assert!(gaps.is_empty(), "{unrelated}: {gaps:?}");
        }
        // A member, a path dependency of a member, and the changed file's own.
        let on_vendor = "[package]\nname = 'cli'\n[dependencies]\nv = { path = '../vendor/v' }\n";
        for (path, cli, changed) in [
            ("crates/a/Cargo.toml", CLI_ON_CORE, lib),
            ("vendor/v/Cargo.toml", on_vendor, lib),
            ("x/Cargo.toml", CLI_ON_CORE, "x/src/lib.rs"),
        ] {
            let gaps = broken(path, cli, changed);
            assert_eq!(gaps.len(), 1, "{path}: {gaps:?}");
            assert!(gaps[0].contains(path), "{gaps:?}");
        }
    }

    #[test]
    fn many_broken_members_make_one_gap() {
        let paths: Vec<String> = (0..50)
            .map(|i| format!("crates/c{i:02}/Cargo.toml"))
            .collect();
        let mut manifests = vec![
            (
                "Cargo.toml",
                "[workspace]\nmembers = ['crates/*', 'core']\n",
            ),
            ("core/Cargo.toml", CORE),
        ];
        manifests.extend(paths.iter().map(|path| (path.as_str(), "[package")));
        let (_, gaps) = select(&manifests, &["core/src/lib.rs"], "core/src/lib.rs");
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("and 47 more"), "{gaps:?}");
    }

    #[test]
    fn a_workspace_root_above_the_indexed_directory_is_a_gap() {
        let (manifests, files, _) = parse_fixture(
            &[
                ("core/Cargo.toml", CORE),
                (
                    "cli/Cargo.toml",
                    "[package]\nname = 'cli'\n[dependencies]\ncore1.workspace = true\n",
                ),
            ],
            &["core/src/lib.rs", "cli/src/main.rs", "cli/tests/e2e.rs"],
        );
        let changed = strings(&["core/src/lib.rs"]);
        let gaps = binary_tests(&manifests, &files, &changed, false).gaps;
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("cli/Cargo.toml"), "{gaps:?}");
        // With nothing above it, Cargo has no such root either.
        assert!(binary_tests(&manifests, &files, &changed, true)
            .gaps
            .is_empty());
    }
}
