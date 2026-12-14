//! Cross-repo org graph federation (`devmap federate status|impact|clones|dead`).
//!
//! Reads a declared multi-repo workspace manifest (`repos: [{name, root, db?}]`),
//! opens each sibling repository's SQLite store strictly read-only, refuses
//! symlinks / missing / damaged / schema-mismatched stores with explicit
//! per-repo `degraded_reason` rows (never pretending 0 callers!), and finds
//! cross-repo imports, calls, references, and namesake candidates for an
//! exported target symbol within a bounded completeness envelope.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{ensure, Context, Result};
use devmap_store::{Store, CURRENT_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};

use crate::workspace::WORKSPACE_VERSION;

/// Default maximum hits returned by [`federate_impact`].
pub const DEFAULT_FEDERATE_LIMIT: usize = 200;
/// Hard ceiling on hits returned by one [`federate_impact`] query.
pub const MAX_FEDERATE_LIMIT: usize = 1000;

/// One repository entry in a workspace manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedRepoSpec {
    pub name: String,
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
}

/// Multi-repo workspace manifest read by `devmap federate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedWorkspaceManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub repos: Vec<FederatedRepoSpec>,
}

fn default_manifest_version() -> u32 {
    WORKSPACE_VERSION
}

impl FederatedWorkspaceManifest {
    /// Load and validate a workspace manifest from `path`.
    ///
    /// Refuses symlinks on the manifest file itself, malformed JSON, unknown
    /// future versions, and duplicate or invalid repo names.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("cannot inspect workspace manifest {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing symlinked workspace manifest {}",
            path.display()
        );
        ensure!(
            meta.is_file(),
            "workspace manifest {} is not a regular file",
            path.display()
        );
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read workspace manifest {}", path.display()))?;
        let manifest: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a valid workspace manifest", path.display()))?;
        ensure!(
            manifest.version <= WORKSPACE_VERSION,
            "{} declares workspace version {}, which this build does not understand (max {WORKSPACE_VERSION})",
            path.display(),
            manifest.version
        );
        let mut names = BTreeSet::new();
        for repo in &manifest.repos {
            let trimmed = repo.name.trim();
            ensure!(!trimmed.is_empty(), "workspace repo name must not be empty");
            ensure!(
                !trimmed.chars().any(char::is_control),
                "workspace repo name {:?} contains control characters",
                repo.name
            );
            ensure!(
                names.insert(trimmed.to_string()),
                "duplicate repository name {trimmed:?} in workspace manifest"
            );
        }
        Ok(manifest)
    }
}

/// Explicit degradation record for a sibling repo that could not be queried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedDegradedRepo {
    pub repo: String,
    pub root: String,
    pub db_path: String,
    pub degraded_reason: String,
}

/// Per-repo health record emitted by `devmap federate status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedRepoStatus {
    pub repo: String,
    pub root: String,
    pub db_path: String,
    pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edges: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

/// Complete envelope returned by `devmap federate status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedStatusReport {
    pub workspace_path: String,
    /// Whether repository roots were confined to the manifest's directory,
    /// and why.
    pub root_confinement: RootConfinement,
    pub repos_total: usize,
    pub repos_queried: usize,
    pub repos_degraded: Vec<FederatedDegradedRepo>,
    pub walk_incomplete: bool,
    pub repos: Vec<FederatedRepoStatus>,
}

/// A declaration of the target exported symbol inside a workspace repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedDefinition {
    pub repo: String,
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: String,
    pub is_exported: bool,
}

/// Classification of a cross-repo impact hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederatedHitKind {
    /// Sibling repo both imports a defining repo's module/symbol and calls it.
    ImportAndCall,
    /// Sibling repo both imports a defining repo's module/symbol and references it.
    ImportAndReference,
    /// Sibling repo explicitly imports a defining repo's module or symbol.
    CrossRepoImport,
    /// Sibling repo calls a matching name in a file that imports a module of a
    /// defining repository — but not the module that holds the definition.
    /// Importing `lib/flags` proves nothing about a `Store` in `lib/store`;
    /// a re-export through a facade module lands here too.
    DefiningRepoImportAndCall,
    /// As [`Self::DefiningRepoImportAndCall`], for a non-call reference.
    DefiningRepoImportAndReference,
    /// Sibling repo calls a matching symbol name without a proven module import.
    NamesakeCall,
    /// Sibling repo references a matching symbol name without a proven module import.
    NamesakeReference,
}

/// One cross-repo reference/import/namesake hit in a sibling repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FederatedImpactHit {
    pub repo: String,
    pub file_path: String,
    pub kind: FederatedHitKind,
    pub confidence: f32,
    pub matched_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol: Option<String>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub evidence: String,
}

/// Bounded completeness envelope returned by `devmap federate impact`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedImpactReport {
    pub target: String,
    pub workspace_path: String,
    /// Whether repository roots were confined to the manifest's directory,
    /// and why.
    pub root_confinement: RootConfinement,
    pub defining_repos: Vec<FederatedDefinition>,
    pub repos_queried: usize,
    pub repos_degraded: Vec<FederatedDegradedRepo>,
    /// The repositories in `repos_degraded` that were not examined at all —
    /// refused, unreadable, or stopped by the bound. The rest of
    /// `repos_degraded` was examined and is stale.
    #[serde(default)]
    pub repos_unexamined: Vec<String>,
    pub walk_incomplete: bool,
    pub walk_incomplete_reasons: Vec<String>,
    pub truncated: bool,
    pub total: usize,
    pub shown: usize,
    pub hits: Vec<FederatedImpactHit>,
}

/// Maximum sample direct consumer locations listed per exported symbol.
pub const MAX_SAMPLE_CONSUMERS: usize = 10;

/// One member of a cross-repository clone group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedCloneMember {
    pub repo: String,
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub span_start: usize,
    pub span_end: usize,
}

/// One duplicate-body group joined across workspace repositories on persisted 64-bit hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedCloneGroup {
    pub kind: devmap_analyze::CloneKind,
    /// Stable 64-bit exact or structural hash shared by all members.
    pub signature: u64,
    /// Smallest body in the group, in non-comment parse nodes.
    pub min_nodes: u32,
    /// Distinct repository names represented across all members (before member truncation).
    pub repos: Vec<String>,
    /// True when the group spans two or more distinct repositories.
    pub cross_repo: bool,
    pub members: Vec<FederatedCloneMember>,
    /// Members beyond `devmap_analyze::clones::MAX_GROUP_MEMBERS`, or 0 when complete.
    #[serde(default)]
    pub members_omitted: usize,
}

/// Bounded completeness envelope returned by `devmap federate clones`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedCloneReport {
    pub workspace_path: String,
    /// Whether repository roots were confined to the manifest's directory, and why.
    pub root_confinement: RootConfinement,
    pub repos_queried: usize,
    pub repos_degraded: Vec<FederatedDegradedRepo>,
    /// Repositories in `repos_degraded` that were not examined at all.
    #[serde(default)]
    pub repos_unexamined: Vec<String>,
    pub walk_incomplete: bool,
    pub walk_incomplete_reasons: Vec<String>,
    /// Total symbols carrying a persisted body signature across queried repositories.
    pub signed_symbols: usize,
    /// Total symbols lacking a persisted body signature across queried repositories.
    pub unsigned_symbols: usize,
    pub shown: usize,
    pub total: usize,
    pub truncated: bool,
    pub groups: Vec<FederatedCloneGroup>,
}

/// Workspace-level usage classification for an exported symbol exempted by single-repo liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederatedDeadStatus {
    /// At least one direct cross-repo consumer was matched via `ImportProviders`.
    Consumed,
    /// Zero direct cross-repo consumers were found, but the walk was incomplete
    /// (skipped re-exports, skipped dynamic path-loaded imports,
    /// degraded/unexamined stores, or manifest gaps), so this is an unverified
    /// candidate rather than confirmed dead code.
    UnverifiedCandidate,
    /// Zero direct cross-repo consumers were found across all declared workspace
    /// repositories with no skipped re-exports, no skipped dynamic path-loaded
    /// imports and no degraded stores. External
    /// consumers outside the declared workspace are still not visible.
    NoWorkspaceConsumers,
}

/// One direct cross-repository consumer location for an exported symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedDeadConsumer {
    pub repo: String,
    pub file_path: String,
    pub evidence: String,
}

/// An exported symbol recorded with `EXPORTED_NOT_EXAMINED_REASON` annotated
/// with its direct cross-repository consumer count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedDeadSymbol {
    pub repo: String,
    pub file_path: String,
    pub symbol_name: String,
    pub exemption_reason: String,
    pub status: FederatedDeadStatus,
    pub direct_consumer_count: usize,
    pub sample_consumers: Vec<FederatedDeadConsumer>,
}

/// Bounded completeness envelope returned by `devmap federate dead`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedDeadReport {
    pub workspace_path: String,
    /// Whether repository roots were confined to the manifest's directory, and why.
    pub root_confinement: RootConfinement,
    pub repos_queried: usize,
    pub repos_degraded: Vec<FederatedDegradedRepo>,
    /// Repositories in `repos_degraded` that were not examined at all.
    #[serde(default)]
    pub repos_unexamined: Vec<String>,
    pub walk_incomplete: bool,
    pub walk_incomplete_reasons: Vec<String>,
    pub skipped_reexports: usize,
    pub total_exported_candidates: usize,
    pub consumed_count: usize,
    pub zero_consumer_count: usize,
    pub shown: usize,
    pub total: usize,
    pub truncated: bool,
    pub symbols: Vec<FederatedDeadSymbol>,
}

/// Policy options controlling workspace root confinement (C11).
#[derive(Debug, Clone, Default)]
pub struct FederateOptions {
    /// When `false` (default), every repository `root` in `workspace.json` MUST
    /// reside strictly beneath the workspace manifest's parent directory so an
    /// untrusted or committed `workspace.json` cannot point at arbitrary paths
    /// such as `/` or sibling user directories. Pass `true` (`--allow-external-roots`)
    /// to opt into absolute roots outside the workspace directory.
    pub allow_external_roots: bool,
    /// The repository whose *own* registry this manifest is — the file
    /// `devmap workspace add` writes into its state directory — when the caller
    /// resolved it that way rather than being handed a path.
    ///
    /// Such a registry names repositories anywhere, because that is what
    /// `workspace add` records, and confining it to its own directory refused
    /// every entry: the state directory holds no repository, not even its own.
    /// It is trusted only while Git does not track it. A cloned repository can
    /// commit `.devmap/workspace.json`, and that file is somebody else's
    /// manifest — exactly the one C11 exists to confine.
    pub registry_owner: Option<PathBuf>,
}

/// Whether a manifest's repository roots were confined to its directory, and
/// why. Part of every answer, so a refusal can be read for its cause and a
/// trusted registry is never trusted silently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConfinement {
    pub confined: bool,
    pub reason: String,
}

/// Bounds on the one Git question the trust decision asks.
const REGISTRY_GIT_BOUNDS: devmap_extract::subprocess::Bounds =
    devmap_extract::subprocess::Bounds {
        deadline: std::time::Duration::from_secs(5),
        stdout_cap: 64 * 1024,
        stderr_cap: 16 * 1024,
    };

/// Whether Git tracks `registry` in the repository at `owner`: `Ok(true)`
/// tracked, `Ok(false)` untracked, `Err` when Git could not say — not a
/// repository, Git missing, a timeout. An `Err` is never read as untracked.
fn registry_tracked(owner: &Path, registry: &Path) -> std::result::Result<bool, String> {
    let owner = owner.canonicalize().unwrap_or_else(|_| owner.to_path_buf());
    let registry = registry
        .canonicalize()
        .unwrap_or_else(|_| registry.to_path_buf());
    let relative = registry
        .strip_prefix(&owner)
        .map_err(|_| format!("{} is not inside {}", registry.display(), owner.display()))?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    let mut command =
        devmap_extract::subprocess::git(&owner, ["ls-files", "-z", "--", relative.as_str()])
            .map_err(|error| format!("git could not be started: {error}"))?;
    let out = devmap_extract::subprocess::run_bounded(&mut command, REGISTRY_GIT_BOUNDS)
        .map_err(|error| format!("git ls-files did not answer: {error}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if out.stdout_truncated {
        return Err("git ls-files answered more than it should for one path".to_string());
    }
    Ok(!out.stdout.is_empty())
}

/// Decide whether `manifest_path`'s repository roots are confined to its
/// directory.
fn root_confinement(manifest_path: &Path, opts: &FederateOptions) -> RootConfinement {
    if opts.allow_external_roots {
        return RootConfinement {
            confined: false,
            reason: "--allow-external-roots was passed".to_string(),
        };
    }
    let Some(owner) = &opts.registry_owner else {
        return RootConfinement {
            confined: true,
            reason: "an explicitly named manifest is confined to its own directory".to_string(),
        };
    };
    let own = crate::workspace::workspace_path(owner);
    let same = |a: &Path, b: &Path| {
        a.canonicalize()
            .ok()
            .zip(b.canonicalize().ok())
            .map_or(a == b, |(a, b)| a == b)
    };
    if !same(&own, manifest_path) {
        return RootConfinement {
            confined: true,
            reason: format!(
                "{} is not {}'s own registry ({})",
                manifest_path.display(),
                owner.display(),
                own.display()
            ),
        };
    }
    match registry_tracked(owner, manifest_path) {
        Ok(false) => RootConfinement {
            confined: false,
            reason: "the registry is this repository's own and git does not track it".to_string(),
        },
        Ok(true) => RootConfinement {
            confined: true,
            reason:
                "the registry is tracked by git, so it is read as a manifest someone else wrote"
                    .to_string(),
        },
        Err(why) => RootConfinement {
            confined: true,
            reason: format!("could not confirm git does not track the registry ({why})"),
        },
    }
}

/// Resolve a repo root against the workspace manifest's parent directory (never CWD)
/// and validate that the store path stays strictly inside the repo root with no
/// intermediate or leaf symlinks (C11).
fn resolve_repo_root(workspace_dir: &Path, raw_root: &Path) -> PathBuf {
    if raw_root.is_absolute() {
        raw_root.to_path_buf()
    } else {
        workspace_dir.join(raw_root)
    }
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A validated store location: the repository root, the store database path,
/// and the database file's `(dev, ino)` identity when it could be read.
type ValidatedStorePath = (PathBuf, PathBuf, Option<(u64, u64)>);

/// The repository root, when it may be read at all: inside the manifest's
/// directory unless confinement is lifted, not a symlink, a directory.
fn admit_root(
    workspace_dir: &Path,
    repo: &FederatedRepoSpec,
    policy: &RootConfinement,
) -> std::result::Result<PathBuf, String> {
    let resolved_root = lexically_normalize(&resolve_repo_root(workspace_dir, &repo.root));
    if policy.confined {
        // Containment is decided on resolved locations only: a lexical prefix
        // match admits `link/repo` when `link` points outside the workspace.
        // A manifest named by a bare relative path has an empty parent, which
        // is the current directory.
        let dir = if workspace_dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            workspace_dir
        };
        let canonical_root = resolved_root.canonicalize().map_err(|e| {
            format!(
                "repository root {} is unreadable: {e}",
                resolved_root.display()
            )
        })?;
        let inside = dir
            .canonicalize()
            .is_ok_and(|base| canonical_root.starts_with(base));
        if !inside {
            return Err(format!(
                "refused: repository root {} lies outside workspace directory {}: {} (pass --allow-external-roots to allow)",
                resolved_root.display(),
                workspace_dir.display(),
                policy.reason
            ));
        }
    }
    let root_meta = std::fs::symlink_metadata(&resolved_root).map_err(|e| {
        format!(
            "repository root {} is unreadable: {e}",
            resolved_root.display()
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(format!(
            "refused: repository root {} is a symlink",
            resolved_root.display()
        ));
    }
    if !root_meta.is_dir() {
        return Err(format!(
            "refused: repository root {} is not a directory",
            resolved_root.display()
        ));
    }
    Ok(resolved_root)
}

fn resolve_and_validate_store_path(
    workspace_dir: &Path,
    repo: &FederatedRepoSpec,
    policy: &RootConfinement,
) -> std::result::Result<ValidatedStorePath, String> {
    let resolved_root = admit_root(workspace_dir, repo, policy)?;

    let rel_db: PathBuf = match repo.db.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => {
            let candidate = Path::new(spec);
            if candidate.is_absolute() {
                // C11: keep explicit `db` strictly inside `resolved_root`.
                match candidate.strip_prefix(&resolved_root) {
                    Ok(rel) => rel.to_path_buf(),
                    Err(_) => {
                        return Err(format!(
                            "refused: store path {} escapes repository root {}",
                            candidate.display(),
                            resolved_root.display()
                        ));
                    }
                }
            } else {
                candidate.to_path_buf()
            }
        }
        None => {
            let resolved = devmap_extract::paths::store_path(&resolved_root);
            match resolved.strip_prefix(&resolved_root) {
                Ok(rel) => rel.to_path_buf(),
                Err(_) => {
                    return Err(format!(
                        "refused: resolved store path {} lies outside repository root {}",
                        resolved.display(),
                        resolved_root.display()
                    ));
                }
            }
        }
    };

    // Walk every component beneath `resolved_root` to reject `..`, root escapes,
    // and any intermediate or leaf symlinks (C11).
    let mut cur = resolved_root.clone();
    let mut saw_normal = false;
    for comp in rel_db.components() {
        match comp {
            Component::Normal(part) => {
                saw_normal = true;
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!(
                            "refused: store path component {} is a symlink",
                            cur.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(format!(
                            "no store at {}",
                            resolved_root.join(&rel_db).display()
                        ));
                    }
                    Err(e) => {
                        return Err(format!("cannot inspect store path {}: {e}", cur.display()));
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "refused: store path {} escapes repository root",
                    rel_db.display()
                ));
            }
        }
    }
    if !saw_normal {
        return Err("refused: empty store path".to_string());
    }

    let db_meta = std::fs::symlink_metadata(&cur).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("no store at {}", cur.display())
        } else {
            format!("cannot inspect store at {}: {e}", cur.display())
        }
    })?;
    if db_meta.file_type().is_symlink() {
        return Err(format!("refused: store at {} is a symlink", cur.display()));
    }
    if !db_meta.is_file() {
        return Err(format!(
            "refused: store at {} is not a regular file",
            cur.display()
        ));
    }
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        Some((db_meta.dev(), db_meta.ino()))
    };
    #[cfg(not(unix))]
    let dev_ino = None;

    Ok((resolved_root, cur, dev_ino))
}

