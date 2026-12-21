//! Resolve which repository an MCP session should open.
//!
//! A global `devmap mcp` registration cannot bake a per-project `--db` path:
//! hosts expand placeholders inconsistently (`${CLAUDE_PROJECT_DIR}` is the
//! measured failure), and one process must answer for whichever workspace the
//! client has open.
//!
//! Discovery candidates are the union of MCP `roots/list` stores and the
//! process cwd (or `--root`, which the CLI passes as cwd). More than one
//! distinct store is an error: Cursor shares one process across tabs, so
//! first-wins would answer from the wrong repository. `repo_path` on the
//! call selects among them. A unique candidate wins. `--db` is last, and
//! only when that union is empty.
//!
//! When nothing resolves, the error names every attempt. An empty list and
//! a missing file are different facts and stay distinct in that message.

use std::path::{Path, PathBuf};

use devmap_extract::paths;

use crate::repo_scope::{infer_root_from_store, RepositoryRef};

/// What kind of DevMap root an MCP call needs to resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A single-repository SQLite store (`devmap.sqlite` or `stack_lease.json`).
    RepositoryStore,
    /// A polyrepo or repository-local workspace registry (`.devmap/workspace.json`).
    WorkspaceRegistry,
}

/// One resolution attempt, for the error that names every one that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveAttempt {
    pub source: &'static str,
    pub detail: String,
}

/// Inputs the MCP server collects before opening a store.
#[derive(Debug, Clone)]
pub struct RootResolveInput {
    /// Absolute or relative roots from MCP `roots/list`, when the client
    /// answered. Empty means "asked and got nothing" when `roots_queried` is
    /// true; `None` means "never asked / client has no roots capability".
    pub mcp_roots: Option<Vec<PathBuf>>,
    /// Process cwd when the server started (or when the slot was built).
    pub client_cwd: PathBuf,
    /// Explicit `--db` from the CLI. When set and the higher-precedence sources
    /// fail, this is the override; when set and a higher source succeeds, the
    /// higher source still wins — `--db` is the last attempt, not a force.
    ///
    /// Callers that need a hard override (tests that pin a store) pass only
    /// `--db` and leave roots/cwd empty or pointing nowhere.
    pub explicit_db: Option<PathBuf>,
}

impl RootResolveInput {
    /// Resolve a store path and its repository attribution, or an error that
    /// names every attempt.
    pub fn resolve(&self) -> Result<RepositoryRef, String> {
        self.resolve_for(TargetKind::RepositoryStore)
    }

    /// Resolve a target of `kind` (`RepositoryStore` or `WorkspaceRegistry`)
    /// and its attribution, or an error that names every attempt.
    pub fn resolve_for(&self, kind: TargetKind) -> Result<RepositoryRef, String> {
        let candidates = self.discovery_candidates(kind);
        if candidates.len() > 1 {
            let roots: Vec<PathBuf> = candidates.into_iter().map(|(root, _)| root).collect();
            return Err(ambiguous_roots_error(&roots, kind));
        }
        if candidates.len() == 1 {
            let (resolved, resolved_from) = &candidates[0];
            return match kind {
                TargetKind::RepositoryStore => {
                    let resolved_ws = workspace_identity(resolved);
                    let cwd_canon = self
                        .client_cwd
                        .canonicalize()
                        .unwrap_or_else(|_| self.client_cwd.clone());
                    if let Some(cwd_wt) = devmap_extract::git_worktree_root(&cwd_canon)
                        .map(|g| g.canonicalize().unwrap_or(g))
                    {
                        // A cwd in another registered worktree of the same repository is
                        // the unpinned-parent leak: serving the indexed checkout would
                        // answer for the wrong tree. An unrelated or nested repository
                        // is not, and the indexed root is served as it always was.
                        if cwd_wt != resolved_ws
                            && devmap_extract::same_registered_repo(&cwd_wt, &resolved_ws)
                        {
                            return Err(unindexed_worktree_cwd_error(&cwd_wt, resolved));
                        }
                    }
                    let resolved_store = effective_store_for_root(resolved)?
                        .unwrap_or_else(|| store_for_root(resolved));
                    let store = canonical_store_path(resolved_store)?;
                    Ok(RepositoryRef {
                        root: resolved.clone(),
                        store: Some(store),
                        resolved_from,
                    })
                }
                TargetKind::WorkspaceRegistry => Ok(RepositoryRef {
                    root: resolved.clone(),
                    store: None,
                    resolved_from,
                }),
            };
        }

        let mut attempts = Vec::new();
        if kind == TargetKind::RepositoryStore {
            // A root whose lease is corrupt was skipped in discovery; if nothing
            // else resolved, say why it was skipped.
            let mut seen_lease_roots = std::collections::BTreeSet::new();
            for root in self
                .mcp_roots
                .iter()
                .flatten()
                .take(MAX_ROOTS)
                .chain([&self.client_cwd])
            {
                let candidate = resolve_worktree_root_for_store(root);
                if !seen_lease_roots.insert(candidate.clone()) {
                    continue;
                }
                if let Err(detail) = effective_store_for_root(&candidate) {
                    attempts.push(ResolveAttempt {
                        source: "stacked lease",
                        detail,
                    });
                }
            }
        }

        match &self.mcp_roots {
            None => attempts.push(ResolveAttempt {
                source: "MCP roots/list",
                detail: "not available (client did not advertise roots, or roots were not queried)"
                    .into(),
            }),
            Some(roots) if roots.is_empty() => attempts.push(ResolveAttempt {
                source: "MCP roots/list",
                detail: "client returned an empty roots list".into(),
            }),
            Some(roots) => {
                // Cap what we walk: an oversized list is a DoS against path
                // resolution, not against the graph. The rest are named in the
                // attempt detail so the operator sees the truncation.
                let considered = roots.len().min(MAX_ROOTS);
                let truncated = roots.len() > MAX_ROOTS;
                for root in roots.iter().take(considered) {
                    let detail = match kind {
                        TargetKind::RepositoryStore => {
                            let candidate = store_for_root(root);
                            if workspace_registry_for_root(root).is_some() {
                                format!(
                                    "no store at {} (root {}; holds workspace registry only)",
                                    candidate.display(),
                                    root.display()
                                )
                            } else {
                                format!(
                                    "no store at {} (root {})",
                                    candidate.display(),
                                    root.display()
                                )
                            }
                        }
                        TargetKind::WorkspaceRegistry => {
                            let candidate = paths::workspace_path(root);
                            format!(
                                "no workspace registry at {} (root {})",
                                candidate.display(),
                                root.display()
                            )
                        }
                    };
                    attempts.push(ResolveAttempt {
                        source: "MCP roots/list",
                        detail,
                    });
                }
                if truncated {
                    attempts.push(ResolveAttempt {
                        source: "MCP roots/list",
                        detail: format!(
                            "client returned {} roots; only the first {MAX_ROOTS} were considered",
                            roots.len()
                        ),
                    });
                }
            }
        }

        let cwd_detail = match kind {
            TargetKind::RepositoryStore => {
                let cwd_store = store_for_root(&self.client_cwd);
                format!(
                    "no store at {} (cwd {})",
                    cwd_store.display(),
                    self.client_cwd.display()
                )
            }
            TargetKind::WorkspaceRegistry => {
                let cwd_registry = paths::workspace_path(&self.client_cwd);
                format!(
                    "no workspace registry at {} (cwd {})",
                    cwd_registry.display(),
                    self.client_cwd.display()
                )
            }
        };
        attempts.push(ResolveAttempt {
            source: "client cwd",
            detail: cwd_detail,
        });

        match &self.explicit_db {
            None => attempts.push(ResolveAttempt {
                source: "--db",
                detail: "not set (global registration does not pass --db)".into(),
            }),
            Some(db) if db.is_file() => {
                let store = canonical_store_path(db.clone())?;
                let root = infer_root_from_store(&store);
                match kind {
                    TargetKind::RepositoryStore => {
                        return Ok(RepositoryRef {
                            root,
                            store: Some(store),
                            resolved_from: "db",
                        });
                    }
                    TargetKind::WorkspaceRegistry => {
                        if workspace_registry_for_root(&root).is_some() {
                            return Ok(RepositoryRef {
                                root,
                                store: None,
                                resolved_from: "db",
                            });
                        }
                        let expected = paths::workspace_path(&root);
                        attempts.push(ResolveAttempt {
                            source: "--db",
                            detail: format!(
                                "no workspace registry at {} (inferred from --db {})",
                                expected.display(),
                                db.display()
                            ),
                        });
                    }
                }
            }
            Some(db) => attempts.push(ResolveAttempt {
                source: "--db",
                detail: format!("no store at {}", db.display()),
            }),
        }

        Err(format_resolve_error(&attempts, kind))
    }