/// How much an opened store's freshness is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Full `devmap status`: counts, stored degradation, and a walk of the
    /// working tree against the indexed generation. Seconds per large
    /// repository; what a health report needs.
    WalkTree,
    /// The generation and the pending queue only. A store this calls stale is
    /// stale; one it does not was not checked against its tree. What a query
    /// across many stores needs: `workspace search` and `links` never walked
    /// a tree, and over 21 repositories a status per store cost 25x the search.
    GenerationOnly,
}

pub(crate) struct OpenedRepo {
    pub(crate) spec: FederatedRepoSpec,
    pub(crate) resolved_root: PathBuf,
    pub(crate) db_path: PathBuf,
    pub(crate) store: Store,
    /// The full status, under [`Freshness::WalkTree`].
    pub(crate) status: Option<devmap_store::StoreStatus>,
    pub(crate) latest_generation: u32,
    pub(crate) pending_count: usize,
    pub(crate) staleness_reason: Option<String>,
}

/// One declared repository: its spec, and its root when that was admitted.
pub(crate) struct WorkspaceEntry {
    pub(crate) spec: FederatedRepoSpec,
    /// The root, when it was admitted — the one thing that may then be read
    /// from disk beside the store (its `go.mod`, `Cargo.toml`, packages). A
    /// root refused by confinement or as a symlink is never read.
    pub(crate) admitted_root: Option<PathBuf>,
}

/// Every repository a workspace declares, behind the one guarded loader:
/// strictly read-only, symlinks refused, the store's inode re-checked after
/// open, roots confined unless the manifest is trusted.
///
/// `federate status|impact`, `workspace list|search|links` all open their
/// stores here. They used to read one file under two postures: `federate`
/// refused every entry `workspace add` wrote, while the others opened them
/// with no guard at all.
///
/// Stores are opened one at a time by [`Self::open_entry`] and dropped by the
/// caller before the next: a workspace of 21 large stores held open at once
/// cost 800 MB before a query ran.
pub struct OpenedWorkspace {
    pub(crate) entries: Vec<WorkspaceEntry>,
    workspace_dir: PathBuf,
    freshness: Freshness,
    /// Whether roots were confined, and why.
    pub root_confinement: RootConfinement,
    bound: WorkspaceBound,
    /// The manifest this was loaded from; empty for an in-memory registry.
    manifest_path: PathBuf,
}

/// How long a workspace answer may spend, and what ends it early.
///
/// Checked before each repository's store is opened and before each file's
/// extraction is decoded — the decode is the cost, and it cannot be pre-empted
/// from outside. A repository the bound stopped is reported as not examined,
/// never left out: an answer over the repositories that fitted reads exactly
/// like the whole unless it says which did not.
///
/// The CLI runs unbounded. A long-lived server answering many callers sets a
/// deadline under its own call timeout, so a slow workspace returns what it
/// reached and names the rest instead of being cancelled with nothing.
#[derive(Clone, Default)]
pub struct WorkspaceBound {
    /// When to stop starting work.
    pub deadline: Option<std::time::Instant>,
    /// The caller's cancellation, observed at the same points.
    pub cancel: Option<crate::Cancel>,
}

impl WorkspaceBound {
    /// Why the bound has run out, if it has.
    pub(crate) fn spent(&self) -> Option<&'static str> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Some("the call was cancelled");
        }
        if self
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Some("the call's time budget ran out");
        }
        None
    }
}

/// Why a repository's extractions were not read.
pub(crate) enum ExtractionsUnread {
    /// The [`WorkspaceBound`] ran out part-way; what was decoded is discarded.
    Stopped(&'static str),
    /// The store would not give them up; the store's own message.
    Failed(String),
}

/// Bounded worker count for parallel per-repository workspace operations:
/// `min(available_parallelism, 4)` (capped to `item_count`).
pub(crate) fn workspace_worker_count(item_count: usize) -> usize {
    if item_count <= 1 {
        return item_count;
    }
    let avail = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    avail.min(4).min(item_count).max(1)
}

impl OpenedWorkspace {
    /// Load the manifest at `path` and admit the repositories it declares.
    ///
    /// The repository's own registry (`opts.registry_owner`) that does not
    /// exist yet is an empty workspace — a repository nobody has added to one
    /// is the ordinary case. An explicitly named manifest that does not exist
    /// is an error.
    pub fn from_manifest(
        path: &Path,
        opts: &FederateOptions,
        freshness: Freshness,
    ) -> Result<Self> {
        let manifest = if opts.registry_owner.is_some()
            && matches!(std::fs::symlink_metadata(path), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            FederatedWorkspaceManifest {
                version: WORKSPACE_VERSION,
                repos: Vec::new(),
            }
        } else {
            FederatedWorkspaceManifest::load_from_path(path)?
        };
        let root_confinement = root_confinement(path, opts);
        let workspace_dir = path.parent().unwrap_or_else(|| Path::new("."));
        Ok(Self::admit(workspace_dir, manifest.repos, root_confinement, freshness).at(path))
    }

    /// The repositories of a registry the caller already holds in memory.
    ///
    /// The caller vouches for it — there is no file whose provenance could be
    /// checked — so roots are not confined; every other guard still applies.
    pub fn from_registry(workspace: &crate::workspace::Workspace, freshness: Freshness) -> Self {
        let specs = workspace
            .repos
            .iter()
            .map(|repo| FederatedRepoSpec {
                name: repo.name.clone(),
                root: repo.root.clone(),
                db: Some(repo.db.clone()),
            })
            .collect();
        Self::admit(
            Path::new(""),
            specs,
            RootConfinement {
                confined: false,
                reason: "a registry supplied in memory by the caller".to_string(),
            },
            freshness,
        )
    }

    fn admit(
        workspace_dir: &Path,
        specs: Vec<FederatedRepoSpec>,
        root_confinement: RootConfinement,
        freshness: Freshness,
    ) -> Self {
        let entries = specs
            .into_iter()
            .map(|spec| WorkspaceEntry {
                admitted_root: admit_root(workspace_dir, &spec, &root_confinement).ok(),
                spec,
            })
            .collect();
        Self {
            entries,
            workspace_dir: workspace_dir.to_path_buf(),
            freshness,
            root_confinement,
            bound: WorkspaceBound::default(),
            manifest_path: PathBuf::new(),
        }
    }

    fn at(mut self, manifest_path: &Path) -> Self {
        self.manifest_path = manifest_path.to_path_buf();
        self
    }

    /// The manifest this workspace was loaded from; empty when the caller
    /// supplied the registry in memory.
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Answer under `bound`: repositories it stops are reported as not
    /// examined, with the reason.
    pub fn with_bound(mut self, bound: WorkspaceBound) -> Self {
        self.bound = bound;
        self
    }

    /// Execute `work` across every declared workspace entry in parallel using
    /// `std::thread::scope` with at most `min(available_parallelism, 4)`
    /// workers, returning results in deterministic manifest order.
    pub(crate) fn map_entries_parallel<T, F>(&self, work: F) -> Vec<T>
    where
        T: Send,
        F: Fn(&WorkspaceEntry) -> T + Sync,
    {
        let count = self.entries.len();
        let workers = workspace_worker_count(count);
        if workers <= 1 {
            return self.entries.iter().map(work).collect();
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let batches: Vec<Vec<(usize, T)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= count {
                            break;
                        }
                        let item = work(&self.entries[idx]);
                        local.push((idx, item));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|handle| match handle.join() {
                    Ok(batch) => batch,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        });
        let mut ordered: Vec<Option<T>> = (0..count).map(|_| None).collect();
        for batch in batches {
            for (idx, item) in batch {
                ordered[idx] = Some(item);
            }
        }
        ordered
            .into_iter()
            .map(|slot| slot.expect("every workspace entry index is visited once"))
            .collect()
    }

    /// One opened repository's extractions, abandoned when the bound runs out.
    /// The workspace index sync builds a whole repository snapshot from them;
    /// queries that can drop rows as they go use [`Self::visit_extractions`].
    pub(crate) fn read_extractions(
        &self,
        opened: &OpenedRepo,
    ) -> std::result::Result<Vec<devmap_extract::model::Extraction>, ExtractionsUnread> {
        let mut extractions = Vec::new();
        self.visit_extractions(opened, |extraction| extractions.push(extraction))?;
        Ok(extractions)
    }

    /// Stream one opened repository's extractions one row at a time via
    /// `visit`, abandoned when the bound runs out.
    pub(crate) fn visit_extractions<F>(
        &self,
        opened: &OpenedRepo,
        visit: F,
    ) -> std::result::Result<(), ExtractionsUnread>
    where
        F: FnMut(devmap_extract::model::Extraction),
    {
        let mut why = None;
        let read = opened.store.visit_latest_extractions_until(
            &mut || {
                why = self.bound.spent();
                why.is_some()
            },
            visit,
        );
        match read {
            Ok(true) => Ok(()),
            Ok(false) => Err(ExtractionsUnread::Stopped(
                why.unwrap_or("the call's time budget ran out"),
            )),
            Err(error) => Err(ExtractionsUnread::Failed(error.to_string())),
        }
    }

    /// Open one declared repository's store, read-only and guarded. Each call
    /// opens anew; open one, use it, drop it.
    pub(crate) fn open_entry(
        &self,
        entry: &WorkspaceEntry,
    ) -> std::result::Result<OpenedRepo, FederatedDegradedRepo> {
        self.open_entry_with(entry, self.freshness)
    }

    /// [`Self::open_entry`] with the freshness check named, for a second pass
    /// over stores whose freshness the first pass already reported.
    pub(crate) fn open_entry_with(
        &self,
        entry: &WorkspaceEntry,
        freshness: Freshness,
    ) -> std::result::Result<OpenedRepo, FederatedDegradedRepo> {
        if let Some(why) = self.bound.spent() {
            return Err(FederatedDegradedRepo {
                repo: entry.spec.name.clone(),
                root: entry.spec.root.display().to_string(),
                db_path: String::new(),
                degraded_reason: format!("not examined: {why} before this repository was reached"),
            });
        }
        open_repo_readonly(
            &self.workspace_dir,
            &entry.spec,
            &self.root_confinement,
            freshness,
        )
    }

    /// How many repositories the workspace declares.
    pub fn repos_total(&self) -> usize {
        self.entries.len()
    }

    /// One health row per declared repository, in manifest order: what its
    /// store holds when it opened, or why it did not. Under
    /// [`Freshness::GenerationOnly`], node and edge counts are still read
    /// cheaply from SQLite without walking the working tree.
    pub fn status_rows(&self) -> Vec<FederatedRepoStatus> {
        self.map_entries_parallel(|entry| match self.open_entry(entry) {
            Ok(opened) => {
                let (symbols, edges) = match &opened.status {
                    Some(status) => (
                        Some(status.node_count as u64),
                        Some(status.edge_count as u64),
                    ),
                    None => match opened
                        .store
                        .latest_generation_counts(opened.latest_generation)
                    {
                        Ok((nodes, edges)) => (Some(nodes as u64), Some(edges as u64)),
                        Err(_) => (None, None),
                    },
                };
                FederatedRepoStatus {
                    repo: opened.spec.name.clone(),
                    root: opened.resolved_root.display().to_string(),
                    db_path: opened.db_path.display().to_string(),
                    healthy: opened.staleness_reason.is_none(),
                    schema_version: Some(CURRENT_SCHEMA_VERSION),
                    generation: Some(opened.latest_generation),
                    symbols,
                    edges,
                    degraded_reason: opened.staleness_reason.clone(),
                }
            }
            Err(refused) => FederatedRepoStatus {
                repo: refused.repo.clone(),
                root: refused.root.clone(),
                db_path: refused.db_path.clone(),
                healthy: false,
                schema_version: None,
                generation: None,
                symbols: None,
                edges: None,
                degraded_reason: Some(refused.degraded_reason),
            },
        })
    }

    /// Each declared repository's name and root as the registry spells it,
    /// in manifest order.
    pub fn repo_roots(&self) -> Vec<(&str, &Path)> {
        self.entries
            .iter()
            .map(|entry| (entry.spec.name.as_str(), entry.spec.root.as_path()))
            .collect()
    }

    /// The declared repository names, in manifest order.
    pub fn repo_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.spec.name.as_str())
            .collect()
    }
}

fn open_repo_readonly(
    workspace_dir: &Path,
    repo: &FederatedRepoSpec,
    policy: &RootConfinement,
    freshness: Freshness,
) -> std::result::Result<OpenedRepo, FederatedDegradedRepo> {
    let resolved_fallback_root = lexically_normalize(&resolve_repo_root(workspace_dir, &repo.root));
    let fallback_db = repo
        .db
        .as_deref()
        .map(|rel| {
            let p = Path::new(rel);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                resolved_fallback_root.join(p)
            }
        })
        .unwrap_or_else(|| devmap_extract::paths::store_path(&resolved_fallback_root));

    let (resolved_root, db_path, expected_dev_ino) =
        match resolve_and_validate_store_path(workspace_dir, repo, policy) {
            Ok(triple) => triple,
            Err(reason) => {
                return Err(FederatedDegradedRepo {
                    repo: repo.name.clone(),
                    root: resolved_fallback_root.display().to_string(),
                    db_path: fallback_db.display().to_string(),
                    degraded_reason: reason,
                });
            }
        };

    let store = match Store::open_read_only(&db_path) {
        Ok(s) => s,
        Err(err) => {
            return Err(FederatedDegradedRepo {
                repo: repo.name.clone(),
                root: resolved_root.display().to_string(),
                db_path: db_path.display().to_string(),
                degraded_reason: format!(
                    "store at {} could not be opened ({err})",
                    db_path.display()
                ),
            });
        }
    };

    // C11 TOCTOU check: re-stat leaf after open and confirm (dev, ino) matches
    // the symlink-free walked leaf (not swapped to a symlink or different inode).
    #[cfg(unix)]
    if let Some((exp_dev, exp_ino)) = expected_dev_ino {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(&db_path) {
            Ok(after)
                if !after.file_type().is_symlink()
                    && after.is_file()
                    && after.dev() == exp_dev
                    && after.ino() == exp_ino => {}
            _ => {
                return Err(FederatedDegradedRepo {
                    repo: repo.name.clone(),
                    root: resolved_root.display().to_string(),
                    db_path: db_path.display().to_string(),
                    degraded_reason: "refused: store inode changed during read-only open (TOCTOU)"
                        .to_string(),
                });
            }
        }
    }
    #[cfg(not(unix))]
    let _ = expected_dev_ino;

    let fail = |reason: String| FederatedDegradedRepo {
        repo: repo.name.clone(),
        root: resolved_root.display().to_string(),
        db_path: db_path.display().to_string(),
        degraded_reason: reason,
    };
    let (status, latest_generation, pending) = match freshness {
        Freshness::WalkTree => match store.status(&db_path.display().to_string()) {
            Ok(status) => {
                let (generation, pending) = (status.latest_generation, status.pending_count);
                (Some(status), generation, pending)
            }
            Err(err) => {
                return Err(fail(format!(
                    "store at {} could not be opened to read its status ({err})",
                    db_path.display()
                )));
            }
        },
        Freshness::GenerationOnly => match store.generation_and_pending() {
            Ok((generation, pending)) => (None, generation, pending),
            Err(err) => {
                return Err(fail(format!(
                    "store at {} could not be opened to read its generation ({err})",
                    db_path.display()
                )));
            }
        },
    };
    let Some(latest_generation) = latest_generation else {
        return Err(fail(
            "store has no indexed generation (run `devmap build`)".to_string(),
        ));
    };

    // C10: surface ANY degradation or staleness honestly (never treat stale or
    // partially-degraded stores as complete/healthy).
    let mut staleness_parts: Vec<String> = Vec::new();
    if let Some(status) = &status {
        if let Some(reason) = &status.degraded_reason {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("damaged") || lower.contains("corrupt") {
                return Err(fail(format!(
                    "store is damaged, so its extractions could not be read: {reason}"
                )));
            }
            staleness_parts.push(reason.clone());
        }
        if status.source_freshness == Some(false) {
            staleness_parts.push("index is stale relative to working tree".to_string());
        }
    }
    if pending > 0 {
        staleness_parts.push(format!("{pending} pending unindexed change(s)"));
    }
    let staleness_reason = (!staleness_parts.is_empty()).then(|| staleness_parts.join("; "));

    Ok(OpenedRepo {
        spec: repo.clone(),
        resolved_root,
        db_path,
        store,
        status,
        latest_generation,
        pending_count: pending,
        staleness_reason,
    })
}

/// Inspect every repository in `workspace_path` and report health/degradation.
pub fn federate_status(workspace_path: &Path) -> Result<FederatedStatusReport> {
    federate_status_with_opts(workspace_path, FederateOptions::default())
}

/// Inspect every repository in `workspace_path` with explicit root-confinement options.
pub fn federate_status_with_opts(
    workspace_path: &Path,
    opts: FederateOptions,
) -> Result<FederatedStatusReport> {
    let workspace = OpenedWorkspace::from_manifest(workspace_path, &opts, Freshness::WalkTree)?;
    Ok(federate_status_in(&workspace))
}

/// [`federate_status_with_opts`] over a workspace the caller already opened —
/// with the freshness and [`WorkspaceBound`] it chose.
pub fn federate_status_in(workspace: &OpenedWorkspace) -> FederatedStatusReport {
    let repos = workspace.status_rows();
    let degraded: Vec<FederatedDegradedRepo> = repos
        .iter()
        .filter(|row| !row.healthy)
        .map(|row| FederatedDegradedRepo {
            repo: row.repo.clone(),
            root: row.root.clone(),
            db_path: row.db_path.clone(),
            degraded_reason: row.degraded_reason.clone().unwrap_or_default(),
        })
        .collect();
    // A repository is queried when its store opened; one that opened stale is
    // queried *and* degraded.
    let queried = repos.iter().filter(|row| row.generation.is_some()).count();
    let walk_incomplete = !degraded.is_empty() || queried == 0;
    FederatedStatusReport {
        workspace_path: workspace.manifest_path().display().to_string(),
        root_confinement: workspace.root_confinement.clone(),
        repos_total: workspace.repos_total(),
        repos_queried: queried,
        repos_degraded: degraded,
        walk_incomplete,
        repos,
    }
}

fn bare_symbol_name(target: &str) -> &str {
    let trimmed = target.trim();
    if let Some((_, tail)) = trimmed.rsplit_once("::") {
        if !tail.is_empty() {
            return tail;
        }
    }
    if let Some((_, tail)) = trimmed.rsplit_once('.') {
        if !tail.is_empty() {
            return tail;
        }
    }
    trimmed
}

/// Whether another module can import `sym` by name — what makes it a
/// definition another repository's call can reach.
///
/// `is_exported` answers that for most languages. Python's is `__all__`
/// membership, which governs `from m import *` and nothing else: `from m
/// import name` reaches any module-scope binding. Requiring `is_exported`
/// found no Python definition at all, so every Python caller, however well its
/// import was proven, was reported as a namesake. A leading underscore is the
/// language's own "not for importers" mark, and is honoured.
pub(crate) fn importable(
    ext: &devmap_extract::model::Extraction,
    sym: &devmap_extract::model::ExtractedSymbol,
) -> bool {
    use devmap_extract::model::SymbolKind;
    if sym.is_exported {
        return true;
    }
    ext.language == "python"
        && matches!(
            sym.kind,
            SymbolKind::Function | SymbolKind::Class | SymbolKind::Variable
        )
        && !sym.name.starts_with('_')
        // Module scope: `pkg/__init__.py::shared_helper`, not
        // `pkg/__init__.py::Widget.render`.
        && sym.qualified_name == format!("{}::{}", ext.file_path, sym.name)
}

/// [`importable`] over a definition read from the store's `payload_nodes`
/// (see `Store::find_symbol_definitions_matching`) rather than a decoded
/// extraction.
fn importable_stored(def: &devmap_store::StoredSymbolDefinition) -> bool {
    use devmap_extract::model::SymbolKind;
    if def.is_exported {
        return true;
    }
    def.language == "python"
        && matches!(
            SymbolKind::from_persisted(&def.kind),
            Some(SymbolKind::Function | SymbolKind::Class | SymbolKind::Variable)
        )
        && !def.name.starts_with('_')
        // Module scope: `pkg/__init__.py::shared_helper`, not
        // `pkg/__init__.py::Widget.render`.
        && def.qualified_name == format!("{}::{}", def.file_path, def.name)
}

fn name_matches_target(candidate: &str, full_target: &str, bare: &str) -> bool {
    let c = candidate.trim();
    if c.is_empty() {
        return false;
    }
    if c == full_target || c == bare {
        return true;
    }
    c.strip_suffix(bare).is_some_and(|prefix| {
        prefix.ends_with("::") || prefix.ends_with('.') || prefix.ends_with('/')
    })
}

/// How strongly a file's imports tie it to a defining repository, weakest
/// first. The strongest import in a file sets the tier its calls and
/// references are reported at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ImportTier {
    /// The target's name, imported from a module no registered repository is
    /// shown to provide.
    NameOnly,
    /// A module of a defining repository that holds no definition.
    DefiningRepo,
    /// The package or module that holds a definition.
    DefiningPackage,
}

/// Find cross-repo references, imports, and namesakes matching `target` across
/// sibling repositories declared in `workspace_path`.
pub fn federate_impact(
    workspace_path: &Path,
    target: &str,
    source_repo: Option<&str>,
    limit: usize,
) -> Result<FederatedImpactReport> {
    federate_impact_with_opts(
        workspace_path,
        target,
        source_repo,
        limit,
        FederateOptions::default(),
    )
}

/// What step 2 of [`federate_impact_with_opts`] reads from one file, kept
/// from step 1's single decode of the store: the imports, the re-export count,
/// and only the calls and references that name the target or a local alias
/// of it. Everything else in the extraction is dropped before the next store
/// is opened.
struct ScanFile {
    file_path: String,
    language: String,
    imports: Vec<devmap_extract::model::ExtractedImport>,
    calls: Vec<devmap_extract::model::ExtractedCall>,
    references: Vec<devmap_extract::model::ExtractedReference>,
    /// Re-exports of the target (or `*`) from another module.
    reexports: usize,
}

impl ScanFile {
    fn is_empty(&self) -> bool {
        self.imports.is_empty()
            && self.calls.is_empty()
            && self.references.is_empty()
            && self.reexports == 0
    }

    fn keep(ext: devmap_extract::model::Extraction, target: &str, bare: &str) -> Self {
        let aliases = target_aliases(&ext.imports, target, bare);
        let wanted = |name: &str| {
            name_matches_target(name, target, bare)
                || aliases
                    .iter()
                    .any(|alias| name_matches_target(name, alias, alias))
        };
        let reexports = ext
            .exports
            .iter()
            .filter(|exp| {
                exp.module_specifier.is_some()
                    && (name_matches_target(&exp.exported_name, target, bare)
                        || exp.exported_name == "*")
            })
            .count();
        let mut calls = ext.calls;
        calls.retain(|call| wanted(&call.callee_name));
        calls.shrink_to_fit();
        let mut references = ext.references;
        // A receiver-typing slot repeats a field's type; the field's own
        // reference is the use, and counting the slot would count it twice.
        references.retain(|reference| {
            wanted(&reference.name) && !devmap_extract::model::is_receiver_slot(reference)
        });
        references.shrink_to_fit();
        Self {
            file_path: ext.file_path,
            language: ext.language,
            imports: ext.imports,
            calls,
            references,
            reexports,
        }
    }
}

/// The local names a file binds the target to through its imports
/// (`from m import Foo as Bar`, `use m::Foo as Bar`): the same rule step 2
/// applies when it matches calls, so what [`ScanFile::keep`] keeps is exactly
/// what step 2 can match.
fn target_aliases(
    imports: &[devmap_extract::model::ExtractedImport],
    target: &str,
    bare: &str,
) -> Vec<String> {
    let mut aliases = Vec::new();
    for imp in imports {
        if imp.path_load.is_some() {
            continue;
        }
        let imports_target_name = imp
            .imported_names
            .iter()
            .any(|n| name_matches_target(n, target, bare))
            || name_matches_target(imp.module_specifier.trim(), target, bare);
        if !imports_target_name {
            continue;
        }
        for (orig, local) in imp.imported_names.iter().zip(imp.local_names.iter()) {
            if name_matches_target(orig, target, bare) && !local.is_empty() && local != bare {
                aliases.push(local.clone());
            }
        }
        if let Some(alias) = &imp.alias {
            if !alias.is_empty() && alias != bare {
                aliases.push(alias.clone());
            }
        }
    }
    aliases
}