    /// Force `--db` when the caller asked for a pinned store and discovery
    /// should not run. Used by the CLI when `--db` is the only intended source
    /// (legacy per-project MCP configs).
    pub fn resolve_with_db_override(&self) -> Result<RepositoryRef, String> {
        self.resolve_with_db_override_for(TargetKind::RepositoryStore)
    }

    /// [`Self::resolve_with_db_override`] parameterized by [`TargetKind`].
    pub fn resolve_with_db_override_for(&self, kind: TargetKind) -> Result<RepositoryRef, String> {
        if let Some(db) = &self.explicit_db {
            if db.is_file() {
                let store = canonical_store_path(db.clone())?;
                let root = infer_root_from_store(&store);
                match kind {
                    TargetKind::RepositoryStore => {
                        return Ok(RepositoryRef {
                            root,
                            store: Some(store),
                            resolved_from: "db",
                        });
                    }
                    TargetKind::WorkspaceRegistry => {
                        if workspace_registry_for_root(&root).is_some() {
                            return Ok(RepositoryRef {
                                root,
                                store: None,
                                resolved_from: "db",
                            });
                        }
                    }
                }
            }
            // Fall through so the error still names roots and cwd: a bad --db
            // with a working root is recoverable by dropping the flag.
        }
        self.resolve_for(kind)
    }

    /// Repositories that currently hold a readable store, de-duplicated by
    /// canonical path. Union of MCP `roots/list` and cwd/`--root`. Used by
    /// `devmap_status` to report `candidate_roots`.
    pub fn candidate_roots(&self) -> Vec<PathBuf> {
        self.candidate_roots_for(TargetKind::RepositoryStore)
    }

    /// Roots that currently satisfy `kind`, de-duplicated by canonical path.
    pub fn candidate_roots_for(&self, kind: TargetKind) -> Vec<PathBuf> {
        self.discovery_candidates(kind)
            .into_iter()
            .map(|(root, _)| root)
            .collect()
    }

    /// MCP-root targets plus the cwd target for `kind`, de-duplicated with
    /// their winning discovery source (`"mcp_roots"` precedes `"cwd"` when both
    /// name the same canonical root). `--db` is not a discovery candidate: it
    /// is an override used only when this set is empty.
    fn discovery_candidates(&self, kind: TargetKind) -> Vec<(PathBuf, &'static str)> {
        let mut out: Vec<(PathBuf, &'static str)> = match &self.mcp_roots {
            Some(roots) => roots_with_targets(roots.iter().take(MAX_ROOTS), kind)
                .into_iter()
                .map(|root| (root, "mcp_roots"))
                .collect(),
            None => Vec::new(),
        };
        let cwd = resolve_worktree_root_for_target(&self.client_cwd, kind);
        let cwd_matches = match kind {
            TargetKind::RepositoryStore => {
                matches!(effective_store_for_root(&cwd), Ok(Some(_)))
            }
            TargetKind::WorkspaceRegistry => workspace_registry_for_root(&cwd).is_some(),
        };
        if cwd_matches && !out.iter().any(|(root, _)| root == &cwd) {
            out.push((cwd, "cwd"));
        }
        out
    }
}

/// Bound on MCP `roots/list` entries considered for discovery and parse.
pub const MAX_ROOTS: usize = 64;

/// Bound on `repo_path` / `root`, matching the GitPulse `MAX_ARG_CHARS` shape.
pub const MAX_REPO_PATH_BYTES: usize = 4096;

/// Canonicalise an existing directory. Relative paths are refused.
pub fn validate_repo_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("repo_path is empty".into());
    }
    if raw.len() > MAX_REPO_PATH_BYTES {
        return Err(format!(
            "repo_path is {} bytes, over the {MAX_REPO_PATH_BYTES}-byte limit",
            raw.len()
        ));
    }
    // Before the shape and existence checks, so a placeholder is refused by
    // name and never opens a directory that happens to be spelled that way.
    if let Some(variable) = unexpanded_variable(raw) {
        return Err(format!(
            "repo_path {raw:?} contains the unexpanded variable {variable}; the host passed a \
placeholder instead of a path — pass the absolute repository path"
        ));
    }
    if let Some(refusal) = foreign_path_refusal(raw) {
        return Err(refusal.into());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!(
            "repo_path must be an absolute directory, not a relative path ({raw})"
        ));
    }
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("invalid repo_path {}: {err}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("repo_path {} is not a directory", path.display()));
    }
    path.canonicalize().map_err(|err| {
        format!(
            "repo_path {} could not be canonicalised: {err}",
            path.display()
        )
    })
}