/// Reconstruct only the [`ScanFile`] entries needed by step 2 of
/// [`federate_impact_in`] for one cache-backed repository using indexed SQLite
/// lookups on `.devmap/workspace_index.sqlite`.
fn load_cached_scan_files(
    reader: &crate::workspace_index::WorkspaceIndexReader,
    repo_name: &str,
    target: &str,
    bare: &str,
    providers: &crate::engine::ImportProviders,
    defining_repo_names: &BTreeSet<String>,
) -> Result<Vec<ScanFile>> {
    use crate::workspace_index::{index_bare_key, CachedSymbolRef};

    let mut files: BTreeMap<String, ScanFile> = BTreeMap::new();
    let mut seen_import_ids: BTreeSet<i64> = BTreeSet::new();

    // 1. Imports that explicitly name `bare` (or have `bare` as module tail).
    let named_imports = reader.imports_naming_bare(repo_name, bare)?;
    for item in named_imports {
        if !seen_import_ids.insert(item.id) {
            continue;
        }
        let entry = files
            .entry(item.file_path.clone())
            .or_insert_with(|| ScanFile {
                file_path: item.file_path,
                language: item.language,
                imports: Vec::new(),
                calls: Vec::new(),
                references: Vec::new(),
                reexports: 0,
            });
        entry.imports.push(item.import);
    }

    // 2. Imports whose module specifier can reach any defining repository.
    if !defining_repo_names.is_empty() {
        let filter = providers.prefix_filter_for(repo_name, |r| defining_repo_names.contains(r));
        let provider_imports = reader.imports_matching_prefixes(repo_name, &filter)?;
        for item in provider_imports {
            if !seen_import_ids.insert(item.id) {
                continue;
            }
            let entry = files
                .entry(item.file_path.clone())
                .or_insert_with(|| ScanFile {
                    file_path: item.file_path,
                    language: item.language,
                    imports: Vec::new(),
                    calls: Vec::new(),
                    references: Vec::new(),
                    reexports: 0,
                });
            entry.imports.push(item.import);
        }
    }

    // Collect local aliases per file and the distinct bare keys to query in `symbol_refs`.
    let mut file_aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ref_bare_keys: BTreeSet<String> = BTreeSet::new();
    ref_bare_keys.insert(bare.to_string());
    for (file_path, scan_file) in &files {
        let aliases = target_aliases(&scan_file.imports, target, bare);
        if !aliases.is_empty() {
            for alias in &aliases {
                let k = index_bare_key(alias);
                if !k.is_empty() {
                    ref_bare_keys.insert(k.to_string());
                }
            }
            file_aliases.insert(file_path.clone(), aliases);
        }
    }

    // 3. Calls and non-call references matching `bare` or any discovered alias.
    for key in &ref_bare_keys {
        let refs = reader.symbol_refs_by_bare(repo_name, key)?;
        for item in refs {
            match item {
                CachedSymbolRef::Call {
                    file_path,
                    language,
                    call,
                } => {
                    let wanted = name_matches_target(&call.callee_name, target, bare)
                        || file_aliases.get(&file_path).is_some_and(|aliases| {
                            aliases
                                .iter()
                                .any(|a| name_matches_target(&call.callee_name, a, a))
                        });
                    if !wanted {
                        continue;
                    }
                    let entry = files.entry(file_path.clone()).or_insert_with(|| ScanFile {
                        file_path,
                        language,
                        imports: Vec::new(),
                        calls: Vec::new(),
                        references: Vec::new(),
                        reexports: 0,
                    });
                    entry.calls.push(call);
                }
                CachedSymbolRef::Reference {
                    file_path,
                    language,
                    reference,
                } => {
                    let wanted = name_matches_target(&reference.name, target, bare)
                        || file_aliases.get(&file_path).is_some_and(|aliases| {
                            aliases
                                .iter()
                                .any(|a| name_matches_target(&reference.name, a, a))
                        });
                    if !wanted {
                        continue;
                    }
                    let entry = files.entry(file_path.clone()).or_insert_with(|| ScanFile {
                        file_path,
                        language,
                        imports: Vec::new(),
                        calls: Vec::new(),
                        references: Vec::new(),
                        reexports: 0,
                    });
                    entry.references.push(reference);
                }
            }
        }
    }

    Ok(files.into_values().collect())
}

/// Find cross-repo references, imports, and namesakes matching `target` across
/// sibling repositories declared in `workspace_path` with explicit root-confinement options.
pub fn federate_impact_with_opts(
    workspace_path: &Path,
    target: &str,
    source_repo: Option<&str>,
    limit: usize,
    opts: FederateOptions,
) -> Result<FederatedImpactReport> {
    let workspace = OpenedWorkspace::from_manifest(workspace_path, &opts, Freshness::WalkTree)?;
    federate_impact_in(&workspace, target, source_repo, limit)
}