/// The first unexpanded variable reference in `raw`, if it holds one.
///
/// A reference is `$NAME`, `${NAME}` or `%NAME%`, where NAME is a letter or
/// `_` followed by letters, digits or `_` — the spellings a host leaves behind
/// when it forgot to expand a placeholder (`${CLAUDE_PROJECT_DIR}` is the
/// measured case). Any other `$` or `%` is part of a directory name and is not
/// a reference: `\\host\c$\repo`, `/srv/team$/repo`, `/tmp/50%/b`. Refusing
/// every `$` turned those real roots away.
///
/// The same rule the Go host applies to project roots in `checkProjectRoot`
/// (cmd/devcouncil/main.go); the two must change together.
fn unexpanded_variable(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    let name_len = |from: usize| -> usize {
        match bytes.get(from) {
            Some(b) if b.is_ascii_alphabetic() || *b == b'_' => {}
            _ => return 0,
        }
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count()
    };
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                let len = name_len(i + 2);
                if len > 0 && bytes.get(i + 2 + len) == Some(&b'}') {
                    return Some(&raw[i..i + 3 + len]);
                }
            }
            b'$' => {
                let len = name_len(i + 1);
                if len > 0 {
                    return Some(&raw[i..i + 1 + len]);
                }
            }
            b'%' => {
                let len = name_len(i + 1);
                if len > 0 && bytes.get(i + 1 + len) == Some(&b'%') {
                    return Some(&raw[i..i + 2 + len]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Why `raw` is a path from the other platform, if it is.
///
/// A path is opened only in its host's own spelling, never reinterpreted: a
/// unix server refuses `C:\…` and `/C:/…` rather than reading them as
/// relative names or a `/C:` directory, and a Windows server refuses `/Users/…`
/// rather than resolving it against the current drive. This used to be the
/// unix rule on every host, so on Windows every native path was refused with a
/// message saying the server "only opens unix filesystem paths".
#[cfg(not(windows))]
fn foreign_path_refusal(raw: &str) -> Option<&'static str> {
    looks_like_windows_path(raw).then_some(
        "repo_path looks like a Windows path; this server only opens unix filesystem paths",
    )
}

#[cfg(windows)]
fn foreign_path_refusal(raw: &str) -> Option<&'static str> {
    // `\\server\share`, `//server/share` and `\\?\C:\…` are native; a single
    // leading slash is a unix path with no drive.
    let unix_style = raw.starts_with('/') && !raw.starts_with("//");
    unix_style.then_some(
        "repo_path looks like a unix path; this server only opens Windows paths with a drive or UNC share",
    )
}

/// MCP `roots/list` URI → a path on this host, or `None` to skip.
///
/// On unix, Windows-style (`file:///C:/…`) and non-file URIs are skipped
/// rather than reinterpreted. On Windows, only `file:///<drive>:/…` is taken,
/// and a drive-less URI (`file:///Users/…`) is skipped. Percent-decoding
/// refuses invalid UTF-8 rather than using lossy replacement.
#[cfg(windows)]
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // `file://localhost/C:/…` names the same file as `file:///C:/…`; any other
    // authority is a remote host.
    let rest = rest.trim_prefix("localhost");
    let path = rest.strip_prefix('/')?;
    let decoded = percent_decode_strict(path)?;
    let bytes = decoded.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    if !drive_absolute {
        return None;
    }
    Some(PathBuf::from(decoded.replace('/', "\\")))
}

/// See the Windows variant above.
#[cfg(not(windows))]
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let path = if let Some(rest) = uri.strip_prefix("file://") {
        if rest.starts_with('/') {
            rest.to_string()
        } else {
            let stripped = rest.strip_prefix("localhost")?;
            if stripped.starts_with('/') {
                stripped.to_string()
            } else {
                return None;
            }
        }
    } else if uri.starts_with('/') {
        uri.to_string()
    } else {
        return None;
    };
    if looks_like_windows_path(&path) {
        return None;
    }
    let decoded = percent_decode_strict(&path)?;
    if looks_like_windows_path(&decoded) || !decoded.starts_with('/') {
        return None;
    }
    Some(PathBuf::from(decoded))
}

pub fn looks_like_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if path.contains('\\') {
        return true;
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

fn percent_decode_strict(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0 {
            return None;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                let decoded = (hi << 4) | lo;
                if decoded == 0 {
                    return None;
                }
                out.push(decoded);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn store_for_root(root: &Path) -> PathBuf {
    paths::store_path(root)
}

/// Longest path an error repeats, in bytes, before it is cut with a marker.
/// Matches the 200 bytes `stacked::lease_text` allows a lease value.
const ERROR_ECHO_BYTES: usize = 200;

/// A path made safe to put in an MCP error: control, bidi, zero-width and tag
/// characters escaped, cut at [`ERROR_ECHO_BYTES`]. A directory name is
/// attacker-controlled text, and the error is read by an agent.
fn shown(path: &Path) -> String {
    devmap_query::bounded_text(&path.display().to_string(), ERROR_ECHO_BYTES)
}

/// Resolve `devmap.sqlite` at `root`, or when absent check `stack_lease.json`
/// for a stacked zero-copy worktree's shared immutable base snapshot.
///
/// Fails closed (`Err`) when `stack_lease.json` exists on disk but is corrupt,
/// unreadable, or points at a missing base snapshot.
pub fn effective_store_for_root(root: &Path) -> Result<Option<PathBuf>, String> {
    let store = paths::store_path(root);
    if store.is_file() {
        return Ok(Some(store));
    }
    let lease_path = paths::stack_lease_path(root);
    if !lease_path.is_file() {
        devmap_query::stacked::refuse_legacy_base_store_ref(root).map_err(|err| err.to_string())?;
        return Ok(None);
    }
    let lease = devmap_query::stacked::StackLease::read_from(&lease_path).map_err(|err| {
        format!(
            "stacked worktree lease {} is corrupt or unreadable: {}. \
Run `devmap seed --stacked` or `devmap build --manifest` in {} to repair it.",
            shown(&lease_path),
            // The error already escapes the lease's own text but repeats the
            // lease path (a directory name) as written: one pass over all of it.
            devmap_query::bounded_reason(&err.to_string()),
            shown(root)
        )
    })?;
    let base_sqlite = lease.base_sqlite_path_for_root(root);
    if !base_sqlite.is_file() {
        return Err(format!(
            "stacked worktree lease {} points to missing base snapshot {}. \
Run `devmap seed --stacked` or `devmap build --manifest` in {} to repair it.",
            shown(&lease_path),
            shown(&base_sqlite),
            shown(root)
        ));
    }
    lease.verify_base_content(&base_sqlite).map_err(|err| {
        format!(
            "stacked worktree lease {} failed base snapshot verification for {}: {}. \
Run `devmap seed --stacked` or `devmap build --manifest` in {} to repair it.",
            shown(&lease_path),
            shown(&base_sqlite),
            devmap_query::bounded_reason(&err.to_string()),
            shown(root)
        )
    })?;
    Ok(Some(base_sqlite))
}

fn canonical_store_path(path: PathBuf) -> Result<PathBuf, String> {
    devmap_extract::safe_fs::resolve_file_alias(&path)
        .map_err(|error| format!("unsafe store path {}: {error}", path.display()))
}

/// Resolve `.devmap/workspace.json` at `root` when present as a file.
pub fn workspace_registry_for_root(root: &Path) -> Option<PathBuf> {
    let registry = paths::workspace_path(root);
    registry.is_file().then_some(registry)
}

/// Resolve `dir` to its enclosing git worktree root when `dir` itself does not
/// directly hold the requested target (`RepositoryStore` or `WorkspaceRegistry`).
///
/// Uses [`devmap_extract::git_worktree_root`], which walks upward and stops at
/// the nearest `.git` directory or gitfile — never climbing past an inner
/// repository into an outer parent repository.
pub(crate) fn resolve_worktree_root_for_target(dir: &Path, kind: TargetKind) -> PathBuf {
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    match kind {
        TargetKind::RepositoryStore => {
            if matches!(effective_store_for_root(&canonical), Ok(Some(_)) | Err(_)) {
                return canonical;
            }
        }
        TargetKind::WorkspaceRegistry => {
            if workspace_registry_for_root(&canonical).is_some() {
                return canonical;
            }
        }
    }
    devmap_extract::git_worktree_root(&canonical)
        .map(|git_root| git_root.canonicalize().unwrap_or(git_root))
        .unwrap_or(canonical)
}

/// Resolve `dir` to its enclosing git worktree root when `dir` itself does not
/// directly hold a DevMap store or stacked lease.
pub(crate) fn resolve_worktree_root_for_store(dir: &Path) -> PathBuf {
    resolve_worktree_root_for_target(dir, TargetKind::RepositoryStore)
}

/// MCP roots that satisfy `kind`, de-duplicated by canonical directory path.
pub fn roots_with_targets<'a>(
    roots: impl Iterator<Item = &'a PathBuf>,
    kind: TargetKind,
) -> Vec<PathBuf> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for root in roots {
        let candidate = resolve_worktree_root_for_target(root, kind);
        let has_target = match kind {
            TargetKind::RepositoryStore => {
                matches!(effective_store_for_root(&candidate), Ok(Some(_)))
            }
            TargetKind::WorkspaceRegistry => workspace_registry_for_root(&candidate).is_some(),
        };
        if !has_target {
            continue;
        }
        if seen.insert(candidate.clone()) {
            out.push(candidate);
        }
    }
    out
}

/// MCP roots that have a store (or valid stacked lease), de-duplicated by canonical directory path.
pub fn roots_with_stores<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    roots_with_targets(roots, TargetKind::RepositoryStore)
}