/// [`federate_impact_with_opts`] over a workspace the caller already opened —
/// with the freshness and [`WorkspaceBound`] it chose.
pub fn federate_impact_in(
    workspace: &OpenedWorkspace,
    target: &str,
    source_repo: Option<&str>,
    limit: usize,
) -> Result<FederatedImpactReport> {
    let workspace_path = workspace.manifest_path.as_path();
    let target = target.trim();
    ensure!(!target.is_empty(), "target symbol must not be empty");
    let bare = bare_symbol_name(target);
    let capped_limit = limit.clamp(1, MAX_FEDERATE_LIMIT);

    if let Some(src) = source_repo {
        ensure!(
            workspace.entries.iter().any(|entry| entry.spec.name == src),
            "--source-repo {src:?} is not declared in {}",
            workspace_path.display()
        );
    }

    // Open the materialized workspace index cache strictly read-only if present
    // and valid. Unusual targets whose `bare` name contains a path/member
    // delimiter fall back to live reads so indexed `bare_name` lookups stay exact.
    let cache_eligible = !bare.contains([':', '.', '/']);
    let cache_reader = if cache_eligible {
        crate::workspace_index::WorkspaceIndexReader::open_read_only(workspace.manifest_path())
    } else {
        None
    };
    // The reader holds one SQLite connection, which is `Send` but not `Sync`,
    // so the parallel step-1 workers share it through a mutex. Its lookups are
    // small indexed reads; serialising them costs little next to a live scan.
    let cache_lock = std::sync::Mutex::new(cache_reader);

    enum QueriedRepo<'a> {
        Live {
            entry: &'a WorkspaceEntry,
            resolved_root: PathBuf,
            files: Vec<ScanFile>,
        },
        Cached {
            entry: &'a WorkspaceEntry,
            resolved_root: PathBuf,
            dynamic_import_count: usize,
        },
    }

    enum ImpactEntryOutcome {
        Refused(FederatedDegradedRepo),
        Unread {
            repo: String,
            staleness: Option<FederatedDegradedRepo>,
            degraded: FederatedDegradedRepo,
        },
        Cached {
            resolved_root: PathBuf,
            staleness: Option<FederatedDegradedRepo>,
            definitions: Vec<FederatedDefinition>,
            defines_target: bool,
            dynamic_import_count: usize,
        },
        Examined {
            resolved_root: PathBuf,
            staleness: Option<FederatedDegradedRepo>,
            definitions: Vec<FederatedDefinition>,
            defines_target: bool,
            files: Vec<ScanFile>,
        },
    }

    // Step 1: Open and scan repositories in parallel (bounded by
    // `min(available_parallelism, 4)`). A repository whose cached stamp in the
    // workspace index matches is answered from the cache without touching
    // `file_payloads`. Otherwise `payload_nodes`/`nodes_fts` are queried for
    // symbol definitions first and `file_payloads` is streamed one row at a
    // time through `ScanFile::keep`, so non-matching payloads are dropped
    // immediately without ever materializing a `Vec<Extraction>`.
    let outcomes = workspace.map_entries_parallel(|entry| {
        let opened = match workspace.open_entry(entry) {
            Ok(opened) => opened,
            Err(refused) => return ImpactEntryOutcome::Refused(refused),
        };
        let staleness =
            opened
                .staleness_reason
                .as_ref()
                .map(|stale_reason| FederatedDegradedRepo {
                    repo: opened.spec.name.clone(),
                    root: opened.resolved_root.display().to_string(),
                    db_path: opened.db_path.display().to_string(),
                    degraded_reason: stale_reason.clone(),
                });
        let spec = &entry.spec;
        // Only the named --source-repo is searched for definitions; every
        // repository is still scanned for uses in step 2.
        let finds_definitions = source_repo.is_none_or(|src| spec.name == src);

        // Cache-hit fast path: verify the cached stamp matches this admitted
        // repository's live (root, db, generation_id, pending_count) and query
        // exported definitions from SQLite without touching `file_payloads`.
        {
            let guard = cache_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(reader) = guard.as_ref() {
                if let Some(dynamic_import_count) = reader.repo_stamp_matches(
                    &spec.name,
                    &opened.resolved_root,
                    &opened.db_path,
                    opened.latest_generation,
                    opened.pending_count,
                ) {
                    let defs_result = if finds_definitions {
                        reader.exported_definitions(&spec.name, bare)
                    } else {
                        Ok(Vec::new())
                    };
                    if let Ok(cached_defs) = defs_result {
                        let definitions: Vec<FederatedDefinition> = cached_defs
                            .into_iter()
                            .filter(|def| {
                                name_matches_target(&def.symbol_name, target, bare)
                                    || name_matches_target(&def.qualified_name, target, bare)
                            })
                            .collect();
                        let defines_target = !definitions.is_empty();
                        return ImpactEntryOutcome::Cached {
                            resolved_root: opened.resolved_root.clone(),
                            staleness,
                            definitions,
                            defines_target,
                            dynamic_import_count,
                        };
                    }
                }
            }
        }

        let mut definitions: Vec<FederatedDefinition> = Vec::new();
        let mut seen_def_names_by_file: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if finds_definitions {
            match opened.store.find_symbol_definitions_matching(target, bare) {
                Ok(stored_defs) => {
                    for def in stored_defs {
                        if importable_stored(&def) {
                            seen_def_names_by_file
                                .entry(def.file_path.clone())
                                .or_default()
                                .insert(def.name.clone());
                            definitions.push(FederatedDefinition {
                                repo: spec.name.clone(),
                                file_path: def.file_path,
                                symbol_name: def.name,
                                qualified_name: def.qualified_name,
                                kind: def.kind,
                                is_exported: def.is_exported,
                            });
                        }
                    }
                }
                Err(err) => {
                    return ImpactEntryOutcome::Unread {
                        repo: opened.spec.name.clone(),
                        staleness,
                        degraded: FederatedDegradedRepo {
                            repo: opened.spec.name.clone(),
                            root: opened.resolved_root.display().to_string(),
                            db_path: opened.db_path.display().to_string(),
                            degraded_reason: format!(
                                "stored definitions could not be queried: {err}"
                            ),
                        },
                    };
                }
            }
        }

        // When `--source-repo` names this repository, step 2 skips its uses
        // unconditionally, so we only need to inspect its exports (if any) and
        // do not retain `ScanFile` records for it.
        let keep_scan_files = source_repo.is_none_or(|src| spec.name != src);
        let mut files: Vec<ScanFile> = Vec::new();
        let visited = workspace.visit_extractions(&opened, |ext| {
            if finds_definitions && !ext.exports.is_empty() {
                let seen_in_file = seen_def_names_by_file
                    .entry(ext.file_path.clone())
                    .or_default();
                for exp in &ext.exports {
                    if name_matches_target(&exp.exported_name, target, bare)
                        && !seen_in_file.contains(&exp.exported_name)
                    {
                        seen_in_file.insert(exp.exported_name.clone());
                        definitions.push(FederatedDefinition {
                            repo: spec.name.clone(),
                            file_path: ext.file_path.clone(),
                            symbol_name: exp.exported_name.clone(),
                            qualified_name: format!("{}::{}", ext.file_path, exp.exported_name),
                            kind: "Export".to_string(),
                            is_exported: true,
                        });
                    }
                }
            }
            if keep_scan_files {
                let scan_file = ScanFile::keep(ext, target, bare);
                if !scan_file.is_empty() {
                    files.push(scan_file);
                }
            }
        });
        if let Err(unread) = visited {
            let degraded_reason = match unread {
                ExtractionsUnread::Failed(err) => {
                    format!("stored extractions could not be decoded: {err}")
                }
                ExtractionsUnread::Stopped(why) => {
                    format!("not examined: {why} while its extractions were being read")
                }
            };
            return ImpactEntryOutcome::Unread {
                repo: opened.spec.name.clone(),
                staleness,
                degraded: FederatedDegradedRepo {
                    repo: opened.spec.name.clone(),
                    root: opened.resolved_root.display().to_string(),
                    db_path: opened.db_path.display().to_string(),
                    degraded_reason,
                },
            };
        }
        let defines_target = !definitions.is_empty();
        ImpactEntryOutcome::Examined {
            resolved_root: opened.resolved_root,
            staleness,
            definitions,
            defines_target,
            files,
        }
    });

    let cache_reader = cache_lock
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut repos_degraded: Vec<FederatedDegradedRepo> = Vec::new();
    let mut repos_unexamined: Vec<String> = Vec::new();
    let mut queried: Vec<QueriedRepo<'_>> = Vec::new();
    let mut defining_repos: Vec<FederatedDefinition> = Vec::new();
    let mut defining_repo_names: BTreeSet<String> = BTreeSet::new();

    for (entry, outcome) in workspace.entries.iter().zip(outcomes) {
        match outcome {
            ImpactEntryOutcome::Refused(refused) => {
                repos_unexamined.push(refused.repo.clone());
                repos_degraded.push(refused);
            }
            ImpactEntryOutcome::Unread {
                repo,
                staleness,
                degraded,
            } => {
                if let Some(stale) = staleness {
                    repos_degraded.push(stale);
                }
                repos_unexamined.push(repo);
                repos_degraded.push(degraded);
            }
            ImpactEntryOutcome::Cached {
                resolved_root,
                staleness,
                definitions,
                defines_target,
                dynamic_import_count,
            } => {
                if let Some(stale) = staleness {
                    repos_degraded.push(stale);
                }
                if defines_target {
                    defining_repo_names.insert(entry.spec.name.clone());
                }
                defining_repos.extend(definitions);
                queried.push(QueriedRepo::Cached {
                    entry,
                    resolved_root,
                    dynamic_import_count,
                });
            }
            ImpactEntryOutcome::Examined {
                resolved_root,
                staleness,
                definitions,
                defines_target,
                files,
            } => {
                if let Some(stale) = staleness {
                    repos_degraded.push(stale);
                }
                if defines_target {
                    defining_repo_names.insert(entry.spec.name.clone());
                }
                defining_repos.extend(definitions);
                queried.push(QueriedRepo::Live {
                    entry,
                    resolved_root,
                    files,
                });
            }
        }
    }

    let repos_queried = queried.len();
    // Which repository an import reaches is answered once, by the owner
    // `devmap workspace links` asks too. What it could not read is part of
    // this answer's incompleteness, never silently nothing.
    let providers = crate::engine::ImportProviders::collect(queried.iter().map(|q| match q {
        QueriedRepo::Live {
            entry,
            resolved_root,
            ..
        }
        | QueriedRepo::Cached {
            entry,
            resolved_root,
            ..
        } => (entry.spec.name.as_str(), resolved_root.as_path()),
    }));
    // The files that hold a definition, per defining repository: an import
    // proves a call only when it reaches one of them.
    let mut defining_files: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for definition in &defining_repos {
        defining_files
            .entry(definition.repo.as_str())
            .or_default()
            .push(definition.file_path.as_str());
    }

    // Step 2: Scan sibling repositories for imports, calls, references, and namesakes.
    let mut hits: Vec<FederatedImpactHit> = Vec::new();
    let mut skipped_dynamic_imports: usize = 0;
    let mut skipped_reexports: usize = 0;
    let mut suppressed_multi_definer_files: usize = 0;

    for repo_item in &queried {
        let entry = match repo_item {
            QueriedRepo::Live { entry, .. } | QueriedRepo::Cached { entry, .. } => *entry,
        };
        let spec = &entry.spec;
        let is_defining_repo = defining_repo_names.contains(&spec.name);
        // Skip the explicit --source-repo or the sole defining repository.
        // When 2+ repos define the symbol, a defining repo only emits hits if a
        // file explicitly imports a *different* defining repo's module (C10).
        if let Some(src) = source_repo {
            if spec.name == src {
                continue;
            }
        } else if defining_repo_names.len() == 1 && is_defining_repo {
            continue;
        }

        let cached_files_storage: Vec<ScanFile>;
        let files: &[ScanFile] = match repo_item {
            QueriedRepo::Live { files, .. } => files.as_slice(),
            QueriedRepo::Cached {
                dynamic_import_count,
                ..
            } => {
                skipped_dynamic_imports += *dynamic_import_count;
                let reader = cache_reader
                    .as_ref()
                    .expect("cached repo requires an open cache reader");
                if let Ok(reexp_names) = reader.reexport_names(&spec.name, bare) {
                    skipped_reexports += reexp_names
                        .iter()
                        .filter(|name| name_matches_target(name, target, bare) || *name == "*")
                        .count();
                }
                cached_files_storage = load_cached_scan_files(
                    reader,
                    &spec.name,
                    target,
                    bare,
                    &providers,
                    &defining_repo_names,
                )?;
                cached_files_storage.as_slice()
            }
        };

        for ext in files {
            // Re-exports referencing another module (not transitively followed).
            skipped_reexports += ext.reexports;

            // Determine whether this file imports a defining repo's module or the
            // target symbol, and how strongly: the best import in the file sets
            // the tier every matching call and reference in it is reported at.
            let mut file_import_evidence: Option<(String, ImportTier)> = None;
            let raise =
                |evidence: &mut Option<(String, ImportTier)>, detail: &str, tier: ImportTier| {
                    if evidence.as_ref().is_none_or(|(_, held)| *held < tier) {
                        *evidence = Some((detail.to_string(), tier));
                    }
                };
            let mut explicit_symbol_import = false;
            let mut imported_aliases: Vec<String> = Vec::new();

            for imp in &ext.imports {
                if imp.path_load.is_some() {
                    skipped_dynamic_imports += 1;
                    continue;
                }
                let specifier = imp.module_specifier.trim();
                let imports_target_name = imp
                    .imported_names
                    .iter()
                    .any(|n| name_matches_target(n, target, bare))
                    || name_matches_target(specifier, target, bare);

                let provisions: Vec<crate::engine::Provision<'_>> = providers
                    .providers_of(&spec.name, &ext.file_path, specifier)
                    .into_iter()
                    .filter(|provision| defining_repo_names.contains(provision.repo))
                    .collect();
                // Prefer an import that reaches a defining file over one that
                // only reaches the defining repository.
                let matched_provider = provisions
                    .iter()
                    .find(|provision| {
                        defining_files.get(provision.repo).is_some_and(|files| {
                            files.iter().any(|file| provision.reach.reaches(file))
                        })
                    })
                    .map(|provision| (provision, true))
                    .or_else(|| provisions.first().map(|provision| (provision, false)));

                // Track local aliases for imported target symbol (e.g. `from m import Foo as Bar`).
                if imports_target_name {
                    for (orig, local) in imp.imported_names.iter().zip(imp.local_names.iter()) {
                        if name_matches_target(orig, target, bare)
                            && !local.is_empty()
                            && local != bare
                        {
                            imported_aliases.push(local.clone());
                        }
                    }
                    if let Some(alias) = &imp.alias {
                        if !alias.is_empty() && alias != bare {
                            imported_aliases.push(alias.clone());
                        }
                    }
                }

                if let Some((provision, reaches_definition)) = matched_provider {
                    let prov_repo = provision.repo;
                    let ev = provision.evidence;
                    let (detail, tier) = if reaches_definition {
                        (
                            format!("imports `{specifier}` from `{prov_repo}` ({ev})"),
                            ImportTier::DefiningPackage,
                        )
                    } else {
                        (
                            format!(
                                "imports `{specifier}` from `{prov_repo}` ({ev}), a module that holds no definition of `{bare}`"
                            ),
                            ImportTier::DefiningRepo,
                        )
                    };
                    raise(&mut file_import_evidence, &detail, tier);
                    if imports_target_name || !specifier.is_empty() {
                        if imports_target_name && reaches_definition {
                            explicit_symbol_import = true;
                        }
                        let confidence = match (reaches_definition, imports_target_name) {
                            (true, true) => 0.85,
                            (true, false) => 0.75,
                            (false, true) => 0.6,
                            (false, false) => 0.5,
                        };
                        hits.push(FederatedImpactHit {
                            repo: spec.name.clone(),
                            file_path: ext.file_path.clone(),
                            kind: FederatedHitKind::CrossRepoImport,
                            confidence,
                            matched_name: if imports_target_name {
                                bare.to_string()
                            } else {
                                specifier.to_string()
                            },
                            enclosing_symbol: None,
                            byte_start: imp.span.start_byte,
                            byte_end: imp.span.end_byte,
                            evidence: detail,
                        });
                    }
                } else if imports_target_name && !is_defining_repo {
                    // A name equal to the target, from a module no registered
                    // repository is shown to provide: `from vendor_pkg import
                    // Store` says nothing about whose `Store` it is.
                    let mut detail = format!(
                        "imports `{bare}` via `{specifier}`, which no registered repository is shown to provide"
                    );
                    // A top-level module file (`lib.py`) is not taken as
                    // evidence: `utils`, `config` and `conftest` exist in
                    // most repositories, so a file name would claim imports
                    // for whichever registered repository happens to have one.
                    if ext.language == "python" {
                        detail.push_str(
                            " (a Python module is credited to a repository through a package \
                             directory with `__init__.py`; a top-level module file is not taken as \
                             evidence)",
                        );
                    }
                    raise(&mut file_import_evidence, &detail, ImportTier::NameOnly);
                    hits.push(FederatedImpactHit {
                        repo: spec.name.clone(),
                        file_path: ext.file_path.clone(),
                        kind: FederatedHitKind::CrossRepoImport,
                        confidence: 0.5,
                        matched_name: bare.to_string(),
                        enclosing_symbol: None,
                        byte_start: imp.span.start_byte,
                        byte_end: imp.span.end_byte,
                        evidence: detail,
                    });
                }
            }

            // C10: When a repo also defines the symbol itself, do not misreport
            // intra-repo calls/refs as cross-repo unless the file imports another
            // defining repo's module — and record that suppression honestly.
            if is_defining_repo && file_import_evidence.is_none() {
                if ext
                    .calls
                    .iter()
                    .any(|c| name_matches_target(&c.callee_name, target, bare))
                    || ext
                        .references
                        .iter()
                        .any(|r| name_matches_target(&r.name, target, bare))
                {
                    suppressed_multi_definer_files += 1;
                }
                continue;
            }

            let matches_name_or_alias = |candidate: &str| -> bool {
                name_matches_target(candidate, target, bare)
                    || imported_aliases
                        .iter()
                        .any(|alias| name_matches_target(candidate, alias, alias))
            };

            // Calls matching target (or aliased import of target)
            for call in &ext.calls {
                if matches_name_or_alias(&call.callee_name) {
                    let (kind, confidence, evidence) = if let Some((imp_ev, tier)) =
                        &file_import_evidence
                    {
                        match tier {
                            ImportTier::DefiningPackage => (
                                FederatedHitKind::ImportAndCall,
                                if explicit_symbol_import { 0.90 } else { 0.85 },
                                format!("calls `{}` in file that {imp_ev}", call.callee_name),
                            ),
                            ImportTier::DefiningRepo => (
                                FederatedHitKind::DefiningRepoImportAndCall,
                                0.6,
                                format!("calls `{}` in file that {imp_ev}", call.callee_name),
                            ),
                            ImportTier::NameOnly => (
                                FederatedHitKind::NamesakeCall,
                                0.5,
                                format!("namesake call `{}`; the file {imp_ev}", call.callee_name),
                            ),
                        }
                    } else {
                        (
                            FederatedHitKind::NamesakeCall,
                            0.45,
                            format!(
                                "namesake call `{}` without a verified cross-repo module import",
                                call.callee_name
                            ),
                        )
                    };
                    hits.push(FederatedImpactHit {
                        repo: spec.name.clone(),
                        file_path: ext.file_path.clone(),
                        kind,
                        confidence,
                        matched_name: call.callee_name.clone(),
                        enclosing_symbol: call.caller_symbol.clone(),
                        byte_start: call.span.start_byte,
                        byte_end: call.span.end_byte,
                        evidence,
                    });
                }
            }

            // Non-call references matching target (or aliased import of target)
            for reference in &ext.references {
                if matches_name_or_alias(&reference.name) {
                    let (kind, confidence, evidence) = if let Some((imp_ev, tier)) =
                        &file_import_evidence
                    {
                        let (kind, confidence) = match tier {
                            ImportTier::DefiningPackage => {
                                (FederatedHitKind::ImportAndReference, 0.85)
                            }
                            ImportTier::DefiningRepo => {
                                (FederatedHitKind::DefiningRepoImportAndReference, 0.6)
                            }
                            ImportTier::NameOnly => (FederatedHitKind::NamesakeReference, 0.5),
                        };
                        (
                            kind,
                            confidence,
                            format!(
                                "references `{}` ({:?}) in file that {imp_ev}",
                                reference.name, reference.kind
                            ),
                        )
                    } else {
                        (
                            FederatedHitKind::NamesakeReference,
                            0.45,
                            format!(
                                "namesake reference `{}` ({:?}) without a verified cross-repo module import",
                                reference.name, reference.kind
                            ),
                        )
                    };
                    hits.push(FederatedImpactHit {
                        repo: spec.name.clone(),
                        file_path: ext.file_path.clone(),
                        kind,
                        confidence,
                        matched_name: reference.name.clone(),
                        enclosing_symbol: reference.enclosing_symbol.clone(),
                        byte_start: reference.span.start_byte,
                        byte_end: reference.span.end_byte,
                        evidence,
                    });
                }
            }
        }
    }

    // Deduplicate identical (repo, file_path, byte_start, byte_end, matched_name), keeping highest confidence.
    let mut deduped: BTreeMap<(String, String, usize, usize, String), FederatedImpactHit> =
        BTreeMap::new();
    for hit in hits {
        let key = (
            hit.repo.clone(),
            hit.file_path.clone(),
            hit.byte_start,
            hit.byte_end,
            hit.matched_name.clone(),
        );
        match deduped.get(&key) {
            Some(existing) if existing.confidence >= hit.confidence => {}
            _ => {
                deduped.insert(key, hit);
            }
        }
    }

    let mut all_hits: Vec<FederatedImpactHit> = deduped.into_values().collect();
    all_hits.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.byte_start.cmp(&b.byte_start))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.matched_name.cmp(&b.matched_name))
    });

    defining_repos.sort_by(|a, b| {
        (&a.repo, &a.file_path, &a.qualified_name).cmp(&(&b.repo, &b.file_path, &b.qualified_name))
    });

    let total = all_hits.len();
    let truncated = total > capped_limit;
    if truncated {
        all_hits.truncate(capped_limit);
    }
    let shown = all_hits.len();

    let mut walk_incomplete_reasons = Vec::new();
    if repos_queried == 0 {
        walk_incomplete_reasons.push("zero workspace repositories were queried".to_string());
    }
    if !repos_degraded.is_empty() {
        walk_incomplete_reasons.push(format!(
            "{} declared repository store(s) were degraded, stale, or unreadable",
            repos_degraded.len()
        ));
    }
    // A manifest that could not be read takes the modules it declares with it,
    // and every import of them reads as a namesake.
    for gap in &providers.gaps {
        walk_incomplete_reasons.push(format!(
            "{}: {} (imports it would prove are reported as namesakes)",
            gap.repo, gap.reason
        ));
    }
    if defining_repos.is_empty() {
        walk_incomplete_reasons.push(
            "no exported definition of target symbol was found in any queried workspace repository (hits are namesake candidates only)"
                .to_string(),
        );
    }
    if skipped_dynamic_imports > 0 {
        walk_incomplete_reasons.push(format!(
            "skipped {skipped_dynamic_imports} dynamic path-loaded import(s) that cannot be resolved statically across repositories"
        ));
    }
    if skipped_reexports > 0 {
        walk_incomplete_reasons.push(format!(
            "encountered {skipped_reexports} re-export(s) that are not transitively followed across repositories"
        ));
    }
    if suppressed_multi_definer_files > 0 {
        walk_incomplete_reasons.push(format!(
            "suppressed namesake references in {suppressed_multi_definer_files} file(s) inside co-defining repositories lacking an explicit cross-repo import"
        ));
    }
    if truncated {
        walk_incomplete_reasons.push(format!(
            "result set truncated to {shown} of {total} hits (limit={capped_limit})"
        ));
    }
    let walk_incomplete = !walk_incomplete_reasons.is_empty();

    Ok(FederatedImpactReport {
        target: target.to_string(),
        workspace_path: workspace_path.display().to_string(),
        root_confinement: workspace.root_confinement.clone(),
        defining_repos,
        repos_queried,
        repos_degraded,
        repos_unexamined,
        walk_incomplete,
        walk_incomplete_reasons,
        truncated,
        total,
        shown,
        hits: all_hits,
    })
}

/// Join persisted 64-bit clone hashes across sibling repositories declared in `workspace_path`.
pub fn federate_clones(
    workspace_path: &Path,
    kind: Option<devmap_analyze::CloneKind>,
    min_nodes: u32,
    cross_repo_only: bool,
    limit: usize,
) -> Result<FederatedCloneReport> {
    federate_clones_with_opts(
        workspace_path,
        kind,
        min_nodes,
        cross_repo_only,
        limit,
        FederateOptions::default(),
    )
}

/// [`federate_clones`] with explicit root-confinement options.
pub fn federate_clones_with_opts(
    workspace_path: &Path,
    kind: Option<devmap_analyze::CloneKind>,
    min_nodes: u32,
    cross_repo_only: bool,
    limit: usize,
    opts: FederateOptions,
) -> Result<FederatedCloneReport> {
    let workspace = OpenedWorkspace::from_manifest(workspace_path, &opts, Freshness::WalkTree)?;
    federate_clones_in(&workspace, kind, min_nodes, cross_repo_only, limit)
}

/// [`federate_clones_with_opts`] over a workspace the caller already opened —
/// with the freshness and [`WorkspaceBound`] it chose.
pub fn federate_clones_in(
    workspace: &OpenedWorkspace,
    kind: Option<devmap_analyze::CloneKind>,
    min_nodes: u32,
    cross_repo_only: bool,
    limit: usize,
) -> Result<FederatedCloneReport> {
    use devmap_analyze::clones::MAX_GROUP_MEMBERS;
    use devmap_analyze::CloneKind;
    use devmap_extract::model::SymbolKind;

    let workspace_path = workspace.manifest_path.as_path();
    let capped_limit = limit.clamp(1, MAX_FEDERATE_LIMIT);

    let mut repos_queried: usize = 0;
    let mut repos_degraded: Vec<FederatedDegradedRepo> = Vec::new();
    let mut repos_unexamined: Vec<String> = Vec::new();
    let mut signed_symbols: usize = 0;
    let mut unsigned_symbols: usize = 0;
    let mut all_candidates: Vec<(String, devmap_analyze::CloneCandidate)> = Vec::new();

    for entry in &workspace.entries {
        let opened = match workspace.open_entry(entry) {
            Ok(opened) => opened,
            Err(refused) => {
                repos_unexamined.push(refused.repo.clone());
                repos_degraded.push(refused);
                continue;
            }
        };
        let (repo_candidates, repo_unsigned) = match opened.store.latest_clone_candidates() {
            Ok(pair) => pair,
            Err(err) => {
                repos_unexamined.push(opened.spec.name.clone());
                repos_degraded.push(FederatedDegradedRepo {
                    repo: opened.spec.name.clone(),
                    root: opened.resolved_root.display().to_string(),
                    db_path: opened.db_path.display().to_string(),
                    degraded_reason: format!(
                        "clone candidates could not be read from store: {err}"
                    ),
                });
                continue;
            }
        };
        if let Some(stale_reason) = &opened.staleness_reason {
            repos_degraded.push(FederatedDegradedRepo {
                repo: opened.spec.name.clone(),
                root: opened.resolved_root.display().to_string(),
                db_path: opened.db_path.display().to_string(),
                degraded_reason: stale_reason.clone(),
            });
        }
        repos_queried += 1;
        signed_symbols += repo_candidates.len();
        unsigned_symbols += repo_unsigned;
        let repo_name = opened.spec.name.clone();
        all_candidates.extend(
            repo_candidates
                .into_iter()
                .map(|candidate| (repo_name.clone(), candidate)),
        );
        // `opened` drops here so only one store is open at a time.
    }

    let mut by_exact: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut by_structural: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, (_, candidate)) in all_candidates.iter().enumerate() {
        by_exact.entry(candidate.exact).or_default().push(index);
        if matches!(candidate.kind, SymbolKind::Function | SymbolKind::Method) {
            by_structural
                .entry(candidate.structural)
                .or_default()
                .push(index);
        }
    }

    let build_group =
        |group_kind: CloneKind, signature: u64, member_indices: &[usize]| -> FederatedCloneGroup {
            let min_group_nodes = member_indices
                .iter()
                .map(|index| all_candidates[*index].1.nodes)
                .min()
                .unwrap_or(0);
            let repos_set: BTreeSet<String> = member_indices
                .iter()
                .map(|index| all_candidates[*index].0.clone())
                .collect();
            let repos: Vec<String> = repos_set.into_iter().collect();
            let cross_repo = repos.len() >= 2;
            let mut members: Vec<FederatedCloneMember> = member_indices
                .iter()
                .map(|index| {
                    let (repo, candidate) = &all_candidates[*index];
                    FederatedCloneMember {
                        repo: repo.clone(),
                        file_path: candidate.file_path.clone(),
                        symbol_name: candidate.symbol_name.clone(),
                        qualified_name: candidate.qualified_name.clone(),
                        span_start: candidate.span_start,
                        span_end: candidate.span_end,
                    }
                })
                .collect();
            members.sort_by(|a, b| {
                (&a.repo, &a.file_path, a.span_start, &a.symbol_name).cmp(&(
                    &b.repo,
                    &b.file_path,
                    b.span_start,
                    &b.symbol_name,
                ))
            });
            let members_omitted = members.len().saturating_sub(MAX_GROUP_MEMBERS);
            members.truncate(MAX_GROUP_MEMBERS);
            FederatedCloneGroup {
                kind: group_kind,
                signature,
                min_nodes: min_group_nodes,
                repos,
                cross_repo,
                members,
                members_omitted,
            }
        };

    let mut groups: Vec<FederatedCloneGroup> = Vec::new();
    if kind.is_none_or(|wanted| wanted == CloneKind::Exact) {
        for (signature, members) in &by_exact {
            if members.len() < 2 {
                continue;
            }
            let group = build_group(CloneKind::Exact, *signature, members);
            if group.min_nodes >= min_nodes && (!cross_repo_only || group.cross_repo) {
                groups.push(group);
            }
        }
    }
    if kind.is_none_or(|wanted| wanted == CloneKind::Structural) {
        for (signature, members) in &by_structural {
            if members.len() < 2 {
                continue;
            }
            // Same rule as `devmap_analyze::group_clones`: drop structural groups
            // whose members are all byte-identical so they are not reported twice.
            let distinct_exact: HashSet<u64> = members
                .iter()
                .map(|index| all_candidates[*index].1.exact)
                .collect();
            if distinct_exact.len() < 2 {
                continue;
            }
            let group = build_group(CloneKind::Structural, *signature, members);
            if group.min_nodes >= min_nodes && (!cross_repo_only || group.cross_repo) {
                groups.push(group);
            }
        }
    }

    groups.sort_by(|a, b| {
        b.min_nodes
            .cmp(&a.min_nodes)
            .then_with(|| {
                (b.members.len() + b.members_omitted).cmp(&(a.members.len() + a.members_omitted))
            })
            .then_with(|| a.signature.cmp(&b.signature))
            .then_with(|| {
                matches!(a.kind, CloneKind::Structural)
                    .cmp(&matches!(b.kind, CloneKind::Structural))
            })
    });

    let total = groups.len();
    let truncated = total > capped_limit;
    if truncated {
        groups.truncate(capped_limit);
    }
    let shown = groups.len();

    let mut walk_incomplete_reasons = Vec::new();
    if repos_queried == 0 {
        walk_incomplete_reasons.push("zero workspace repositories were queried".to_string());
    }
    if !repos_degraded.is_empty() {
        walk_incomplete_reasons.push(format!(
            "{} declared repository store(s) were degraded, stale, or unreadable",
            repos_degraded.len()
        ));
    }
    if truncated {
        walk_incomplete_reasons.push(format!(
            "result set truncated to {shown} of {total} clone groups (limit={capped_limit})"
        ));
    }
    let walk_incomplete = !walk_incomplete_reasons.is_empty();

    Ok(FederatedCloneReport {
        workspace_path: workspace_path.display().to_string(),
        root_confinement: workspace.root_confinement.clone(),
        repos_queried,
        repos_degraded,
        repos_unexamined,
        walk_incomplete,
        walk_incomplete_reasons,
        signed_symbols,
        unsigned_symbols,
        shown,
        total,
        truncated,
        groups,
    })
}

/// Compact per-file summary retained from one store's extractions for direct
/// cross-repo consumer matching in [`federate_dead_in`].
struct DeadScanFile {
    file_path: String,
    imports: Vec<devmap_extract::model::ExtractedImport>,
    /// Bare names of calls and non-receiver-slot references in this file.
    used_bare_names: HashSet<String>,
    /// Re-exports referencing another module (not transitively followed).
    reexports: usize,
    /// Dynamic path-loaded imports skipped during static resolution.
    dynamic_imports: usize,
}

impl DeadScanFile {
    fn from_extraction(ext: devmap_extract::model::Extraction) -> Self {
        let reexports = ext
            .exports
            .iter()
            .filter(|exp| exp.module_specifier.is_some())
            .count();
        let mut dynamic_imports = 0usize;
        let mut imports = Vec::new();
        for imp in ext.imports {
            if imp.path_load.is_some() {
                dynamic_imports += 1;
            } else {
                imports.push(imp);
            }
        }
        let mut used_bare_names = HashSet::new();
        for call in &ext.calls {
            let bare = bare_symbol_name(&call.callee_name);
            if !bare.is_empty() {
                used_bare_names.insert(bare.to_string());
            }
        }
        for reference in &ext.references {
            if devmap_extract::model::is_receiver_slot(reference) {
                continue;
            }
            let bare = bare_symbol_name(&reference.name);
            if !bare.is_empty() {
                used_bare_names.insert(bare.to_string());
            }
        }
        Self {
            file_path: ext.file_path,
            imports,
            used_bare_names,
            reexports,
            dynamic_imports,
        }
    }
}

/// Annotate exported symbols exempted by `EXPORTED_NOT_EXAMINED_REASON` with direct
/// cross-repository consumer counts across sibling repositories declared in `workspace_path`.
pub fn federate_dead(
    workspace_path: &Path,
    repo: Option<&str>,
    unconsumed_only: bool,
    limit: usize,
) -> Result<FederatedDeadReport> {
    federate_dead_with_opts(
        workspace_path,
        repo,
        unconsumed_only,
        limit,
        FederateOptions::default(),
    )
}

/// [`federate_dead`] with explicit root-confinement options.
pub fn federate_dead_with_opts(
    workspace_path: &Path,
    repo: Option<&str>,
    unconsumed_only: bool,
    limit: usize,
    opts: FederateOptions,
) -> Result<FederatedDeadReport> {
    let workspace = OpenedWorkspace::from_manifest(workspace_path, &opts, Freshness::WalkTree)?;
    federate_dead_in(&workspace, repo, unconsumed_only, limit)
}