fn workspace_identity(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    devmap_extract::git_worktree_root(&canonical)
        .map(|git_root| git_root.canonicalize().unwrap_or(git_root))
        .unwrap_or(canonical)
}

fn ambiguous_roots_error(roots: &[PathBuf], kind: TargetKind) -> String {
    let header = match kind {
        TargetKind::RepositoryStore => {
            "more than one repository has a DevMap store (MCP roots/list and/or this process's cwd/--root); this process is shared across workspace tabs so first-wins is not safe. Pass repo_path with the absolute repository path:"
        }
        TargetKind::WorkspaceRegistry => {
            "more than one root has a DevMap workspace registry (MCP roots/list and/or this process's cwd/--root); this process is shared across workspace tabs so first-wins is not safe. Pass repo_path with the absolute workspace root path:"
        }
    };
    let mut lines = vec![header.to_string()];
    for root in roots {
        lines.push(format!("  - {}", root.display()));
    }
    lines.join("\n")
}

fn unindexed_worktree_cwd_error(cwd_wt: &Path, indexed_root: &Path) -> String {
    format!(
        "client cwd is inside worktree/checkout {} which has no DevMap store, while {} has a store; refusing to silently leak {}'s graph. Run `devmap seed` (or `devmap build --manifest`) in {}, or pass repo_path explicitly.",
        cwd_wt.display(),
        indexed_root.display(),
        indexed_root.display(),
        cwd_wt.display()
    )
}

fn format_resolve_error(attempts: &[ResolveAttempt], kind: TargetKind) -> String {
    let header = match kind {
        TargetKind::RepositoryStore => {
            "could not resolve a devmap store from MCP roots/list, client cwd, or --db:"
        }
        TargetKind::WorkspaceRegistry => {
            "could not resolve a devmap workspace registry from MCP roots/list, client cwd, or --db:"
        }
    };
    let mut lines = vec![header.to_string()];
    for attempt in attempts {
        lines.push(format!("  - {}: {}", attempt.source, attempt.detail));
    }
    if attempts
        .iter()
        .any(|a| a.source == "client cwd" && cwd_attempt_is_unsafe(a))
    {
        lines.push(
            "this process's cwd is $HOME, `/`, or a temp directory — DevMap will not create \
state there. Pass `repo_path` (absolute repository path) on every MCP call, or start \
`devmap mcp --root <repository>` / open the repository as an MCP root."
                .into(),
        );
    } else {
        match kind {
            TargetKind::RepositoryStore => lines.push(
                "pass `repo_path` with the absolute repository path, run `devmap build` there, \
open it as an MCP root, or pass an absolute --db"
                    .into(),
            ),
            TargetKind::WorkspaceRegistry => lines.push(
                "pass `repo_path` with the absolute workspace root path, run `devmap workspace add <path>` there, \
or open it as an MCP root"
                    .into(),
            ),
        }
    }
    lines.join("\n")
}

fn cwd_attempt_is_unsafe(attempt: &ResolveAttempt) -> bool {
    // Detail is "no store at <store> (cwd <cwd>)".
    let Some(cwd) = attempt
        .detail
        .rsplit_once("(cwd ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
    else {
        return false;
    };
    is_unsafe_mcp_cwd(Path::new(cwd))
}

/// Paths where a repo_path-less MCP session must never create `.devmap` state.
pub fn is_unsafe_mcp_cwd(root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut banned = vec![PathBuf::from("/"), std::env::temp_dir()];
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            banned.push(PathBuf::from(home));
        }
    }
    for extra in ["/tmp", "/private/tmp", "/var/tmp"] {
        banned.push(PathBuf::from(extra));
    }
    banned.iter().any(|path| {
        let path = path.canonicalize().unwrap_or_else(|_| path.clone());
        path == root
    })
}