/// [`federate_dead_with_opts`] over a workspace the caller already opened —
/// with the freshness and [`WorkspaceBound`] it chose.
pub fn federate_dead_in(
    workspace: &OpenedWorkspace,
    repo_filter: Option<&str>,
    unconsumed_only: bool,
    limit: usize,
) -> Result<FederatedDeadReport> {
    let workspace_path = workspace.manifest_path.as_path();
    let capped_limit = limit.clamp(1, MAX_FEDERATE_LIMIT);

    if let Some(target_repo) = repo_filter {
        ensure!(
            workspace
                .entries
                .iter()
                .any(|entry| entry.spec.name == target_repo),
            "--repo {target_repo:?} is not declared in {}",
            workspace_path.display()
        );
    }

    struct ExportedCandidate {
        repo: String,
        file_path: String,
        symbol_name: String,
        bare_name: String,
        exemption_reason: String,
    }

    let mut repos_degraded: Vec<FederatedDegradedRepo> = Vec::new();
    let mut repos_unexamined: Vec<String> = Vec::new();
    let mut queried: Vec<(String, PathBuf, Vec<DeadScanFile>)> = Vec::new();
    let mut candidates: Vec<ExportedCandidate> = Vec::new();
    let mut candidates_by_repo: HashMap<String, Vec<usize>> = HashMap::new();

    // Pass 1: open and drop one repository store at a time, collecting exported
    // dead-symbol exemptions and compact file summaries for direct import matching.
    for entry in &workspace.entries {
        let opened = match workspace.open_entry(entry) {
            Ok(opened) => opened,
            Err(refused) => {
                repos_unexamined.push(refused.repo.clone());
                repos_degraded.push(refused);
                continue;
            }
        };
        let collect_candidates = repo_filter.is_none_or(|r| r == opened.spec.name);
        let dead_rows = if collect_candidates {
            match opened.store.latest_dead_symbols() {
                Ok(rows) => rows,
                Err(err) => {
                    repos_unexamined.push(opened.spec.name.clone());
                    repos_degraded.push(FederatedDegradedRepo {
                        repo: opened.spec.name.clone(),
                        root: opened.resolved_root.display().to_string(),
                        db_path: opened.db_path.display().to_string(),
                        degraded_reason: format!(
                            "dead-symbol rows could not be read from store: {err}"
                        ),
                    });
                    continue;
                }
            }
        } else {
            Vec::new()
        };
        let extractions = match workspace.read_extractions(&opened) {
            Ok(extractions) => extractions,
            Err(unread) => {
                let degraded_reason = match unread {
                    ExtractionsUnread::Failed(err) => {
                        format!("stored extractions could not be decoded: {err}")
                    }
                    ExtractionsUnread::Stopped(why) => {
                        format!("not examined: {why} while its extractions were being read")
                    }
                };
                repos_unexamined.push(opened.spec.name.clone());
                repos_degraded.push(FederatedDegradedRepo {
                    repo: opened.spec.name.clone(),
                    root: opened.resolved_root.display().to_string(),
                    db_path: opened.db_path.display().to_string(),
                    degraded_reason,
                });
                continue;
            }
        };
        if let Some(stale_reason) = &opened.staleness_reason {
            repos_degraded.push(FederatedDegradedRepo {
                repo: opened.spec.name.clone(),
                root: opened.resolved_root.display().to_string(),
                db_path: opened.db_path.display().to_string(),
                degraded_reason: stale_reason.clone(),
            });
        }

        let repo_name = opened.spec.name.clone();
        for row in dead_rows {
            if !row.is_exempt {
                continue;
            }
            let Some(reason) = row.exemption_reason else {
                continue;
            };
            if reason != devmap_analyze::EXPORTED_NOT_EXAMINED_REASON {
                continue;
            }
            let bare_name = bare_symbol_name(&row.symbol_name).to_string();
            if bare_name.is_empty() {
                continue;
            }
            let idx = candidates.len();
            candidates.push(ExportedCandidate {
                repo: repo_name.clone(),
                file_path: row.file_path,
                symbol_name: row.symbol_name,
                bare_name,
                exemption_reason: reason,
            });
            candidates_by_repo
                .entry(repo_name.clone())
                .or_default()
                .push(idx);
        }

        let files: Vec<DeadScanFile> = extractions
            .into_iter()
            .map(DeadScanFile::from_extraction)
            .collect();
        queried.push((repo_name, opened.resolved_root.clone(), files));
        // `opened` drops here so only one store is open at a time.
    }

    let repos_queried = queried.len();
    let providers = crate::engine::ImportProviders::collect(
        queried
            .iter()
            .map(|(name, root, _)| (name.as_str(), root.as_path())),
    );

    let mut skipped_reexports: usize = 0;
    let mut skipped_dynamic_imports: usize = 0;
    // Per candidate index: map from (consumer_repo, consumer_file_path) -> evidence string.
    let mut consumers_by_candidate: Vec<BTreeMap<(String, String), String>> =
        vec![BTreeMap::new(); candidates.len()];

    // Pass 2: direct cross-repo consumer matching via `ImportProviders` (no transitive re-export closure).
    for (consumer_repo, _, files) in &queried {
        for file in files {
            skipped_reexports += file.reexports;
            skipped_dynamic_imports += file.dynamic_imports;

            if candidates_by_repo.is_empty() {
                continue;
            }

            for imp in &file.imports {
                let specifier = imp.module_specifier.trim();
                if specifier.is_empty() {
                    continue;
                }
                let provisions = providers.providers_of(consumer_repo, &file.file_path, specifier);
                if provisions.is_empty() {
                    continue;
                }
                for provision in provisions {
                    let Some(candidate_indices) = candidates_by_repo.get(provision.repo) else {
                        continue;
                    };
                    for &cand_idx in candidate_indices {
                        let cand = &candidates[cand_idx];
                        if !provision.reach.reaches(&cand.file_path) {
                            continue;
                        }
                        let explicit_import = imp
                            .imported_names
                            .iter()
                            .any(|n| name_matches_target(n, &cand.symbol_name, &cand.bare_name))
                            || name_matches_target(specifier, &cand.symbol_name, &cand.bare_name);
                        let matched_use = explicit_import
                            || file.used_bare_names.contains(&cand.bare_name)
                            || imp.imported_names.iter().zip(imp.local_names.iter()).any(
                                |(orig, local)| {
                                    name_matches_target(orig, &cand.symbol_name, &cand.bare_name)
                                        && !local.is_empty()
                                        && file.used_bare_names.contains(local)
                                },
                            );
                        if !matched_use {
                            continue;
                        }
                        let evidence = format!(
                            "imports `{specifier}` from `{}` ({})",
                            provision.repo, provision.evidence
                        );
                        consumers_by_candidate[cand_idx]
                            .entry((consumer_repo.clone(), file.file_path.clone()))
                            .or_insert(evidence);
                    }
                }
            }
        }
    }

    let walk_cannot_confirm_dead = skipped_reexports > 0
        || skipped_dynamic_imports > 0
        || !repos_degraded.is_empty()
        || !providers.gaps.is_empty()
        || repos_queried == 0;

    let mut all_symbols: Vec<FederatedDeadSymbol> = Vec::with_capacity(candidates.len());
    let mut consumed_count: usize = 0;
    let mut zero_consumer_count: usize = 0;

    for (cand, consumer_map) in candidates.into_iter().zip(consumers_by_candidate) {
        let direct_consumer_count = consumer_map.len();
        let status = if direct_consumer_count > 0 {
            consumed_count += 1;
            FederatedDeadStatus::Consumed
        } else {
            zero_consumer_count += 1;
            if walk_cannot_confirm_dead {
                FederatedDeadStatus::UnverifiedCandidate
            } else {
                FederatedDeadStatus::NoWorkspaceConsumers
            }
        };
        if unconsumed_only && direct_consumer_count > 0 {
            continue;
        }
        let sample_consumers = consumer_map
            .into_iter()
            .take(MAX_SAMPLE_CONSUMERS)
            .map(|((repo, file_path), evidence)| FederatedDeadConsumer {
                repo,
                file_path,
                evidence,
            })
            .collect();
        all_symbols.push(FederatedDeadSymbol {
            repo: cand.repo,
            file_path: cand.file_path,
            symbol_name: cand.symbol_name,
            exemption_reason: cand.exemption_reason,
            status,
            direct_consumer_count,
            sample_consumers,
        });
    }

    let total_exported_candidates = consumed_count + zero_consumer_count;

    // Zero-consumer candidates first, then deterministic location order.
    all_symbols.sort_by(|a, b| {
        a.direct_consumer_count
            .cmp(&b.direct_consumer_count)
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.symbol_name.cmp(&b.symbol_name))
    });

    let total = all_symbols.len();
    let truncated = total > capped_limit;
    if truncated {
        all_symbols.truncate(capped_limit);
    }
    let shown = all_symbols.len();

    let mut walk_incomplete_reasons = Vec::new();
    if repos_queried == 0 {
        walk_incomplete_reasons.push("zero workspace repositories were queried".to_string());
    }
    if !repos_degraded.is_empty() {
        walk_incomplete_reasons.push(format!(
            "{} declared repository store(s) were degraded, stale, or unreadable",
            repos_degraded.len()
        ));
    }
    for gap in &providers.gaps {
        walk_incomplete_reasons.push(format!(
            "{}: {} (direct cross-repo imports from this repository may be missed)",
            gap.repo, gap.reason
        ));
    }
    if skipped_dynamic_imports > 0 {
        walk_incomplete_reasons.push(format!(
            "skipped {skipped_dynamic_imports} dynamic path-loaded import(s) that cannot be resolved statically across repositories (zero-consumer symbols are unverified candidates, not confirmed dead code)"
        ));
    }
    if skipped_reexports > 0 {
        walk_incomplete_reasons.push(format!(
            "encountered {skipped_reexports} re-export(s) that are not transitively followed across repositories (zero-consumer symbols are unverified candidates, not confirmed dead code)"
        ));
    }
    if truncated {
        walk_incomplete_reasons.push(format!(
            "result set truncated to {shown} of {total} exported symbols (limit={capped_limit})"
        ));
    }
    let walk_incomplete = !walk_incomplete_reasons.is_empty();

    Ok(FederatedDeadReport {
        workspace_path: workspace_path.display().to_string(),
        root_confinement: workspace.root_confinement.clone(),
        repos_queried,
        repos_degraded,
        repos_unexamined,
        walk_incomplete,
        walk_incomplete_reasons,
        skipped_reexports,
        total_exported_candidates,
        consumed_count,
        zero_consumer_count,
        shown,
        total,
        truncated,
        symbols: all_symbols,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch(name: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-federate-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn degraded_stores_are_reported_never_silently_zero() {
        let root = scratch("degraded");
        let missing_repo = root.join("missing-store-repo");
        let damaged_repo = root.join("damaged-store-repo");
        let bad_schema_repo = root.join("bad-schema-repo");
        std::fs::create_dir_all(&missing_repo).unwrap();
        std::fs::create_dir_all(&damaged_repo).unwrap();
        std::fs::create_dir_all(&bad_schema_repo).unwrap();

        // Damaged store: random non-SQLite bytes
        let damaged_db = devmap_extract::paths::store_path(&damaged_repo);
        std::fs::create_dir_all(damaged_db.parent().unwrap()).unwrap();
        std::fs::write(&damaged_db, b"not a sqlite database").unwrap();

        // Schema-mismatched store: valid SQLite with user_version = 1
        let bad_schema_db = devmap_extract::paths::store_path(&bad_schema_repo);
        std::fs::create_dir_all(bad_schema_db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&bad_schema_db).unwrap();
            conn.execute_batch("PRAGMA user_version = 1; CREATE TABLE t(x INT);")
                .unwrap();
        }

        // Only the Unix symlink case below adds to it.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut repos = vec![
            serde_json::json!({"name": "missing", "root": missing_repo}),
            serde_json::json!({"name": "damaged", "root": damaged_repo}),
            serde_json::json!({"name": "bad-schema", "root": bad_schema_repo}),
        ];

        #[cfg(unix)]
        let symlink_repo = {
            let sr = root.join("symlink-store-repo");
            std::fs::create_dir_all(&sr).unwrap();
            let sdb = devmap_extract::paths::store_path(&sr);
            std::fs::create_dir_all(sdb.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&bad_schema_db, &sdb).unwrap();
            repos.push(serde_json::json!({"name": "symlinked", "root": sr}));
            sr
        };
        #[cfg(not(unix))]
        let _ = ();

        let ws_path = root.join("workspace.json");
        std::fs::write(
            &ws_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": repos,
            }))
            .unwrap(),
        )
        .unwrap();

        let status = federate_status(&ws_path).unwrap();
        assert_eq!(status.repos_queried, 0);
        assert!(status.walk_incomplete);
        #[cfg(unix)]
        {
            let _ = symlink_repo;
            assert_eq!(status.repos_degraded.len(), 4);
            let sym_deg = status
                .repos_degraded
                .iter()
                .find(|d| d.repo == "symlinked")
                .expect("symlinked repo must be degraded");
            assert!(
                sym_deg.degraded_reason.contains("symlink"),
                "{}",
                sym_deg.degraded_reason
            );
        }

        let impact = federate_impact(&ws_path, "ComputeScore", None, 50).unwrap();
        assert_eq!(impact.repos_queried, 0);
        assert!(impact.walk_incomplete);
        assert!(!impact.repos_degraded.is_empty());

        // C11: relative root resolves against workspace.json directory, and absolute db outside root is refused.
        let outside_db = root.join("outside.sqlite");
        std::fs::write(&outside_db, b"dummy").unwrap();
        let ws_rel = root.join("workspace-rel.json");
        std::fs::write(
            &ws_rel,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "escaping-db", "root": "missing-store-repo", "db": outside_db}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let rel_status = federate_status(&ws_rel).unwrap();
        assert_eq!(rel_status.repos_degraded.len(), 1);
        assert!(
            rel_status.repos_degraded[0]
                .degraded_reason
                .contains("escapes repository root"),
            "{}",
            rel_status.repos_degraded[0].degraded_reason
        );

        // C11: external absolute root (e.g. "/") is refused unless allow_external_roots=true.
        let ws_ext = root.join("workspace-ext.json");
        std::fs::write(
            &ws_ext,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "host-root", "root": "/"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let ext_status = federate_status(&ws_ext).unwrap();
        assert_eq!(ext_status.repos_degraded.len(), 1);
        assert!(
            ext_status.repos_degraded[0]
                .degraded_reason
                .contains("lies outside workspace directory"),
            "{}",
            ext_status.repos_degraded[0].degraded_reason
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A confined root is admitted only when its resolved location lies inside
    /// the manifest's resolved directory: `link/repo` under the workspace,
    /// with `link` pointing outside it, is refused unless external roots were
    /// allowed.
    #[cfg(unix)]
    #[test]
    fn confined_roots_must_resolve_inside_the_manifest_directory() {
        let root = scratch("canonical-confinement");
        let ws_dir = root.join("ws");
        let outside_repo = root.join("outside").join("repo");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&outside_repo).unwrap();
        std::fs::create_dir_all(ws_dir.join("inside")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), ws_dir.join("link")).unwrap();

        let confined = RootConfinement {
            confined: true,
            reason: "test".to_string(),
        };
        let open = RootConfinement {
            confined: false,
            reason: "test".to_string(),
        };
        let spec = |raw: &str| FederatedRepoSpec {
            name: "r".to_string(),
            root: PathBuf::from(raw),
            db: None,
        };

        let err = admit_root(&ws_dir, &spec("link/repo"), &confined)
            .expect_err("a root reached through a symlink to outside must be refused");
        assert!(err.contains("lies outside workspace directory"), "{err}");
        assert!(
            admit_root(&ws_dir, &spec("link/repo"), &open).is_ok(),
            "the external-roots opt-in still admits it"
        );
        assert!(admit_root(&ws_dir, &spec("inside"), &confined).is_ok());

        // A manifest named by a bare relative path has an empty parent.
        let err = admit_root(Path::new(""), &spec("/"), &confined)
            .expect_err("a relative manifest must not admit the filesystem root");
        assert!(err.contains("lies outside workspace directory"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn cross_repo_impact_finds_imports_calls_and_namesakes_across_two_indexed_repos() {
        let root = scratch("two-repos");
        let lib_repo = root.join("billing-lib");
        let svc_repo = root.join("checkout-svc");
        let extra_repo = root.join("analytics-svc");
        std::fs::create_dir_all(&lib_repo).unwrap();
        std::fs::create_dir_all(&svc_repo).unwrap();
        std::fs::create_dir_all(&extra_repo).unwrap();

        // Repo 1: Go library exporting CalculateInvoiceTotal
        std::fs::write(
            lib_repo.join("go.mod"),
            "module acme.dev/billing\n\ngo 1.22\n",
        )
        .unwrap();
        let lib_src =
            "package billing\n\nfunc CalculateInvoiceTotal(cents int) int { return cents }\n";
        std::fs::write(lib_repo.join("invoice.go"), lib_src).unwrap();
        {
            let db = devmap_extract::paths::store_path(&lib_repo);
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            let store = Store::open(&db).unwrap();
            let exts = devmap_extract::extract_tree(&lib_repo).unwrap();
            let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            store
                .save_generation_with_opts(
                    &exts,
                    &res,
                    &analysis,
                    devmap_store::GenerationWriteOpts {
                        repo_root: Some(lib_repo.display().to_string()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        // Repo 2: Go consumer importing acme.dev/billing and calling CalculateInvoiceTotal
        std::fs::write(
            svc_repo.join("go.mod"),
            "module acme.dev/checkout\n\ngo 1.22\n",
        )
        .unwrap();
        let svc_src = "package checkout\n\nimport \"acme.dev/billing\"\n\nfunc Charge() int { return billing.CalculateInvoiceTotal(100) }\n";
        std::fs::write(svc_repo.join("charge.go"), svc_src).unwrap();
        {
            let db = devmap_extract::paths::store_path(&svc_repo);
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            let store = Store::open(&db).unwrap();
            let exts = devmap_extract::extract_tree(&svc_repo).unwrap();
            let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            store
                .save_generation_with_opts(
                    &exts,
                    &res,
                    &analysis,
                    devmap_store::GenerationWriteOpts {
                        repo_root: Some(svc_repo.display().to_string()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        // Repo 3: Python service calling namesake CalculateInvoiceTotal without Go import
        let extra_src = "def report():\n    return CalculateInvoiceTotal(42)\n";
        std::fs::write(extra_repo.join("report.py"), extra_src).unwrap();
        {
            let db = devmap_extract::paths::store_path(&extra_repo);
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            let store = Store::open(&db).unwrap();
            let exts = devmap_extract::extract_tree(&extra_repo).unwrap();
            let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            store
                .save_generation_with_opts(
                    &exts,
                    &res,
                    &analysis,
                    devmap_store::GenerationWriteOpts {
                        repo_root: Some(extra_repo.display().to_string()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        let ws_path = root.join("workspace.json");
        std::fs::write(
            &ws_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "billing-lib", "root": lib_repo},
                    {"name": "checkout-svc", "root": svc_repo},
                    {"name": "analytics-svc", "root": extra_repo},
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let status = federate_status(&ws_path).unwrap();
        assert_eq!(status.repos_queried, 3);
        assert!(
            status.repos_degraded.is_empty(),
            "unexpected degraded repos: {:?}",
            status.repos_degraded
        );
        assert!(!status.walk_incomplete);

        let report = federate_impact(&ws_path, "CalculateInvoiceTotal", None, 200).unwrap();
        assert_eq!(report.repos_queried, 3);
        assert!(report.repos_degraded.is_empty());
        assert!(!report.walk_incomplete);
        assert!(!report.truncated);
        assert_eq!(report.defining_repos.len(), 1);
        assert_eq!(report.defining_repos[0].repo, "billing-lib");
        assert!(
            report.hits.iter().any(|h| h.repo == "checkout-svc"
                && matches!(
                    h.kind,
                    FederatedHitKind::ImportAndCall | FederatedHitKind::CrossRepoImport
                )),
            "expected cross-repo import/call hit in checkout-svc: {:?}",
            report.hits
        );
        assert!(
            report
                .hits
                .iter()
                .any(|h| h.repo == "analytics-svc" && h.kind == FederatedHitKind::NamesakeCall),
            "expected namesake hit in analytics-svc: {:?}",
            report.hits
        );

        // Verify bounded truncation flag
        let capped = federate_impact(&ws_path, "CalculateInvoiceTotal", None, 1).unwrap();
        assert!(capped.truncated);
        assert!(capped.walk_incomplete);
        assert_eq!(capped.shown, 1);
        assert!(capped.total > 1);

        // C10: mutating a tracked file makes the store stale and MUST set walk_incomplete = true
        std::fs::write(
            svc_repo.join("charge.go"),
            "package checkout\n\nimport \"acme.dev/billing\"\n\nfunc Charge() int { return billing.CalculateInvoiceTotal(200) }\n",
        )
        .unwrap();
        let stale_impact = federate_impact(&ws_path, "CalculateInvoiceTotal", None, 200).unwrap();
        assert!(
            stale_impact.walk_incomplete,
            "stale sibling store must mark walk_incomplete=true"
        );
        assert!(
            stale_impact
                .repos_degraded
                .iter()
                .any(|d| d.repo == "checkout-svc"),
            "stale sibling repo must appear in repos_degraded: {:?}",
            stale_impact.repos_degraded
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn parallel_workspace_queries_are_deterministic_and_generation_only_reports_counts() {
        let root = scratch("parallel-det");
        let mut repos_json = Vec::new();
        // Create 6 repositories (>4 worker cap) to exercise multi-threaded work stealing.
        for i in 0..6 {
            let name = format!("repo-{i}");
            let repo_dir = root.join(&name);
            std::fs::create_dir_all(&repo_dir).unwrap();
            let (file, src) = if i == 0 {
                std::fs::write(repo_dir.join("go.mod"), "module acme.dev/core\n\ngo 1.22\n")
                    .unwrap();
                (
                    "core.go",
                    "package core\n\nfunc ComputeMetric(v int) int { return v * 2 }\n",
                )
            } else {
                std::fs::write(
                    repo_dir.join("go.mod"),
                    format!("module acme.dev/svc{i}\n\ngo 1.22\n"),
                )
                .unwrap();
                (
                    "svc.go",
                    "package svc\n\nimport \"acme.dev/core\"\n\nfunc Handle() int { return core.ComputeMetric(7) }\n",
                )
            };
            std::fs::write(repo_dir.join(file), src).unwrap();
            let db = devmap_extract::paths::store_path(&repo_dir);
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            let store = Store::open(&db).unwrap();
            let exts = devmap_extract::extract_tree(&repo_dir).unwrap();
            let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            store
                .save_generation_with_opts(
                    &exts,
                    &res,
                    &analysis,
                    devmap_store::GenerationWriteOpts {
                        repo_root: Some(repo_dir.display().to_string()),
                        ..Default::default()
                    },
                )
                .unwrap();
            repos_json.push(serde_json::json!({"name": name, "root": repo_dir}));
        }

        let ws_path = root.join("workspace.json");
        std::fs::write(
            &ws_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": repos_json,
            }))
            .unwrap(),
        )
        .unwrap();

        let opts = FederateOptions::default();
        let ws_fast =
            OpenedWorkspace::from_manifest(&ws_path, &opts, Freshness::GenerationOnly).unwrap();
        let ws_walk = OpenedWorkspace::from_manifest(&ws_path, &opts, Freshness::WalkTree).unwrap();

        // GenerationOnly status_rows populates accurate symbols and edges counts matching WalkTree.
        let fast_status = federate_status_in(&ws_fast);
        let walk_status = federate_status_in(&ws_walk);
        assert_eq!(
            serde_json::to_string(&fast_status).unwrap(),
            serde_json::to_string(&walk_status).unwrap()
        );
        for row in &fast_status.repos {
            assert!(
                row.symbols.unwrap_or(0) > 0,
                "expected symbols count: {row:?}"
            );
            assert!(row.edges.is_some(), "expected edges count: {row:?}");
        }

        // Repeated parallel runs of status, search, links, and impact produce byte-identical JSON.
        let impact_a = serde_json::to_string(
            &federate_impact_in(&ws_fast, "ComputeMetric", None, 200).unwrap(),
        )
        .unwrap();
        let impact_b = serde_json::to_string(
            &federate_impact_in(&ws_fast, "ComputeMetric", None, 200).unwrap(),
        )
        .unwrap();
        assert_eq!(impact_a, impact_b);

        let links_a = serde_json::to_string(&crate::link_candidates(&ws_fast).unwrap()).unwrap();
        let links_b = serde_json::to_string(&crate::link_candidates(&ws_fast).unwrap()).unwrap();
        assert_eq!(links_a, links_b);

        let search_a = serde_json::to_string(
            &crate::workspace_search(&ws_fast, "ComputeMetric", 2000, false).unwrap(),
        )
        .unwrap();
        let search_b = serde_json::to_string(
            &crate::workspace_search(&ws_fast, "ComputeMetric", 2000, false).unwrap(),
        )
        .unwrap();
        assert_eq!(search_a, search_b);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "parse")]
    fn index_repo(repo: &Path) {
        let db = devmap_extract::paths::store_path(repo);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = Store::open(&db).unwrap();
        let exts = devmap_extract::extract_tree(repo).unwrap();
        let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(repo.display().to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[cfg(feature = "parse")]
    #[test]
    fn cross_repo_clones_groups_exact_and_structural_hashes_and_filters() {
        let root = scratch("clones");
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        let missing_repo = root.join("missing-repo");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        std::fs::create_dir_all(&missing_repo).unwrap();

        let exact_body = r#"
func ExactCompute(items []int, threshold int) int {
    total := 0
    for _, item := range items {
        if item > threshold {
            total += item * 2
        } else if item < 0 {
            total -= item
        } else {
            total += item + 1
        }
    }
    return total
}
"#;
        let structural_a = r#"
func ScoreOrders(orders []int, limit int) int {
    acc := 1
    for _, order := range orders {
        if order >= limit {
            acc += order * 3
        } else {
            acc += order + 5
        }
    }
    return acc
}
"#;
        let structural_b = r#"
func WeightMetrics(values []int, capVal int) int {
    sum := 7
    for _, val := range values {
        if val >= capVal {
            sum += val * 9
        } else {
            sum += val + 11
        }
    }
    return sum
}
"#;
        let intra_a = r#"
func IntraOne(xs []int) int {
    out := 0
    for _, x := range xs {
        if x > 10 {
            out += x * 4
        } else {
            out += x - 2
        }
    }
    return out
}

func IntraTwo(xs []int) int {
    out := 0
    for _, x := range xs {
        if x > 10 {
            out += x * 4
        } else {
            out += x - 2
        }
    }
    return out
}
"#;
        std::fs::write(
            repo_a.join("a.go"),
            format!("package a\n{exact_body}\n{structural_a}\n{intra_a}\n"),
        )
        .unwrap();
        std::fs::write(
            repo_b.join("b.go"),
            format!("package b\n{exact_body}\n{structural_b}\n"),
        )
        .unwrap();
        index_repo(&repo_a);
        index_repo(&repo_b);

        let ws_clean = root.join("workspace-clean.json");
        std::fs::write(
            &ws_clean,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "repo-a", "root": repo_a},
                    {"name": "repo-b", "root": repo_b}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let all = federate_clones(&ws_clean, None, 0, false, 100).unwrap();
        assert_eq!(all.repos_queried, 2);
        assert!(!all.walk_incomplete);
        assert!(all.signed_symbols >= 6, "expected signed symbols: {all:?}");
        assert!(
            all.groups.iter().any(|g| {
                g.kind == devmap_analyze::CloneKind::Exact
                    && g.cross_repo
                    && g.repos == vec!["repo-a".to_string(), "repo-b".to_string()]
            }),
            "expected cross-repo exact clone group: {:?}",
            all.groups
        );
        assert!(
            all.groups.iter().any(|g| {
                g.kind == devmap_analyze::CloneKind::Structural
                    && g.cross_repo
                    && g.repos == vec!["repo-a".to_string(), "repo-b".to_string()]
            }),
            "expected cross-repo structural clone group: {:?}",
            all.groups
        );
        assert!(
            all.groups.iter().any(|g| !g.cross_repo),
            "expected intra-repo group when cross_repo_only=false: {:?}",
            all.groups
        );

        let cross_only = federate_clones(&ws_clean, None, 0, true, 100).unwrap();
        assert!(cross_only.groups.iter().all(|g| g.cross_repo));
        assert_eq!(cross_only.groups.len(), 2);

        let exact_only = federate_clones(
            &ws_clean,
            Some(devmap_analyze::CloneKind::Exact),
            0,
            true,
            100,
        )
        .unwrap();
        assert_eq!(exact_only.groups.len(), 1);
        assert_eq!(exact_only.groups[0].kind, devmap_analyze::CloneKind::Exact);

        let structural_only = federate_clones(
            &ws_clean,
            Some(devmap_analyze::CloneKind::Structural),
            0,
            true,
            100,
        )
        .unwrap();
        assert_eq!(structural_only.groups.len(), 1);
        assert_eq!(
            structural_only.groups[0].kind,
            devmap_analyze::CloneKind::Structural
        );

        let high_floor = federate_clones(&ws_clean, None, 10_000, true, 100).unwrap();
        assert!(high_floor.groups.is_empty());

        // Degraded repo appears in repos_degraded and repos_unexamined.
        let ws_degraded = root.join("workspace-degraded.json");
        std::fs::write(
            &ws_degraded,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "repo-a", "root": repo_a},
                    {"name": "repo-b", "root": repo_b},
                    {"name": "missing-repo", "root": missing_repo}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let degraded = federate_clones(&ws_degraded, None, 0, true, 100).unwrap();
        assert!(degraded.walk_incomplete);
        assert_eq!(degraded.repos_degraded.len(), 1);
        assert_eq!(degraded.repos_unexamined, vec!["missing-repo".to_string()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn cross_repo_dead_annotates_direct_consumers_and_reports_skipped_reexports() {
        let root = scratch("dead-consumers");
        let lib_repo = root.join("billing-lib");
        let svc_repo = root.join("checkout-svc");
        let facade_repo = root.join("facade-web");
        std::fs::create_dir_all(&lib_repo).unwrap();
        std::fs::create_dir_all(&svc_repo).unwrap();
        std::fs::create_dir_all(&facade_repo).unwrap();

        std::fs::write(
            lib_repo.join("go.mod"),
            "module acme.dev/billing\n\ngo 1.22\n",
        )
        .unwrap();
        std::fs::write(
            lib_repo.join("invoice.go"),
            "package billing\n\nfunc CalculateInvoiceTotal(cents int) int { return cents }\n\nfunc UnusedExport(x int) int { return x + 1 }\n",
        )
        .unwrap();
        index_repo(&lib_repo);

        std::fs::write(
            svc_repo.join("go.mod"),
            "module acme.dev/checkout\n\ngo 1.22\n",
        )
        .unwrap();
        std::fs::write(
            svc_repo.join("charge.go"),
            "package checkout\n\nimport \"acme.dev/billing\"\n\nfunc Charge() int { return billing.CalculateInvoiceTotal(100) }\n",
        )
        .unwrap();
        index_repo(&svc_repo);

        // Clean 2-repo workspace (no re-exports, no degraded stores).
        let ws_clean = root.join("workspace-clean.json");
        std::fs::write(
            &ws_clean,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "billing-lib", "root": lib_repo},
                    {"name": "checkout-svc", "root": svc_repo}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let clean = federate_dead(&ws_clean, Some("billing-lib"), false, 100).unwrap();
        assert_eq!(clean.repos_queried, 2);
        assert!(
            !clean.walk_incomplete,
            "{:?}",
            clean.walk_incomplete_reasons
        );
        assert_eq!(clean.skipped_reexports, 0);

        let used = clean
            .symbols
            .iter()
            .find(|s| s.symbol_name.contains("CalculateInvoiceTotal"))
            .unwrap_or_else(|| panic!("CalculateInvoiceTotal missing: {:?}", clean.symbols));
        assert_eq!(used.direct_consumer_count, 1);
        assert_eq!(used.status, FederatedDeadStatus::Consumed);
        assert_eq!(used.sample_consumers.len(), 1);
        assert_eq!(used.sample_consumers[0].repo, "checkout-svc");
        assert_eq!(used.sample_consumers[0].file_path, "charge.go");

        let unused = clean
            .symbols
            .iter()
            .find(|s| s.symbol_name.contains("UnusedExport"))
            .unwrap_or_else(|| panic!("UnusedExport missing: {:?}", clean.symbols));
        assert_eq!(unused.direct_consumer_count, 0);
        assert_eq!(unused.status, FederatedDeadStatus::NoWorkspaceConsumers);
        assert!(unused.sample_consumers.is_empty());

        // unconsumed_only filters out consumed symbols while keeping summary counts.
        let unconsumed = federate_dead(&ws_clean, Some("billing-lib"), true, 100).unwrap();
        assert!(unconsumed
            .symbols
            .iter()
            .all(|s| s.direct_consumer_count == 0));
        assert_eq!(unconsumed.consumed_count, 1);
        assert_eq!(unconsumed.zero_consumer_count, 1);

        // Add a repo containing a re-export: skipped_reexports > 0 must mark
        // zero-consumer symbols as UnverifiedCandidate and populate walk_incomplete_reasons.
        std::fs::write(
            facade_repo.join("index.ts"),
            "export { UnusedExport } from \"./other\";\n",
        )
        .unwrap();
        index_repo(&facade_repo);

        let ws_reexport = root.join("workspace-reexport.json");
        std::fs::write(
            &ws_reexport,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "billing-lib", "root": lib_repo},
                    {"name": "checkout-svc", "root": svc_repo},
                    {"name": "facade-web", "root": facade_repo}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let with_reexport = federate_dead(&ws_reexport, Some("billing-lib"), false, 100).unwrap();
        assert!(with_reexport.skipped_reexports > 0);
        assert!(with_reexport.walk_incomplete);
        assert!(
            with_reexport
                .walk_incomplete_reasons
                .iter()
                .any(|r| r.contains("re-export")),
            "{:?}",
            with_reexport.walk_incomplete_reasons
        );
        let unverified = with_reexport
            .symbols
            .iter()
            .find(|s| s.symbol_name.contains("UnusedExport"))
            .unwrap();
        assert_eq!(unverified.direct_consumer_count, 0);
        assert_eq!(unverified.status, FederatedDeadStatus::UnverifiedCandidate);

        // A skipped path-loaded import may be the consumer the walk could not
        // see, so a zero-consumer symbol is unverified, not confirmed unused.
        let loader_repo = root.join("loader-py");
        std::fs::create_dir_all(loader_repo.join("scripts")).unwrap();
        std::fs::write(
            loader_repo.join("run.py"),
            "import importlib.util\n\
             spec = importlib.util.spec_from_file_location(\"x\", \"scripts/x.py\")\n\
             mod = importlib.util.module_from_spec(spec)\n",
        )
        .unwrap();
        std::fs::write(loader_repo.join("scripts/x.py"), "def go():\n    pass\n").unwrap();
        index_repo(&loader_repo);
        let ws_path_load = root.join("workspace-path-load.json");
        std::fs::write(
            &ws_path_load,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "repos": [
                    {"name": "billing-lib", "root": lib_repo},
                    {"name": "checkout-svc", "root": svc_repo},
                    {"name": "loader-py", "root": loader_repo}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let with_path_load = federate_dead(&ws_path_load, Some("billing-lib"), false, 100).unwrap();
        assert_eq!(with_path_load.skipped_reexports, 0);
        assert!(
            with_path_load
                .walk_incomplete_reasons
                .iter()
                .any(|r| r.contains("dynamic path-loaded")),
            "{:?}",
            with_path_load.walk_incomplete_reasons
        );
        let path_load_unverified = with_path_load
            .symbols
            .iter()
            .find(|s| s.symbol_name.contains("UnusedExport"))
            .unwrap();
        assert_eq!(path_load_unverified.direct_consumer_count, 0);
        assert_eq!(
            path_load_unverified.status,
            FederatedDeadStatus::UnverifiedCandidate,
            "a skipped path-loaded import may be the unseen consumer"
        );

        // Expired WorkspaceBound stops stores and reports them unexamined.
        let bounded_ws = OpenedWorkspace::from_manifest(
            &ws_clean,
            &FederateOptions::default(),
            Freshness::GenerationOnly,
        )
        .unwrap()
        .with_bound(WorkspaceBound {
            deadline: Some(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            cancel: None,
        });
        let stopped = federate_dead_in(&bounded_ws, None, false, 100).unwrap();
        assert!(stopped.walk_incomplete);
        assert_eq!(stopped.repos_queried, 0);
        assert_eq!(stopped.repos_unexamined.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