/// Whether a `degraded_reason` (or schema status) means SessionStart should
/// rebuild rather than only report stale.
pub fn rebuild_required_reason(
    degraded: Option<&str>,
    schema_outdated: bool,
) -> Option<&'static str> {
    if schema_outdated {
        return Some("schema-behind");
    }
    let reason = degraded?;
    if reason.contains("stored extraction payload is obsolete") {
        return Some("payload-obsolete");
    }
    if reason.contains("recreate missing indexes") {
        return Some("missing-indexes");
    }
    if reason.contains("run `devmap build` to migrate")
        || (reason.contains("store schema is") && reason.contains("this binary speaks"))
    {
        // Migratable schema-behind surfaces through the schema_outdated branch
        // above when status probes the version; this catches the string when a
        // caller only has degraded_reason.
        if reason.contains("migrate") {
            return Some("schema-behind");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Whether `text` names `path` in a spelling the platform gives it: as
    /// written, or canonical. Windows canonicalises to a `\\?\` verbatim path
    /// with long names where the temp dir used 8.3 short ones (`RUNNER~1`), and
    /// macOS to `/private/var` for `/var`; every one is the same directory.
    fn names(text: &str, path: &std::path::Path) -> bool {
        if text.contains(&path.display().to_string()) {
            return true;
        }
        let Ok(canonical) = path.canonicalize() else {
            return false;
        };
        let shown = canonical.display().to_string();
        text.contains(shown.trim_prefix(r"\\?\"))
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "devmap-root-resolve-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn plant_store(root: &Path) -> PathBuf {
        let store = paths::store_path(root);
        fs::create_dir_all(store.parent().unwrap()).unwrap();
        fs::write(&store, b"not-a-real-sqlite").unwrap();
        store
    }

    #[test]
    fn single_mcp_root_and_different_cwd_store_is_ambiguous() {
        // `--root` is passed as client_cwd. A shared Cursor process still
        // advertises another tab's MCP root. Returning that one store is
        // first-wins: the named repository is silently discarded.
        let via_root = scratch("via-root");
        let via_cwd = scratch("via-cwd");
        plant_store(&via_root);
        plant_store(&via_cwd);

        let err = RootResolveInput {
            mcp_roots: Some(vec![via_root.clone()]),
            client_cwd: via_cwd.clone(),
            explicit_db: None,
        }
        .resolve()
        .expect_err("cwd store and MCP-root store must not first-wins");
        assert!(
            names(&err, &via_root),
            "error must name the MCP root: {err}"
        );
        assert!(
            names(&err, &via_cwd),
            "error must name the cwd/--root repository: {err}"
        );
        assert!(
            err.to_lowercase().contains("repo_path") || err.contains("more than one"),
            "error must tell the caller how to disambiguate: {err}"
        );
    }

    #[test]
    fn roots_win_when_cwd_has_no_store() {
        let via_root = scratch("via-root-only");
        let empty_cwd = scratch("empty-cwd-only");
        let via_db = scratch("ignored-db");
        let want = plant_store(&via_root);
        let db = plant_store(&via_db);

        let resolved = RootResolveInput {
            mcp_roots: Some(vec![via_root.clone()]),
            client_cwd: empty_cwd,
            explicit_db: Some(db),
        }
        .resolve()
        .expect("a unique MCP-root store wins when cwd has none");
        let resolved_store = resolved
            .store
            .expect("RepositoryStore must carry store path");
        assert_eq!(
            resolved_store.canonicalize().unwrap_or(resolved_store),
            want.canonicalize().unwrap_or(want)
        );
        assert_eq!(resolved.root, via_root.canonicalize().unwrap_or(via_root));
        assert_eq!(resolved.resolved_from, "mcp_roots");
    }

    #[test]
    fn cwd_matching_the_only_mcp_root_is_not_ambiguous() {
        let root = scratch("same-root");
        let want = plant_store(&root);
        let resolved = RootResolveInput {
            mcp_roots: Some(vec![root.clone()]),
            client_cwd: root.clone(),
            explicit_db: None,
        }
        .resolve()
        .expect("the same repository named twice is one store");
        let resolved_store = resolved
            .store
            .expect("RepositoryStore must carry store path");
        assert_eq!(
            resolved_store.canonicalize().unwrap_or(resolved_store),
            want.canonicalize().unwrap_or(want)
        );
        assert_eq!(resolved.root, root.canonicalize().unwrap_or(root));
        assert_eq!(resolved.resolved_from, "mcp_roots");
    }

    #[test]
    fn cwd_wins_when_roots_absent() {
        let via_cwd = scratch("cwd-only");
        let want = plant_store(&via_cwd);
        let resolved = RootResolveInput {
            mcp_roots: None,
            client_cwd: via_cwd.clone(),
            explicit_db: None,
        }
        .resolve()
        .expect("cwd should resolve");
        let resolved_store = resolved
            .store
            .expect("RepositoryStore must carry store path");
        assert_eq!(
            resolved_store.canonicalize().unwrap_or(resolved_store),
            want.canonicalize().unwrap_or(want)
        );
        assert_eq!(resolved.root, via_cwd.canonicalize().unwrap_or(via_cwd));
        assert_eq!(resolved.resolved_from, "cwd");
    }

    #[test]
    fn db_is_last_attempt_when_higher_sources_miss() {
        let empty_cwd = scratch("empty-cwd");
        let via_db = scratch("db-fallback");
        let want = plant_store(&via_db);
        let resolved = RootResolveInput {
            mcp_roots: Some(vec![scratch("empty-root")]),
            client_cwd: empty_cwd,
            explicit_db: Some(want.clone()),
        }
        .resolve()
        .expect("--db should be the last attempt");
        let resolved_store = resolved
            .store
            .expect("RepositoryStore must carry store path");
        assert_eq!(
            resolved_store.canonicalize().unwrap_or(resolved_store),
            want.canonicalize().unwrap_or(want)
        );
        assert_eq!(resolved.root, via_db.canonicalize().unwrap_or(via_db));
        assert_eq!(resolved.resolved_from, "db");
    }

    #[test]
    fn failure_names_all_three_attempts() {
        let err = RootResolveInput {
            mcp_roots: Some(vec![]),
            client_cwd: scratch("no-cwd-store"),
            explicit_db: None,
        }
        .resolve()
        .expect_err("nothing planted");
        assert!(err.contains("MCP roots/list"), "{err}");
        assert!(err.contains("client cwd"), "{err}");
        assert!(err.contains("--db"), "{err}");
        assert!(err.contains("empty roots list"), "{err}");
        assert!(err.contains("not set"), "{err}");
        assert!(
            err.contains("repo_path") || err.contains("devmap build"),
            "refusal must name how to fix resolution: {err}"
        );
    }

    #[test]
    fn unsafe_temp_cwd_names_repo_path_fix() {
        let store = devmap_extract::paths::store_path(std::env::temp_dir());
        let existed = store.is_file();
        let err = RootResolveInput {
            mcp_roots: Some(vec![]),
            client_cwd: std::env::temp_dir(),
            explicit_db: None,
        }
        .resolve()
        .expect_err("temp cwd is not a repository");
        assert!(
            err.contains("repo_path") && (err.contains("temp") || err.contains("$HOME")),
            "must refuse creating state under a banned cwd: {err}"
        );
        if !existed {
            assert!(
                !store.is_file(),
                "resolve must not create a store under the temp directory"
            );
        }
    }

    #[test]
    fn oversized_roots_list_is_capped_and_named() {
        let cwd = scratch("cap-cwd");
        let mut roots = Vec::new();
        for i in 0..70 {
            roots.push(scratch(&format!("cap-root-{i}")));
        }
        let err = RootResolveInput {
            mcp_roots: Some(roots),
            client_cwd: cwd,
            explicit_db: None,
        }
        .resolve()
        .expect_err("no stores");
        assert!(err.contains("only the first 64 were considered"), "{err}");
    }

    #[test]
    fn db_override_skips_discovery_when_file_exists() {
        let via_root = scratch("override-root");
        let via_db = scratch("override-db");
        plant_store(&via_root);
        let want = plant_store(&via_db);
        let resolved = RootResolveInput {
            mcp_roots: Some(vec![via_root]),
            client_cwd: scratch("override-cwd"),
            explicit_db: Some(want.clone()),
        }
        .resolve_with_db_override()
        .expect("override");
        let resolved_store = resolved
            .store
            .expect("RepositoryStore must carry store path");
        assert_eq!(
            resolved_store.canonicalize().unwrap_or(resolved_store),
            want.canonicalize().unwrap_or(want)
        );
        assert_eq!(resolved.root, via_db.canonicalize().unwrap_or(via_db));
        assert_eq!(resolved.resolved_from, "db");
    }

    #[test]
    fn rebuild_required_detects_payload_obsolete_and_schema() {
        assert_eq!(
            rebuild_required_reason(
                Some("stored extraction payload is obsolete; rebuild with the current analyzer"),
                false
            ),
            Some("payload-obsolete")
        );
        assert_eq!(
            rebuild_required_reason(Some("source tree differs"), false),
            None
        );
        assert_eq!(rebuild_required_reason(None, true), Some("schema-behind"));
        assert_eq!(
            rebuild_required_reason(
                Some(
                    "required index idx_unresolved_rows_callee is missing; the store would answer \
                     correctly and scan for every answer — run `devmap build` to recreate missing indexes"
                ),
                false
            ),
            Some("missing-indexes")
        );
    }

    #[test]
    fn two_roots_with_stores_are_an_error_naming_both() {
        let first = scratch("two-a");
        let second = scratch("two-b");
        plant_store(&first);
        plant_store(&second);
        let err = RootResolveInput {
            mcp_roots: Some(vec![first.clone(), second.clone()]),
            client_cwd: scratch("two-cwd"),
            explicit_db: None,
        }
        .resolve()
        .expect_err("two stores must not first-wins");
        assert!(names(&err, &first), "error must name the first root: {err}");
        assert!(
            names(&err, &second),
            "error must name the second root: {err}"
        );
        assert!(
            err.to_lowercase().contains("repo_path")
                || err.to_lowercase().contains("ambiguous")
                || err.contains("more than one"),
            "error must tell the caller how to disambiguate: {err}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn windows_file_uri_is_not_reinterpreted_as_a_unix_path() {
        assert!(file_uri_to_path("file:///C:/Users/nobody/project").is_none());
        assert!(file_uri_to_path("file://localhost/C:/Users/nobody").is_none());
        assert!(file_uri_to_path("https://example.com/repo").is_none());
        let unix = file_uri_to_path("file:///Users/example/project").unwrap();
        assert_eq!(unix, PathBuf::from("/Users/example/project"));
        let local = file_uri_to_path("file://localhost/Users/example/project").unwrap();
        assert_eq!(local, PathBuf::from("/Users/example/project"));
        let encoded = file_uri_to_path("file:///tmp/foo%20bar").unwrap();
        assert_eq!(encoded, PathBuf::from("/tmp/foo bar"));
        assert!(
            file_uri_to_path("file:///tmp/foo%00bar").is_none(),
            "a NUL in a file URI must not become a PathBuf"
        );
        assert!(
            file_uri_to_path("file://127.0.0.1/Users/example/project").is_none(),
            "only localhost is a recognised file URI host, not an IP"
        );
        assert!(
            file_uri_to_path("file:/Users/example/project").is_none(),
            "a single-slash file: URI is not a unix path"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_unix_file_uri_is_not_reinterpreted_on_windows() {
        assert_eq!(
            file_uri_to_path("file:///C:/Users/example/project").unwrap(),
            PathBuf::from(r"C:\Users\example\project")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/D:/src/a%20b").unwrap(),
            PathBuf::from(r"D:\src\a b")
        );
        assert!(
            file_uri_to_path("file:///Users/example/project").is_none(),
            "a drive-less URI must not resolve against the current drive"
        );
        assert!(file_uri_to_path("file://example.com/C:/x").is_none());
        assert!(file_uri_to_path("file:///C:/tmp/foo%00bar").is_none());
        assert!(file_uri_to_path("https://example.com/repo").is_none());
    }

    #[test]
    fn repo_path_is_refused_in_the_other_platform_s_spelling() {
        #[cfg(not(windows))]
        let (foreign, marker) = (r"C:\Users\nobody\project", "Windows path");
        #[cfg(windows)]
        let (foreign, marker) = ("/Users/nobody/project", "unix path");
        let err = validate_repo_path(foreign).expect_err("a foreign path must be refused");
        assert!(err.contains(marker), "{err}");
        // And a real directory in this host's own spelling opens.
        let here = scratch("native-spelling");
        let opened = validate_repo_path(here.to_str().unwrap()).expect("native path opens");
        assert_eq!(opened, here.canonicalize().unwrap());
    }

    // A host that forgot to expand a placeholder hands over its literal text.
    // That is refused by name, before the filesystem is asked, so the operator
    // reads "unexpanded variable" rather than "relative path" or "no such
    // directory" — and so `/srv/$REPO/x` never opens a directory that happens
    // to be spelled that way.
    #[test]
    fn repo_path_naming_an_unexpanded_variable_is_refused_by_name() {
        for raw in [
            "${CLAUDE_PROJECT_DIR}",
            "${CLAUDE_PROJECT_DIR}/sub",
            "$HOME/x",
            "/srv/${REPO}/x",
            "/srv/$REPO/x",
            "/srv/$_private/x",
            "%USERPROFILE%/repo",
            "/srv/%REPO%/x",
        ] {
            let err = validate_repo_path(raw).expect_err(raw);
            assert!(err.contains("unexpanded variable"), "{raw}: {err}");
        }
    }

    // A `$` or `%` that cannot begin a variable name is part of a directory
    // name: an administrative share (`\\host\c$\repo`), a trailing-`$`
    // directory (`/srv/team$/repo`), a lone percent. Refusing every `$` turned
    // those real roots away.
    #[test]
    fn a_dollar_or_percent_that_names_no_variable_is_not_a_placeholder() {
        for raw in [
            r"\\host\c$\repo",
            "/srv/team$/repo",
            "/tmp/a$/b",
            "/tmp/a$",
            "/tmp/$/b",
            "/tmp/${/b",
            "/tmp/${}/b",
            "/tmp/$1/b",
            "/tmp/50%/b",
            "/tmp/%/b",
            "/tmp/%%/b",
            "/tmp/%1%/b",
        ] {
            assert_eq!(unexpanded_variable(raw), None, "{raw}");
        }
    }

    #[test]
    fn an_existing_root_with_a_dollar_in_a_name_opens() {
        let base = scratch("dollar-root");
        let root = base.join("a$").join("b");
        fs::create_dir_all(&root).unwrap();
        let raw = root.to_str().unwrap();
        let opened = validate_repo_path(raw).expect("a `$` that is no variable is a name");
        assert_eq!(opened, root.canonicalize().unwrap());
    }

    #[test]
    fn effective_store_refuses_a_retired_base_store_pointer_with_no_store_or_lease() {
        let root = scratch("legacy-pointer");
        assert_eq!(effective_store_for_root(&root), Ok(None));
        let pointer = root.join(".devmap/codeintel/base_store_ref.json");
        fs::create_dir_all(pointer.parent().unwrap()).unwrap();
        fs::write(&pointer, br#"{"anchor_repo_root":"/nowhere"}"#).unwrap();
        let err = effective_store_for_root(&root).expect_err("a legacy pointer fails closed");
        assert!(err.contains("retired legacy worktree pointer"), "{err}");
        assert!(err.contains("devmap seed --stacked --from"), "{err}");
        // A store beside the pointer makes the pointer moot.
        let store = plant_store(&root);
        assert_eq!(effective_store_for_root(&root), Ok(Some(store)));
        let _ = fs::remove_dir_all(&root);
    }

    /// Characters a terminal or a bidirectional renderer would act on, or that
    /// hide text: none may reach the MCP error text raw.
    const HOSTILE: &[char] = &[
        '\u{202e}',
        '\u{2066}',
        '\u{200f}',
        '\u{200d}',
        '\u{200b}',
        '\u{2028}',
        '\u{feff}',
        '\u{e0041}',
        '\u{1b}',
    ];

    fn hostile_lane(name: &str) -> PathBuf {
        let root = scratch(name).join("lane\u{202e}evil\u{2066}x\u{200f}\u{200d}\u{e0041}");
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn assert_clean(err: &str) {
        for c in HOSTILE {
            assert!(
                !err.contains(*c),
                "U+{:04X} reached the error raw: {err:?}",
                *c as u32
            );
        }
        assert!(
            err.contains("\\u{202e}"),
            "the escape names what was there: {err:?}"
        );
    }

    /// F3: the corrupt-lease arm repeated the lease path and the root raw.
    #[test]
    fn a_corrupt_lease_error_carries_no_raw_format_characters() {
        let root = hostile_lane("f3");
        let lease = paths::stack_lease_path(&root);
        fs::create_dir_all(lease.parent().unwrap()).unwrap();
        fs::write(&lease, b"{not json").unwrap();
        let err = effective_store_for_root(&root).expect_err("a corrupt lease fails closed");
        assert!(err.contains("corrupt or unreadable"), "{err}");
        assert_clean(&err);
    }

    /// F4: the missing-base arm repeated lease path, base path and root raw.
    #[test]
    fn a_missing_base_error_carries_no_raw_format_characters() {
        let root = hostile_lane("f4");
        let lease = paths::stack_lease_path(&root);
        fs::create_dir_all(lease.parent().unwrap()).unwrap();
        let record = serde_json::json!({
            "sha256": "0".repeat(64), "len": 1, "mtime_ns": 1, "ctime_ns": 1, "ino": 1, "dev": 1
        });
        let body = serde_json::json!({
            "format_version": devmap_query::stacked::STACK_FORMAT_VERSION,
            "generation_id": 1,
            "head_sha": "a".repeat(40),
            "source_repo_root": "/nowhere",
            "base": record,
            "base_blob_sha256": "0".repeat(64),
            "common_git_dir": root.join(".git").to_str().unwrap(),
            "worktree_root": root.to_str().unwrap(),
            "leased_at_unix_ms": 1,
            "rebases_after_dirty_files": 1,
            "rebases_after_delta_bytes": 1,
        });
        fs::write(&lease, serde_json::to_vec(&body).unwrap()).unwrap();
        let err = effective_store_for_root(&root).expect_err("a missing base fails closed");
        assert!(err.contains("missing base snapshot"), "{err}");
        assert_clean(&err);
    }

    /// A deep root is cut with a marker, not echoed whole.
    #[test]
    fn a_missing_base_error_bounds_a_long_root() {
        let root = scratch("f4-long").join("d".repeat(240));
        fs::create_dir_all(&root).unwrap();
        let lease = paths::stack_lease_path(&root);
        fs::create_dir_all(lease.parent().unwrap()).unwrap();
        let body = serde_json::json!({
            "format_version": devmap_query::stacked::STACK_FORMAT_VERSION,
            "generation_id": 1, "head_sha": "a".repeat(40), "source_repo_root": "/nowhere",
            "base": {"sha256": "0".repeat(64), "len": 1, "mtime_ns": 1, "ctime_ns": 1, "ino": 1, "dev": 1},
            "base_blob_sha256": "0".repeat(64),
            "common_git_dir": root.join(".git").to_str().unwrap(),
            "worktree_root": root.to_str().unwrap(), "leased_at_unix_ms": 1,
            "rebases_after_dirty_files": 1, "rebases_after_delta_bytes": 1,
        });
        fs::write(&lease, serde_json::to_vec(&body).unwrap()).unwrap();
        let err = effective_store_for_root(&root).expect_err("fails closed");
        assert!(err.contains("bytes]"), "a cut names itself: {err}");
    }

    #[test]
    fn discovery_resolves_monorepo_subdirectory_to_enclosing_worktree_root() {
        let base = scratch("walkup-sub");
        let repo = base.join("monorepo");
        let subdir = repo.join("packages/api");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&subdir).unwrap();
        let store = paths::store_path(&repo);
        fs::create_dir_all(store.parent().unwrap()).unwrap();
        fs::write(&store, b"sqlite").unwrap();

        let canon_repo = repo.canonicalize().unwrap();
        // Via client_cwd inside subdirectory
        let from_cwd = RootResolveInput {
            mcp_roots: None,
            client_cwd: subdir.clone(),
            explicit_db: None,
        };
        assert_eq!(from_cwd.candidate_roots(), vec![canon_repo.clone()]);
        let cwd_ref = from_cwd.resolve().unwrap();
        assert_eq!(cwd_ref.store, Some(store.canonicalize().unwrap()));
        assert_eq!(cwd_ref.root, canon_repo);
        assert_eq!(cwd_ref.resolved_from, "cwd");

        // Via mcp_roots inside subdirectory
        let from_mcp = RootResolveInput {
            mcp_roots: Some(vec![subdir.clone()]),
            client_cwd: base.clone(),
            explicit_db: None,
        };
        assert_eq!(from_mcp.candidate_roots(), vec![canon_repo.clone()]);
        let mcp_ref = from_mcp.resolve().unwrap();
        assert_eq!(mcp_ref.store, Some(store.canonicalize().unwrap()));
        assert_eq!(mcp_ref.root, canon_repo);
        assert_eq!(mcp_ref.resolved_from, "mcp_roots");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn discovery_stops_at_nested_git_boundary_without_climbing_to_outer_repo() {
        let base = scratch("walkup-nested");
        let outer = base.join("outer");
        let inner = outer.join("vendor/inner");
        let inner_sub = inner.join("src");
        fs::create_dir_all(outer.join(".git")).unwrap();
        fs::create_dir_all(inner.join(".git")).unwrap();
        fs::create_dir_all(&inner_sub).unwrap();
        // Only outer has a store; inner has none.
        let outer_store = paths::store_path(&outer);
        fs::create_dir_all(outer_store.parent().unwrap()).unwrap();
        fs::write(&outer_store, b"sqlite").unwrap();

        let input = RootResolveInput {
            mcp_roots: Some(vec![inner_sub.clone()]),
            client_cwd: inner_sub,
            explicit_db: None,
        };
        assert!(
            input.candidate_roots().is_empty(),
            "must not climb past inner .git into outer repo"
        );
        assert!(input.resolve().is_err());

        let _ = fs::remove_dir_all(&base);
    }

    fn plant_workspace(root: &Path) -> PathBuf {
        let registry = paths::workspace_path(root);
        fs::create_dir_all(registry.parent().unwrap()).unwrap();
        fs::write(&registry, b"{}").unwrap();
        registry
    }

    #[test]
    fn workspace_registry_target_discovers_unindexed_polyrepo_and_distinguishes_diagnostics() {
        let poly = scratch("ws-poly");
        let indexed = scratch("ws-indexed");
        plant_workspace(&poly);
        plant_store(&indexed);

        let input = RootResolveInput {
            mcp_roots: Some(vec![poly.clone(), indexed.clone()]),
            client_cwd: scratch("ws-empty-cwd"),
            explicit_db: None,
        };

        // Store discovery sees only `indexed`; workspace discovery sees only `poly`.
        assert_eq!(
            input.candidate_roots_for(TargetKind::RepositoryStore),
            vec![indexed.canonicalize().unwrap()]
        );
        assert_eq!(
            input.candidate_roots_for(TargetKind::WorkspaceRegistry),
            vec![poly.canonicalize().unwrap()]
        );

        let ws = input
            .resolve_for(TargetKind::WorkspaceRegistry)
            .expect("unique workspace registry must resolve");
        assert_eq!(ws.root, poly.canonicalize().unwrap());
        assert_eq!(ws.store, None);
        assert_eq!(ws.resolved_from, "mcp_roots");

        let repo = input
            .resolve_for(TargetKind::RepositoryStore)
            .expect("unique repository store must resolve");
        assert_eq!(repo.root, indexed.canonicalize().unwrap());
        assert!(repo.store.is_some());
        assert_eq!(repo.resolved_from, "mcp_roots");

        // Missing workspace registry error names `.devmap/workspace.json`, not `devmap.sqlite`.
        let err = RootResolveInput {
            mcp_roots: Some(vec![indexed.clone()]),
            client_cwd: scratch("ws-missing-cwd"),
            explicit_db: None,
        }
        .resolve_for(TargetKind::WorkspaceRegistry)
        .expect_err("indexed repo without registry must fail workspace resolution");
        assert!(err.contains("workspace registry"), "{err}");
        assert!(err.contains("devmap workspace add"), "{err}");
    }

    #[test]
    fn effective_store_for_root_opens_migrated_stacked_worktree_by_sha256_and_fails_closed_on_mismatch(
    ) {
        let migrated = scratch("stacked-migrated");
        let lease_path = paths::stack_lease_path(&migrated);
        let stack_dir = lease_path.parent().unwrap().join("stack");
        fs::create_dir_all(&stack_dir).unwrap();
        let base_sqlite = stack_dir.join("base.sqlite");
        let payload = b"migrated-base-sqlite-bytes-v1";
        fs::write(&base_sqlite, payload).unwrap();
        let sha = devmap_query::stacked::sha256_file_hex(&base_sqlite).unwrap();

        // Lease records an old host path and old ino/dev that no longer exist.
        let lease = devmap_query::stacked::StackLease {
            format_version: 2,
            generation_id: 1,
            head_sha: "a".repeat(40),
            source_repo_root: "/old-vm/mount/donor".to_owned(),
            source_repo_id: Some("repo:550e8400-e29b-41d4-a716-446655440000".to_owned()),
            base_blob_sha256: None,
            common_git_dir: None,
            base: devmap_query::stacked::FileRecord {
                sha256: sha,
                len: payload.len() as u64,
                mtime_ns: 1,
                ctime_ns: 1,
                ino: 999_999,
                dev: 888_888,
                ino_hi: 0,
            },
            csr: None,
            worktree_root: "/old-vm/mount/worktree".to_owned(),
            worktree_rel_path: Some(".gitpulse/worktrees/lane".to_owned()),
            leased_at_unix_ms: 1_700_000_000_000,
            rebases_after_dirty_files: 64,
            rebases_after_delta_bytes: 1024 * 1024,
        };
        fs::write(&lease_path, serde_json::to_vec_pretty(&lease).unwrap()).unwrap();

        let resolved = effective_store_for_root(&migrated)
            .expect("matching sha256 base.sqlite must open after mount path and inode change")
            .expect("must return Some(base_sqlite)");
        assert_eq!(resolved, base_sqlite);

        // Tampering with base.sqlite (same length, different byte) must fail closed.
        let mut tampered = payload.to_vec();
        tampered[0] ^= 0xff;
        fs::write(&base_sqlite, &tampered).unwrap();
        let err = effective_store_for_root(&migrated)
            .expect_err("tampered base.sqlite must fail closed on sha256 mismatch");
        assert!(err.contains("sha256 mismatch"), "unexpected error: {err}");
    }
}
