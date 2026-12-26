//! What `doctor` and `paths` report about this installation: the devmap
//! binaries on disk, MCP registrations, the plugin, and stale servers.

use std::path::{Path, PathBuf};

use crate::{claude, integrate, sha256};

/// What the whole binary inventory may spend hashing, shared across every file
/// it discovers rather than granted to each.
///
/// A health check that can run for an unbounded time is worse than one that
/// reports "unknown": `devmap paths` is what the generated agent guide tells
/// every agent to run first, and hashing this process's own 104 MiB unoptimised
/// executable used to take it past half a minute with nothing to stop it.
///
/// The byte ceiling is the bound that actually decides the common case, and it
/// is set well above any devmap that exists — a release binary is ~61 MiB, an
/// unoptimised one ~104 MiB — so a real install always gets a real digest, on
/// an idle machine and a busy one alike. The clock is the backstop for a
/// filesystem that answers slowly rather than for work that is merely large;
/// eight seconds leaves better than twice the headroom under the twenty this
/// command's own passive-diagnostics test allows a single invocation.
const BINARY_HASH_WALL_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

const BINARY_HASH_BYTE_BUDGET: u64 = 512 * 1024 * 1024;

/// The three hash fields of one inventory row.
///
/// Three states, never two: hashed, absent (there is no file to hash), and
/// unavailable (there is, and the budget or the filesystem stopped us). The
/// last must not arrive looking like either of the others.
struct BinaryHash {
    sha256: serde_json::Value,
    status: &'static str,
    error: serde_json::Value,
}

/// The hash fields for one row: memo first, budget only on a miss.
///
/// `digests` is asked before `budget` is touched, because a remembered digest
/// costs one `stat` and no bytes. That ordering is what lets the byte ceiling be
/// set for a single cold hash rather than for however many binaries a machine
/// has accumulated.
fn hash_binary(
    resolved: &Path,
    exists: bool,
    digests: &mut crate::digest_cache::BinaryDigests,
    budget: &mut sha256::Budget,
) -> BinaryHash {
    if !exists {
        return BinaryHash {
            sha256: serde_json::Value::Null,
            status: "absent",
            error: serde_json::Value::Null,
        };
    }
    match digests.digest_within(resolved, budget) {
        sha256::FileDigest::Hashed(digest) => BinaryHash {
            sha256: serde_json::json!(digest),
            status: "hashed",
            error: serde_json::Value::Null,
        },
        sha256::FileDigest::Unavailable(reason) => BinaryHash {
            sha256: serde_json::Value::Null,
            status: "unavailable",
            error: serde_json::json!(reason),
        },
    }
}

/// Every `devmap` on `PATH` and referenced from common host MCP configs.
///
/// The digests are the expensive part of this inventory — tens to hundreds of
/// megabytes of SHA-256 — and they change only when a binary is rebuilt, so
/// they are memoised on `(path, size, mtime, ctime)`. See
/// [`crate::digest_cache`]; a memo that cannot be read or written costs a
/// rehash and never an answer.
///
/// `digests` is passed in rather than opened here because the two callers
/// differ on one point: `paths` may leave a memo behind and `doctor` may not.
/// Stating that at the call site keeps the policy where the contract is.
/// Resolve the user's home directory, falling back to `USERPROFILE` when
/// `HOME` is unset or empty (the standard Windows environment).
pub(crate) fn user_home_dir() -> Option<PathBuf> {
    resolve_home_from_vars(
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("USERPROFILE").as_deref(),
    )
}

/// [`user_home_dir`] over given values, so a test needs no environment change.
pub(crate) fn resolve_home_from_vars(
    home: Option<&std::ffi::OsStr>,
    userprofile: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    home.filter(|v| !v.is_empty())
        .or_else(|| userprofile.filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

/// Candidate executable filenames for `name` inside a `PATH` directory.
/// On Windows, check `<name>.exe` first (unless `name` already ends with
/// `.exe`), then `<name>`.
fn path_binary_candidates(dir: &Path, name: &str, windows: bool) -> Vec<PathBuf> {
    if windows && !name.to_ascii_lowercase().ends_with(".exe") {
        vec![dir.join(format!("{name}.exe")), dir.join(name)]
    } else {
        vec![dir.join(name)]
    }
}

/// Resolve every `devmap` executable present in `dirs`, in `PATH` order,
/// deduplicated by canonical path. On Windows `devmap.exe` is checked first.
fn resolve_devmap_in_path_dirs(
    dirs: impl IntoIterator<Item = PathBuf>,
    is_windows: bool,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in path_binary_candidates(&dir, "devmap", is_windows) {
            let Ok(resolved) = candidate.canonicalize() else {
                continue;
            };
            if !resolved.is_file() {
                continue;
            }
            if seen.insert(resolved.clone()) {
                out.push(resolved);
            }
        }
    }
    out
}

pub(crate) fn inventory_devmap_binaries(
    root: &Path,
    digests: &mut crate::digest_cache::BinaryDigests,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    // One budget for the whole inventory. Per-file budgets would let n binaries
    // cost n times the bound the caller was promised.
    let mut budget = sha256::Budget::new(BINARY_HASH_WALL_BUDGET, BINARY_HASH_BYTE_BUDGET);
    if let Some(path_var) = std::env::var_os("PATH") {
        for resolved in resolve_devmap_in_path_dirs(std::env::split_paths(&path_var), cfg!(windows))
        {
            let key = resolved.display().to_string();
            if !seen.insert(key.clone()) {
                continue;
            }
            let probe = inspect_devmap_identity(&resolved);
            let hash = hash_binary(&resolved, true, digests, &mut budget);
            rows.push(serde_json::json!({
                "path": key,
                "source": "PATH",
                "version": probe.version,
                "build_id": probe.build_id,
                "probe_error": probe.error,
                "probe_status": probe.status,
                "sha256": hash.sha256,
                "sha256_status": hash.status,
                "sha256_error": hash.error,
                "exists": true,
            }));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(resolved) = exe.canonicalize() {
            let key = resolved.display().to_string();
            if seen.insert(key.clone()) {
                let hash = hash_binary(&resolved, resolved.is_file(), digests, &mut budget);
                rows.push(serde_json::json!({
                    "path": key,
                    "source": "current_exe",
                    "probe_status": "current_process",
                    "probe_error": serde_json::Value::Null,
                    "version": Some(env!("CARGO_PKG_VERSION")),
                    "build_id": Some(env!("DEVMAP_BUILD_ID")),
                    "sha256": hash.sha256,
                    "sha256_status": hash.status,
                    "sha256_error": hash.error,
                    "exists": true,
                }));
            }
        }
    }
    for site in host_mcp_config_paths(root) {
        let base_dir = site.project_scoped.then_some(root);
        for (label, command) in read_server_commands_from_site(&site, claude::MCP_SERVER_NAME) {
            let resolved = resolve_devmap_command_in(&command, base_dir);
            let key = resolved.display().to_string();
            if seen.insert(key.clone()) {
                let probe = inspect_devmap_identity(&resolved);
                let exists = resolved.is_file();
                let hash = hash_binary(&resolved, exists, digests, &mut budget);
                rows.push(serde_json::json!({
                    "path": key,
                    "source": label,
                    "version": probe.version,
                    "build_id": probe.build_id,
                    "probe_error": probe.error,
                    "probe_status": probe.status,
                    "sha256": hash.sha256,
                    "sha256_status": hash.status,
                    "sha256_error": hash.error,
                    "exists": exists,
                }));
            } else if let Some(existing) = rows.iter_mut().find(|r| r["path"] == key) {
                let source = existing["source"].as_str().unwrap_or("").to_string();
                existing["source"] = serde_json::json!(format!("{source},{label}"));
            }
        }
    }
    // Once, after the whole pass: the same binary is routinely reached through
    // `PATH`, `current_exe` and several MCP configs, and one write per row
    // would publish the memo repeatedly for a single answer.
    digests.save();
    Ok(rows)
}

/// Unique host-configured MCP binary paths for both `devmap` and `devcouncil`
/// across all discovered host MCP configs (including `~/.claude.json`
/// `projects.<repo>.mcpServers`). Consumed by `devcouncil doctor --mcp`.
pub(crate) fn host_mcp_binary_inventory(root: &Path) -> serde_json::Value {
    let sites = host_mcp_config_paths(root);
    let collect = |server_name: &str| -> Vec<serde_json::Value> {
        let mut rows: Vec<serde_json::Value> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for site in &sites {
            // Skip non-loaded plugin bundle sources for live host probing.
            if site.host.is_none() {
                continue;
            }
            let base_dir = site.project_scoped.then_some(root);
            for (label, command) in read_server_commands_from_site(site, server_name) {
                let resolved = resolve_devmap_command_in(&command, base_dir);
                let key = resolved.display().to_string();
                if seen.insert(key.clone()) {
                    rows.push(serde_json::json!({
                        "path": key,
                        "command": command,
                        "source": label,
                        "exists": resolved.is_file(),
                    }));
                } else if let Some(existing) = rows.iter_mut().find(|r| r["path"] == key) {
                    let source = existing["source"].as_str().unwrap_or("").to_string();
                    existing["source"] = serde_json::json!(format!("{source},{label}"));
                }
            }
        }
        rows
    };
    serde_json::json!({
        "devmap": collect(claude::MCP_SERVER_NAME),
        "devcouncil": collect("devcouncil"),
    })
}

/// The host (or Claude Code profile) that loads an MCP config document.
///
/// Two registrations are duplicates only when one host/profile loads both.
/// Cursor, Antigravity, Codex, OpenCode, Warp, and distinct Claude Code
/// profiles never share a process, so an entry in each is separate hosts
/// served once apiece.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum McpHost {
    Cursor,
    /// `"claude-code"` for the active profile (`CLAUDE_CONFIG_DIR` or
    /// `~/.claude`), and `"claude-code (<name>)"` for sibling profiles such as
    /// `~/.claude-chandra`.
    ClaudeCode(String),
    Antigravity,
    Codex,
    OpenCode,
    Warp,
}

impl McpHost {
    fn from_integrate_host(host: integrate::Host) -> Self {
        match host {
            integrate::Host::Cursor => Self::Cursor,
            integrate::Host::Claude => Self::ClaudeCode("claude-code".to_string()),
            integrate::Host::Codex => Self::Codex,
            integrate::Host::Antigravity => Self::Antigravity,
            integrate::Host::OpenCode => Self::OpenCode,
            integrate::Host::Warp => Self::Warp,
        }
    }

    fn integrate_host(&self) -> integrate::Host {
        match self {
            Self::Cursor => integrate::Host::Cursor,
            Self::ClaudeCode(_) => integrate::Host::Claude,
            Self::Antigravity => integrate::Host::Antigravity,
            Self::Codex => integrate::Host::Codex,
            Self::OpenCode => integrate::Host::OpenCode,
            Self::Warp => integrate::Host::Warp,
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::ClaudeCode(label) => label.as_str(),
            other => other.integrate_host().as_str(),
        }
    }

    fn rewrite_host(&self) -> &'static str {
        self.integrate_host().as_str()
    }
}

/// How an MCP config document encodes its server map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpConfigFormat {
    /// JSON `{"mcpServers": { "<name>": { "command": "...", "args": [...] } }}`.
    JsonMcpServers,
    /// TOML `[mcp_servers.<name>]`.
    TomlMcpServers,
    /// OpenCode JSON `{"mcp": { "<name>": { "command": ["...", ...] } }}`.
    JsonOpenCodeMcp,
    /// Bare root JSON server map `{ "<name>": { "command": "...", "args": [...] } }` (Warp).
    JsonBareMap,
}

/// Map a host and its shared [`integrate::HostMcpDoc`] descriptor to the
/// parser format used by diagnostics. Exhaustively matches [`integrate::Host`]
/// so adding a new host requires explicit diagnostic format handling.
fn mcp_config_format(host: integrate::Host, doc: &integrate::HostMcpDoc) -> McpConfigFormat {
    match host {
        integrate::Host::Cursor | integrate::Host::Claude | integrate::Host::Antigravity => {
            debug_assert_eq!(doc.format, integrate::DocFormat::Json);
            debug_assert_eq!(doc.container, Some("mcpServers"));
            McpConfigFormat::JsonMcpServers
        }
        integrate::Host::Codex => {
            debug_assert_eq!(doc.format, integrate::DocFormat::Toml);
            McpConfigFormat::TomlMcpServers
        }
        integrate::Host::OpenCode => {
            debug_assert_eq!(doc.format, integrate::DocFormat::Json);
            debug_assert_eq!(doc.container, Some("mcp"));
            McpConfigFormat::JsonOpenCodeMcp
        }
        integrate::Host::Warp => {
            debug_assert_eq!(doc.format, integrate::DocFormat::Json);
            debug_assert_eq!(doc.container, None);
            McpConfigFormat::JsonBareMap
        }
    }
}

/// One MCP config document a diagnostic inspects.
struct McpConfigSite {
    label: String,
    path: PathBuf,
    format: McpConfigFormat,
    /// `None` for a document no host loads as it stands: the plugin bundle a
    /// marketplace installs *from*, a plugin Claude Code has disabled, or a
    /// project server rejected by `disabledMcpjsonServers`. Still inventoried —
    /// it names a binary — but never counted as a registration.
    host: Option<McpHost>,
    /// True for a plugin-provided registration (Claude Code plugin `.mcp.json`
    /// or Antigravity plugin `mcp.json`). Plugin servers do not collapse with
    /// user/project scopes, so even a pinned entry beside one is a second server.
    plugin: bool,
    /// True when this site is Claude Code's project `<cwd>/.mcp.json`, so
    /// per-server `disabledMcpjsonServers` checks apply.
    claude_project_mcp: bool,
    /// True when the host profile's own settings (e.g. Claude Code
    /// `<profile>/settings.json`'s `env`) set `WAYLODE_MCP_NO_DEVMAP=1` (or
    /// legacy `GITPULSE_MCP_NO_DEVMAP=1`), suppressing embedded `devmap_*`
    /// tools for plugins loaded by that profile even when the upstream plugin
    /// `.mcp.json` does not set `env`.
    profile_disables_embedded_devmap: bool,
    /// True when this config document belongs to the inspected project root
    /// (rather than a user-home config), so relative commands resolve against
    /// `root` instead of the caller's process working directory.
    project_scoped: bool,
}

impl McpConfigSite {
    /// True when this site is a Claude Code global config document
    /// (`~/.claude.json` or a sibling profile's `~/.claude-*/.claude.json`)
    /// that carries both top-level `mcpServers` and per-project
    /// `projects.<repo>.mcpServers`.
    fn is_claude_global_config(&self) -> bool {
        matches!(self.host, Some(McpHost::ClaudeCode(_)))
            && !self.plugin
            && !self.claude_project_mcp
            && !self.project_scoped
    }
}

/// Marketplace-root `.mcp.json` files from the bundle layout before the plugin
/// moved into its own `<out>/devmap/` directory. No host loads a file at a
/// marketplace root; the in-place plugin a local marketplace does load is
/// reached through [`claude::claude_plugin_install`].
const PLUGIN_BUNDLE_SOURCES: &[&str] = &[
    ".devcouncil/devmap-plugin/.mcp.json",
    ".devmap/devmap-plugin/.mcp.json",
];

fn host_mcp_config_paths(root: &Path) -> Vec<McpConfigSite> {
    let home = user_home_dir();
    host_mcp_config_sites(home.as_deref(), root)
}

/// `path` spelled `~/...` when it lives under `home`, else as is. The `~`
/// spelling is separated by `/` on every platform, like the literal labels.
fn display_under_home(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => {
            let parts: Vec<_> = rest.iter().map(|part| part.to_string_lossy()).collect();
            format!("~/{}", parts.join("/"))
        }
        Err(_) => path.display().to_string(),
    }
}

fn host_mcp_config_sites(home: Option<&Path>, root: &Path) -> Vec<McpConfigSite> {
    let site = |label: String, path: PathBuf, format: McpConfigFormat, host: Option<McpHost>| {
        McpConfigSite {
            label,
            path,
            format,
            host,
            plugin: false,
            claude_project_mcp: false,
            profile_disables_embedded_devmap: false,
            project_scoped: false,
        }
    };
    let mut out = Vec::new();
    if let Some(home) = home {
        for &host in integrate::Host::all() {
            match host {
                integrate::Host::Cursor => {
                    if let Some((path, doc)) = host.user_document(home) {
                        out.push(site(
                            doc.rel.to_string(),
                            path,
                            mcp_config_format(host, &doc),
                            Some(McpHost::from_integrate_host(host)),
                        ));
                    }
                }
                integrate::Host::Claude => {
                    // Claude Code: scan EVERY profile (`~/.claude`,
                    // `CLAUDE_CONFIG_DIR`, and sibling `~/.claude-*` profiles
                    // such as `~/.claude-chandra`).
                    for profile in claude::claude_profiles(home) {
                        let claude_host = McpHost::ClaudeCode(profile.host_label.clone());
                        let profile_no_devmap =
                            claude_settings_disables_embedded_devmap(&profile.config_dir);
                        out.push(McpConfigSite {
                            profile_disables_embedded_devmap: profile_no_devmap,
                            ..site(
                                display_under_home(&profile.global_config, home),
                                profile.global_config.clone(),
                                McpConfigFormat::JsonMcpServers,
                                Some(claude_host.clone()),
                            )
                        });
                        // Only the copy Claude Code loads: in place for a
                        // local-directory marketplace, else the version its
                        // install record names.
                        let install = claude::claude_plugin_install_in(&profile.config_dir);
                        let plugin_host =
                            (install.enabled == Some(true)).then(|| claude_host.clone());
                        for plugin in &install.loaded {
                            let mcp = plugin.dir.join(".mcp.json");
                            if mcp.is_file() {
                                out.push(McpConfigSite {
                                    plugin: plugin_host.is_some(),
                                    ..site(
                                        mcp.display().to_string(),
                                        mcp,
                                        McpConfigFormat::JsonMcpServers,
                                        plugin_host.clone(),
                                    )
                                });
                            }
                        }
                        // Enabled non-devmap plugins in this profile (e.g.
                        // waylode@* or gitpulse@*) that may serve embedded
                        // `devmap_*` tools.
                        for (plugin_key, mcp) in
                            claude::claude_enabled_other_plugin_mcps_in(&profile.config_dir)
                        {
                            out.push(McpConfigSite {
                                plugin: true,
                                profile_disables_embedded_devmap: profile_no_devmap,
                                ..site(
                                    format!("{plugin_key} ({})", display_under_home(&mcp, home)),
                                    mcp,
                                    McpConfigFormat::JsonMcpServers,
                                    Some(claude_host.clone()),
                                )
                            });
                        }
                    }
                }
                integrate::Host::Antigravity => {
                    // Antigravity global config and installed plugins under
                    // `~/.gemini/config/plugins/<plugin>/`.
                    if let Some((path, doc)) = host.user_document(home) {
                        out.push(site(
                            doc.rel.to_string(),
                            path,
                            mcp_config_format(host, &doc),
                            Some(McpHost::from_integrate_host(host)),
                        ));
                    }
                    let agy_plugins = home.join(".gemini/config/plugins");
                    if let Ok(entries) = std::fs::read_dir(&agy_plugins) {
                        let mut plugin_dirs: Vec<(String, PathBuf)> = entries
                            .flatten()
                            .filter_map(|entry| {
                                let path = entry.path();
                                if !path.is_dir() {
                                    return None;
                                }
                                let name = entry.file_name().to_str()?.to_string();
                                Some((name, path))
                            })
                            .collect();
                        plugin_dirs.sort_by(|a, b| a.0.cmp(&b.0));
                        for (name, dir) in plugin_dirs {
                            // Pick at most one MCP manifest per plugin
                            // directory so a plugin shipping both `mcp.json`
                            // and `mcp_config.json` for compatibility does not
                            // self-duplicate.
                            if let Some((file_name, mcp)) =
                                ["mcp.json", ".mcp.json", "mcp_config.json"]
                                    .into_iter()
                                    .map(|f| (f, dir.join(f)))
                                    .find(|(_, p)| p.is_file())
                            {
                                out.push(McpConfigSite {
                                    plugin: true,
                                    ..site(
                                        format!("~/.gemini/config/plugins/{name}/{file_name}"),
                                        mcp,
                                        McpConfigFormat::JsonMcpServers,
                                        Some(McpHost::Antigravity),
                                    )
                                });
                            }
                        }
                    }
                }
                integrate::Host::Codex => {
                    if let Some((path, doc)) = host.user_document(home) {
                        out.push(site(
                            doc.rel.to_string(),
                            path,
                            mcp_config_format(host, &doc),
                            Some(McpHost::from_integrate_host(host)),
                        ));
                    }
                }
                integrate::Host::OpenCode => {
                    if let Some((path, doc)) = host.user_document(home) {
                        let format = mcp_config_format(host, &doc);
                        out.push(site(
                            doc.rel.to_string(),
                            path.clone(),
                            format,
                            Some(McpHost::OpenCode),
                        ));
                        if let Some(opencode_dir) = path.parent() {
                            let opencode_jsonc = opencode_dir.join("opencode.jsonc");
                            if opencode_jsonc.is_file() {
                                out.push(site(
                                    "~/.config/opencode/opencode.jsonc".to_string(),
                                    opencode_jsonc,
                                    format,
                                    Some(McpHost::OpenCode),
                                ));
                            }
                        }
                    }
                }
                integrate::Host::Warp => {
                    // Warp has no user-scoped MCP config; it reads a
                    // project-scoped bare map passed via `oz agent run --mcp`.
                    debug_assert!(host.user_document(home).is_none());
                }
            }
        }

        for rel in PLUGIN_BUNDLE_SOURCES {
            let path = home.join(rel);
            if path.is_file() {
                out.push(site(
                    format!("~/{rel}"),
                    path,
                    McpConfigFormat::JsonMcpServers,
                    None,
                ));
            }
        }
    }

    // Project-scoped configs derived from the shared `integrate::Host` table.
    // Claude Code's project scope connects only once approved in an interactive
    // session, but `claude -p`, Agent SDK and cloud sessions load it without
    // asking, so an unapproved one still counts; a rejection in
    // `disabledMcpjsonServers` blocks it in every mode.
    for &host in integrate::Host::all() {
        let doc = host.project_document();
        out.push(McpConfigSite {
            claude_project_mcp: matches!(host, integrate::Host::Claude),
            project_scoped: true,
            ..site(
                doc.rel.to_string(),
                root.join(doc.rel),
                mcp_config_format(host, &doc),
                Some(McpHost::from_integrate_host(host)),
            )
        });
    }
    for rel in PLUGIN_BUNDLE_SOURCES {
        let path = root.join(rel);
        if path.is_file() {
            out.push(McpConfigSite {
                project_scoped: true,
                ..site(rel.to_string(), path, McpConfigFormat::JsonMcpServers, None)
            });
        }
    }
    out
}

/// One existing host entry that launches `devmap`: where it lives, the host to
/// re-integrate, and every word it passes (command, then args; or the
/// shell-split words of a hook command string).
struct HostEntry {
    at: String,
    rewrite: &'static str,
    /// A hook handler in a file `devmap integrate` does not own the commands
    /// of, as opposed to a server registration it rewrites.
    hook: bool,
    words: Vec<String>,
}

/// What a diagnostic could and could not read of the host documents.
#[derive(Default)]
struct HostEntries {
    entries: Vec<HostEntry>,
    /// Documents that exist but could not be read or parsed. Not clean, not a
    /// defect: unknown.
    unchecked: Vec<String>,
}

impl HostEntries {
    /// `Some(text)` for a document that exists; a missing one is not an entry.
    fn read(&mut self, path: &Path) -> Option<String> {
        match integrate::read_host_config(path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                self.unchecked
                    .push(format!("could not check {}: {error}", path.display()));
                None
            }
        }
    }

    fn read_json(&mut self, path: &Path) -> Option<serde_json::Value> {
        let text = self.read(path)?;
        match serde_json::from_str(&text) {
            Ok(value) => Some(value),
            Err(error) => {
                self.unchecked.push(format!(
                    "could not check {}: not strict JSON ({error}); a BOM or comments hide its entries from this check",
                    path.display()
                ));
                None
            }
        }
    }
}

fn json_command_and_args(entry: &serde_json::Value) -> Vec<String> {
    let mut words: Vec<String> = entry
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    words.extend(
        entry
            .get("args")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_string),
    );
    words
}

/// Every `devmap` launch an existing host entry makes: MCP documents, Codex's
/// `config.toml` and plugin hooks, OpenCode's plugin module, and the hook
/// handlers in Cursor's `hooks.json` and Claude Code's settings files.
fn host_devmap_entries(home: Option<&Path>, cwd: &Path) -> HostEntries {
    let mut found = HostEntries::default();
    for site in host_mcp_config_sites(home, cwd) {
        let Some(ref host) = site.host else { continue };
        let rewrite = host.rewrite_host();
        match site.format {
            McpConfigFormat::JsonMcpServers => {
                let Some(value) = found.read_json(&site.path) else {
                    continue;
                };
                if site.claude_project_mcp
                    && claude::claude_project_server_rejected(home, cwd, claude::MCP_SERVER_NAME)
                {
                    continue;
                }
                let filter = if site.is_claude_global_config() {
                    claude::config_scope::ProjectFilter::Matching(cwd)
                } else {
                    claude::config_scope::ProjectFilter::None
                };
                for scoped in
                    claude::config_scope::server_entries(&value, claude::MCP_SERVER_NAME, filter)
                {
                    found.entries.push(HostEntry {
                        at: scoped.scope.label_for(&site.path.display().to_string()),
                        rewrite,
                        hook: false,
                        words: json_command_and_args(scoped.entry),
                    });
                }
            }
            McpConfigFormat::JsonBareMap => {
                let Some(value) = found.read_json(&site.path) else {
                    continue;
                };
                let Some(entry) = value.pointer("/devmap") else {
                    continue;
                };
                found.entries.push(HostEntry {
                    at: site.path.display().to_string(),
                    rewrite,
                    hook: false,
                    words: json_command_and_args(entry),
                });
            }
            McpConfigFormat::TomlMcpServers => {
                let Some(text) = found.read(&site.path) else {
                    continue;
                };
                match text.parse::<toml::Table>() {
                    Ok(table) => {
                        if let Some(entry) = table
                            .get("mcp_servers")
                            .and_then(|servers| servers.get(claude::MCP_SERVER_NAME))
                        {
                            let mut words: Vec<String> = entry
                                .get("command")
                                .and_then(toml::Value::as_str)
                                .map(str::to_string)
                                .into_iter()
                                .collect();
                            words.extend(
                                entry
                                    .get("args")
                                    .and_then(toml::Value::as_array)
                                    .into_iter()
                                    .flatten()
                                    .filter_map(toml::Value::as_str)
                                    .map(str::to_string),
                            );
                            found.entries.push(HostEntry {
                                at: site.path.display().to_string(),
                                rewrite,
                                hook: false,
                                words,
                            });
                        }
                    }
                    Err(error) => found.unchecked.push(format!(
                        "could not check {}: not valid TOML ({error})",
                        site.path.display()
                    )),
                }
            }
            McpConfigFormat::JsonOpenCodeMcp => {
                let Some(value) = found.read_json(&site.path) else {
                    continue;
                };
                let Some(entry) = value.pointer("/mcp/devmap") else {
                    continue;
                };
                let words: Vec<String> = match entry.get("command") {
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect(),
                    Some(serde_json::Value::String(cmd)) => {
                        let mut w = vec![cmd.clone()];
                        w.extend(
                            entry
                                .get("args")
                                .and_then(serde_json::Value::as_array)
                                .into_iter()
                                .flatten()
                                .filter_map(serde_json::Value::as_str)
                                .map(str::to_string),
                        );
                        w
                    }
                    _ => Vec::new(),
                };
                if !words.is_empty() {
                    found.entries.push(HostEntry {
                        at: site.path.display().to_string(),
                        rewrite,
                        hook: false,
                        words,
                    });
                }
            }
        }
    }
    let mut hook_files: Vec<(PathBuf, &'static str)> = vec![
        (cwd.join(".cursor").join("hooks.json"), "cursor"),
        (
            cwd.join(".codex-plugin").join("hooks").join("hooks.json"),
            "codex",
        ),
    ];
    for name in ["settings.json", "settings.local.json"] {
        hook_files.push((cwd.join(".claude").join(name), "claude"));
    }
    if let Some(home) = home {
        hook_files.push((home.join(".cursor").join("hooks.json"), "cursor"));
        hook_files.push((
            claude::claude_config_dir(home).join("settings.json"),
            "claude",
        ));
    }
    for (path, rewrite) in hook_files {
        let Some(value) = found.read_json(&path) else {
            continue;
        };
        let mut commands = Vec::new();
        collect_hook_commands(
            value.get("hooks").unwrap_or(&serde_json::Value::Null),
            &mut commands,
        );
        for command in commands {
            found.entries.push(HostEntry {
                at: path.display().to_string(),
                rewrite,
                hook: true,
                words: shell_words(&command),
            });
        }
    }
    for state_rel in [".devcouncil", ".devmap"] {
        let plugin_path = cwd
            .join(state_rel)
            .join("integrations")
            .join("opencode_devmap_plugin.mjs");
        let Some(text) = found.read(&plugin_path) else {
            continue;
        };
        match extract_opencode_spawn_sync_executables(&text) {
            Ok(executables) => {
                for exe in executables {
                    found.entries.push(HostEntry {
                        at: plugin_path.display().to_string(),
                        rewrite: "opencode",
                        hook: false,
                        words: vec![exe],
                    });
                }
            }
            Err(reason) => found.unchecked.push(format!(
                "could not check {}: {reason}",
                plugin_path.display()
            )),
        }
    }
    found
}

/// Extract the executable string literal from every `spawnSync(...)` call in
/// an OpenCode DevMap plugin module.
///
/// Fails closed with `Err` if no `spawnSync(...)` call is found or if any
/// `spawnSync(...)` call passes a non-literal or malformed first argument, so
/// unreadable or tampered plugin modules are never reported clean.
fn extract_opencode_spawn_sync_executables(source: &str) -> Result<Vec<String>, String> {
    let mut executables = Vec::new();
    let mut i = 0;
    scan_js_for_spawn_sync(source, &mut i, false, &mut executables)?;
    if executables.is_empty() {
        return Err("no spawnSync(...) call found in OpenCode plugin".to_string());
    }
    Ok(executables)
}

fn scan_js_for_spawn_sync(
    source: &str,
    i: &mut usize,
    stop_at_brace: bool,
    executables: &mut Vec<String>,
) -> Result<(), String> {
    let bytes = source.as_bytes();
    let mut can_start_regex = true;
    let mut brace_depth: usize = 0;
    while *i < bytes.len() {
        match bytes[*i] {
            b if b.is_ascii_whitespace() => {
                *i += 1;
            }
            b'/' if *i + 1 < bytes.len() && bytes[*i + 1] == b'/' => {
                *i += 2;
                while *i < bytes.len() && bytes[*i] != b'\n' {
                    *i += 1;
                }
            }
            b'/' if *i + 1 < bytes.len() && bytes[*i + 1] == b'*' => {
                *i += 2;
                let mut closed = false;
                while *i + 1 < bytes.len() {
                    if bytes[*i] == b'*' && bytes[*i + 1] == b'/' {
                        *i += 2;
                        closed = true;
                        break;
                    }
                    *i += 1;
                }
                if !closed {
                    return Err("unterminated block comment in OpenCode plugin".to_string());
                }
            }
            b'/' if can_start_regex => {
                skip_js_regex_literal(bytes, i)?;
                can_start_regex = false;
            }
            b'"' | b'\'' => {
                let quote = bytes[*i];
                *i += 1;
                let mut closed = false;
                while *i < bytes.len() {
                    if bytes[*i] == b'\\' {
                        *i += 2;
                        continue;
                    }
                    if bytes[*i] == quote {
                        *i += 1;
                        closed = true;
                        break;
                    }
                    *i += 1;
                }
                if !closed {
                    return Err("unterminated string literal in OpenCode plugin".to_string());
                }
                can_start_regex = false;
            }
            b'`' => {
                skip_js_template_literal(source, i, executables)?;
                can_start_regex = false;
            }
            b'{' => {
                if stop_at_brace {
                    brace_depth += 1;
                }
                *i += 1;
                can_start_regex = true;
            }
            b'}' => {
                *i += 1;
                if stop_at_brace {
                    if brace_depth == 0 {
                        return Ok(());
                    }
                    brace_depth -= 1;
                }
                can_start_regex = true;
            }
            b')' | b']' => {
                *i += 1;
                can_start_regex = false;
            }
            b'(' | b'[' | b',' | b';' | b':' | b'=' | b'!' | b'?' | b'&' | b'|' | b'^' | b'~'
            | b'+' | b'-' | b'*' | b'/' | b'%' | b'<' | b'>' => {
                *i += 1;
                can_start_regex = true;
            }
            b if is_js_ident_start(b) => {
                let start = *i;
                *i += 1;
                while *i < bytes.len() && is_js_ident_char(bytes[*i]) {
                    *i += 1;
                }
                let ident = &source[start..*i];
                if ident == "spawnSync" {
                    let mut j = *i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'(' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        let (exe, next) = parse_js_string_literal(source, j)?;
                        executables.push(exe);
                        *i = next;
                        can_start_regex = false;
                        continue;
                    }
                }
                can_start_regex = is_js_regex_preceding_keyword(ident);
            }
            _ => {
                *i += 1;
                can_start_regex = false;
            }
        }
    }
    if stop_at_brace {
        return Err("unterminated template interpolation in OpenCode plugin".to_string());
    }
    Ok(())
}

fn skip_js_template_literal(
    source: &str,
    i: &mut usize,
    executables: &mut Vec<String>,
) -> Result<(), String> {
    let bytes = source.as_bytes();
    debug_assert_eq!(bytes[*i], b'`');
    *i += 1;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                *i += 2;
            }
            b'`' => {
                *i += 1;
                return Ok(());
            }
            b'$' if *i + 1 < bytes.len() && bytes[*i + 1] == b'{' => {
                *i += 2;
                scan_js_for_spawn_sync(source, i, true, executables)?;
            }
            _ => {
                *i += 1;
            }
        }
    }
    Err("unterminated template literal in OpenCode plugin".to_string())
}

fn skip_js_regex_literal(bytes: &[u8], i: &mut usize) -> Result<(), String> {
    debug_assert_eq!(bytes[*i], b'/');
    *i += 1;
    let mut in_class = false;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                *i += 2;
            }
            b'[' => {
                in_class = true;
                *i += 1;
            }
            b']' => {
                in_class = false;
                *i += 1;
            }
            b'/' if !in_class => {
                *i += 1;
                while *i < bytes.len() && is_js_ident_char(bytes[*i]) {
                    *i += 1;
                }
                return Ok(());
            }
            b'\n' | b'\r' => {
                return Err("unterminated regex literal in OpenCode plugin".to_string());
            }
            _ => {
                *i += 1;
            }
        }
    }
    Err("unterminated regex literal in OpenCode plugin".to_string())
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_js_regex_preceding_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "case"
            | "throw"
            | "in"
            | "of"
            | "typeof"
            | "void"
            | "delete"
            | "new"
            | "yield"
            | "await"
            | "else"
            | "do"
    )
}

fn parse_js_string_literal(source: &str, start: usize) -> Result<(String, usize), String> {
    let bytes = source.as_bytes();
    if start >= bytes.len() {
        return Err("unexpected end of file in spawnSync call".to_string());
    }
    let quote = match bytes[start] {
        b'"' => '"',
        b'\'' => '\'',
        _ => {
            return Err("spawnSync executable argument is not a static string literal".to_string())
        }
    };
    let mut out = String::new();
    let mut chars = source[start + 1..].char_indices().peekable();
    while let Some((offset, c)) = chars.next() {
        if c == quote {
            return Ok((out, start + 1 + offset + 1));
        }
        if c == '\n' || c == '\r' {
            return Err("unterminated string literal in spawnSync call".to_string());
        }
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some((_, esc)) = chars.next() else {
            return Err("unterminated escape in spawnSync string literal".to_string());
        };
        match esc {
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000c}'),
            'v' => out.push('\u{000b}'),
            '0' => out.push('\0'),
            '\n' => {}
            '\r' => {
                if matches!(chars.peek(), Some((_, '\n'))) {
                    chars.next();
                }
            }
            'x' => {
                let code = parse_fixed_hex(&mut chars, 2, "\\x")?;
                out.push(char::from(code as u8));
            }
            'u' => {
                if matches!(chars.peek(), Some((_, '{'))) {
                    chars.next();
                    let mut value: u32 = 0;
                    let mut digits = 0;
                    let mut closed = false;
                    for (_, h) in chars.by_ref() {
                        if h == '}' {
                            closed = true;
                            break;
                        }
                        let Some(d) = h.to_digit(16) else {
                            return Err("invalid hex digit in \\u{...} escape in spawnSync string"
                                .to_string());
                        };
                        digits += 1;
                        if digits > 6 {
                            return Err(
                                "overflow in \\u{...} escape in spawnSync string".to_string()
                            );
                        }
                        value = (value << 4) | d;
                    }
                    if !closed || digits == 0 {
                        return Err("malformed \\u{...} escape in spawnSync string".to_string());
                    }
                    let ch = char::from_u32(value).ok_or_else(|| {
                        "invalid Unicode scalar value in \\u{...} escape in spawnSync string"
                            .to_string()
                    })?;
                    out.push(ch);
                } else {
                    let code = parse_fixed_hex(&mut chars, 4, "\\u")?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate: must be followed by \uXXXX low surrogate.
                        let is_low = matches!(chars.next(), Some((_, '\\')))
                            && matches!(chars.next(), Some((_, 'u')));
                        if !is_low {
                            return Err(
                                "unpaired high surrogate in \\u escape in spawnSync string"
                                    .to_string(),
                            );
                        }
                        let low = parse_fixed_hex(&mut chars, 4, "\\u")?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return Err("invalid low surrogate in \\u escape in spawnSync string"
                                .to_string());
                        }
                        let scalar = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                        let ch = char::from_u32(scalar).ok_or_else(|| {
                            "invalid surrogate pair in spawnSync string".to_string()
                        })?;
                        out.push(ch);
                    } else {
                        let ch = char::from_u32(code).ok_or_else(|| {
                            "invalid Unicode escape in spawnSync string".to_string()
                        })?;
                        out.push(ch);
                    }
                }
            }
            other => out.push(other),
        }
    }
    Err("unterminated string literal in spawnSync call".to_string())
}

fn parse_fixed_hex(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    count: usize,
    label: &str,
) -> Result<u32, String> {
    let mut value: u32 = 0;
    for _ in 0..count {
        let Some((_, h)) = chars.next() else {
            return Err(format!("truncated {label} escape in spawnSync string"));
        };
        let Some(d) = h.to_digit(16) else {
            return Err(format!(
                "invalid hex digit in {label} escape in spawnSync string"
            ));
        };
        value = (value << 4) | d;
    }
    Ok(value)
}

fn collect_hook_commands(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                match (key.as_str(), child.as_str()) {
                    ("command", Some(command)) => out.push(command.to_string()),
                    _ => collect_hook_commands(child, out),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_hook_commands(item, out);
            }
        }
        _ => {}
    }
}

/// Split a shell command string into words for the host platform's quoting
/// rules; see [`shell_words_with`].
fn shell_words(command: &str) -> Vec<String> {
    host_shell_words(command, cfg!(windows))
}

/// [`shell_words`] with the platform named. A command that launches a POSIX
/// shell (`bash -lc "\"…\" hook"`) escapes with backslashes on every platform.
fn host_shell_words(command: &str, windows: bool) -> Vec<String> {
    let words = shell_words_with(command, windows);
    if windows && words.first().is_some_and(|word| is_posix_shell(word)) {
        return shell_words_with(command, false);
    }
    words
}

fn is_posix_shell(word: &str) -> bool {
    Path::new(word)
        .file_name()
        .is_some_and(|name| matches!(name.to_str(), Some("sh" | "bash" | "zsh" | "dash" | "ksh")))
}

/// Split a shell command string into words: single quotes are literal, and
/// unquoted `;|&()` and whitespace separate words. With `windows` false,
/// backslashes escape as in a POSIX shell, both inside double quotes and
/// outside quotes. With `windows` true they are literal path separators, as in
/// the `cmd.exe` and PowerShell hook commands written on Windows. A leading
/// PowerShell call-operator form (`& '...'` with `''` apostrophe escaping) is
/// also recognized so doctor and installation checks parse PowerShell hooks
/// cleanly. Expansion is not performed: `$VAR` stays text, which is what lets
/// the caller see it.
fn shell_words_with(command: &str, windows: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut tail = command;
    if let Some(after_amp) = command.trim_start().strip_prefix('&') {
        if let Some(mut rest) = after_amp.trim_start().strip_prefix('\'') {
            let mut value = String::new();
            loop {
                match rest.find('\'') {
                    Some(end) => {
                        value.push_str(&rest[..end]);
                        rest = &rest[end + 1..];
                        if let Some(after_escaped) = rest.strip_prefix('\'') {
                            value.push('\'');
                            rest = after_escaped;
                        } else {
                            break;
                        }
                    }
                    None => {
                        value.push_str(rest);
                        rest = "";
                        break;
                    }
                }
            }
            words.push(value);
            tail = rest;
        }
    }
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = tail.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    current.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' if !windows => {
                            if let Some(next) = chars.next() {
                                if !matches!(next, '"' | '\\' | '$' | '`') {
                                    current.push('\\');
                                }
                                current.push(next);
                            }
                        }
                        other => current.push(other),
                    }
                }
            }
            '\\' if !windows => {
                in_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '`') => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            other => {
                in_word = true;
                current.push(other);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// The file name of `word` names devmap: `devmap`, or `devmap` with an
/// executable extension (`.exe`, `.cmd`, `.bat`, `.ps1`, any case).
fn word_references_devmap(word: &str) -> bool {
    Path::new(word).file_name().is_some_and(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        name == claude::PLUGIN_NAME
            || ["exe", "cmd", "bat", "ps1"]
                .iter()
                .any(|ext| name.strip_prefix("devmap.") == Some(ext))
    })
}

/// A `-c`-family flag cluster: `-c`, `-lc`, `-ic`, `-ec`, …
fn is_command_flag(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) && rest.contains('c')
    })
}

/// The pieces of a word a shell would run separately: split at command
/// substitution and grouping characters, so `\`./devmap\`` and `$(./devmap` show
/// the path they run.
fn word_pieces(word: &str) -> impl Iterator<Item = &str> {
    std::iter::once(word).chain(
        word.split(|c: char| matches!(c, '`' | '(' | ')' | ';' | '|' | '&') || c.is_whitespace())
            .filter(move |piece| !piece.is_empty() && *piece != word),
    )
}

/// Every word an entry can run, with the words of any `sh -c`-family payload
/// expanded recursively (bounded).
fn expand_launch_words(words: &[String], depth: u8) -> Vec<String> {
    let mut out = words.to_vec();
    if depth >= 4 {
        return out;
    }
    for (i, word) in words.iter().enumerate() {
        if !is_posix_shell(word) {
            continue;
        }
        if let Some(flag) = words[i + 1..].iter().position(|w| is_command_flag(w)) {
            if let Some(payload) = words.get(i + 1 + flag + 1) {
                out.extend(expand_launch_words(
                    &shell_words_with(payload, false),
                    depth + 1,
                ));
            }
        }
    }
    out
}

/// The exact edit that fixes a flagged entry. A server registration is
/// rewritten by `devmap integrate`; a hook handler is not, so it is named.
fn remedy(entry: &HostEntry, word: &str) -> String {
    if !entry.hook {
        return format!(
            "rewrite it with `devmap integrate {}` from an installed devmap",
            entry.rewrite
        );
    }
    let canonical = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map(|exe| exe.display().to_string())
        .unwrap_or_else(|_| "the absolute path of an installed devmap".to_string());
    format!(
        "edit {} and replace {word:?} with \"{canonical}\"",
        entry.at
    )
}

/// Existing host entries that run a relative, environment-expanded or
/// in-repository `devmap`, and the documents this check could not read.
///
/// Configs written by earlier binaries resolved `devmap` against the working
/// directory, so a repository file named `devmap` could be the command a host
/// ran in every session. Every word of every entry is judged by
/// [`claude::judge_command_word`], so a launcher (`env`, `sh -c`, `bash -lc`,
/// a command substitution, a `cd … &&` prefix) does not hide it. A document
/// that cannot be parsed, or a word that cannot be judged, is reported as
/// "could not check", never as clean.
pub(crate) fn host_command_defect_warning(cwd: &Path) -> Option<String> {
    let home = user_home_dir();
    // The tree doctor was asked about is the repository: its git top, or itself
    // when it has none; never the home directory.
    let home_canonical = home.as_deref().and_then(|home| home.canonicalize().ok());
    let repo = cwd
        .canonicalize()
        .ok()
        .map(|root| devmap_extract::git_worktree_root(&root).unwrap_or(root))
        .filter(|top| Some(top) != home_canonical.as_ref());
    command_defects(
        &host_devmap_entries(home.as_deref(), cwd),
        home.as_deref(),
        repo.as_deref(),
    )
}

fn command_defects(
    found: &HostEntries,
    home: Option<&Path>,
    repo: Option<&Path>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for entry in &found.entries {
        for word in expand_launch_words(&entry.words, 0) {
            for piece in word_pieces(&word) {
                if !word_references_devmap(piece) {
                    continue;
                }
                match claude::judge_command_word(piece, home, repo) {
                    Ok(verdict) => {
                        if let Some(why) = verdict.defect() {
                            parts.push(format!(
                                "{}: {piece:?} {why}; {}",
                                entry.at,
                                remedy(entry, piece)
                            ));
                        }
                    }
                    Err(error) => {
                        parts.push(format!("could not check {}: {piece:?}: {error}", entry.at))
                    }
                }
            }
        }
    }
    parts.extend(found.unchecked.iter().cloned());
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn resolve_devmap_command_in(command: &str, base_dir: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(command);
    if command.contains('/') || command.contains('\\') {
        let candidate = if path.is_relative() {
            if let Some(base) = base_dir {
                base.join(&path)
            } else {
                path
            }
        } else {
            path
        };
        return candidate.canonicalize().unwrap_or(candidate);
    }
    if let Some(found) = resolve_on_path(command) {
        return found;
    }
    path
}

fn resolve_on_path(command: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in path_binary_candidates(&dir, command, cfg!(windows)) {
            if candidate.is_file() {
                return Some(candidate.canonicalize().unwrap_or(candidate));
            }
        }
    }
    None
}

/// Extract every `(source_label, command)` entry for `server_name` from an MCP
/// config site. For JSON configs (`JsonMcpServers`), inspects both top-level
/// `mcpServers.<server_name>` and per-project `projects.<repo>.mcpServers.<server_name>`
/// (used by `~/.claude.json`).
fn read_server_commands_from_site(
    site: &McpConfigSite,
    server_name: &str,
) -> Vec<(String, String)> {
    let Ok(text) = integrate::read_host_config(&site.path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match site.format {
        McpConfigFormat::JsonMcpServers => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return out;
            };
            let filter = if site.is_claude_global_config() {
                claude::config_scope::ProjectFilter::All
            } else {
                claude::config_scope::ProjectFilter::None
            };
            for scoped in claude::config_scope::server_entries(&value, server_name, filter) {
                if let Some(cmd) = scoped
                    .entry
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                {
                    out.push((scoped.scope.label_for(&site.label), cmd.to_string()));
                }
            }
        }
        McpConfigFormat::JsonBareMap => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(cmd) = value
                    .get(server_name)
                    .and_then(|e| e.get("command"))
                    .and_then(serde_json::Value::as_str)
                {
                    out.push((site.label.clone(), cmd.to_string()));
                }
            }
        }
        McpConfigFormat::TomlMcpServers => {
            if let Ok(table) = text.parse::<toml::Table>() {
                if let Some(cmd) = table
                    .get("mcp_servers")
                    .and_then(|s| s.get(server_name))
                    .and_then(|e| e.get("command"))
                    .and_then(toml::Value::as_str)
                {
                    out.push((site.label.clone(), cmd.to_string()));
                }
            }
        }
        McpConfigFormat::JsonOpenCodeMcp => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(command) = value
                    .get("mcp")
                    .and_then(|s| s.get(server_name))
                    .and_then(|e| e.get("command"))
                {
                    if let Some(cmd) = command
                        .as_str()
                        .or_else(|| command.as_array()?.first()?.as_str())
                    {
                        out.push((site.label.clone(), cmd.to_string()));
                    }
                }
            }
        }
    }
    out
}

struct BinaryIdentity {
    version: Option<String>,
    build_id: Option<String>,
    error: Option<String>,
    status: &'static str,
}

// Diagnostics describe registrations; opening a checkout never authorizes its
// commands to execute. Even PATH entries can point into the repository. Only
// this already-running process supplies an authenticated build identity.
fn inspect_devmap_identity(path: &Path) -> BinaryIdentity {
    let is_current = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .is_ok_and(|exe| exe == path);
    if is_current {
        return BinaryIdentity {
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            build_id: Some(env!("DEVMAP_BUILD_ID").to_string()),
            error: None,
            status: "current_process",
        };
    }
    BinaryIdentity {
        version: None,
        build_id: None,
        error: Some(
            "execution skipped: diagnostics inspect registrations without running them".into(),
        ),
        status: "skipped",
    }
}

/// Map the build script's `DEVMAP_GIT_DIRTY` to the receipt's `dirty` flag and
/// `dirty_state`. Only `"0"` is clean: `"unknown"` (git could not be read in
/// time) and anything unexpected fail closed as possibly dirty.
pub(crate) fn dirty_flag(raw: &str) -> (bool, &'static str) {
    match raw {
        "0" => (false, "clean"),
        "1" => (true, "dirty"),
        _ => (true, "unknown"),
    }
}

pub(crate) fn build_identity_json() -> serde_json::Value {
    let (dirty, dirty_state) = dirty_flag(env!("DEVMAP_GIT_DIRTY"));
    serde_json::json!({
        "id": env!("DEVMAP_BUILD_ID"),
        "git": env!("DEVMAP_GIT_HASH"),
        "dirty": dirty,
        "dirty_state": dirty_state,
        "time": env!("DEVMAP_BUILD_TIME"),
    })
}

pub(crate) fn binaries_skew_warning(binaries: &[serde_json::Value]) -> Option<String> {
    let distinct = |key: &str| -> std::collections::BTreeSet<String> {
        binaries
            .iter()
            .filter_map(|b| {
                b.get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect()
    };
    let versions = distinct("version");
    let build_ids = distinct("build_id");
    let hashes = distinct("sha256");
    // A hash the inventory could not take is not a hash that agreed. Returning
    // plain `None` from a comparison that never ran is how "these binaries
    // match" comes to mean "nobody looked", so the gap travels with the answer
    // in both directions: alone when nothing else disagrees, and appended to
    // the skew report when something does — because the sha256 list it prints
    // is then a subset of the binaries found.
    let unhashed: Vec<String> = binaries
        .iter()
        .filter(|row| {
            row.get("sha256_status").and_then(serde_json::Value::as_str) == Some("unavailable")
        })
        .filter_map(|row| {
            row.get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    if versions.len() <= 1 && build_ids.len() <= 1 && hashes.len() <= 1 {
        if unhashed.is_empty() {
            return None;
        }
        return Some(format!(
            "binary hash comparison incomplete: {} could not be hashed inside the diagnostic's \
             budget; reported versions and build ids agree, but whether these binaries are \
             byte-identical is unverified",
            unhashed.join(", ")
        ));
    }
    let mut warning = format!(
        "multiple devmap binaries on PATH/host configs: versions [{}], build ids [{}], sha256 [{}]; integrate writes the absolute path of the binary that validated the config — re-run integrate after installing",
        versions.into_iter().collect::<Vec<_>>().join(", "),
        build_ids.into_iter().collect::<Vec<_>>().join(", "),
        hashes.into_iter().take(4).collect::<Vec<_>>().join(", ")
    );
    if !unhashed.is_empty() {
        warning.push_str(&format!(
            "; that sha256 list is incomplete — {} could not be hashed inside the diagnostic's \
             budget",
            unhashed.join(", ")
        ));
    }
    Some(warning)
}

pub(crate) fn missing_binary_warning(binaries: &[serde_json::Value]) -> Option<String> {
    let missing: Vec<String> = binaries
        .iter()
        .filter_map(|row| {
            let path = row.get("path")?.as_str()?;
            let missing = match row.get("exists").and_then(serde_json::Value::as_bool) {
                Some(false) => true,
                Some(true) => false,
                None => !Path::new(path).is_file(),
            };
            missing.then(|| path.to_string())
        })
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "host MCP config names a devmap path that is not a file: {}; install the binary or re-run integrate so the config points at a real executable — this is not version skew",
        missing.join("; ")
    ))
}

/// One `devmap_*` provider discovered in a host MCP config document.
struct DetectedProvider {
    server_name: String,
    pinned: bool,
    /// True when the entry launches `waylode-mcp` or `gitpulse-mcp` without
    /// `WAYLODE_MCP_NO_DEVMAP=1` (or legacy `GITPULSE_MCP_NO_DEVMAP=1`), which
    /// embeds the 11 `devmap_*` tools alongside Waylode's own tools.
    embedded: bool,
    /// When the provider came from Claude Code's local-scope
    /// `projects.<key>.mcpServers` map in `~/.claude.json`, carries `<key>` so
    /// inventory labels tag it as `[project: <key>]`.
    project_key: Option<String>,
}

fn is_truthy_env_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn claude_settings_disables_embedded_devmap(config_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(config_dir.join("settings.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    env_disables_embedded_devmap_json(&value)
}

fn env_disables_embedded_devmap_json(entry: &serde_json::Value) -> bool {
    for container in ["env", "environment"] {
        if let Some(map) = entry.get(container).and_then(serde_json::Value::as_object) {
            for key in ["WAYLODE_MCP_NO_DEVMAP", "GITPULSE_MCP_NO_DEVMAP"] {
                if map
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_truthy_env_flag)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn env_disables_embedded_devmap_toml(entry: &toml::Table) -> bool {
    let Some(map) = entry.get("env").and_then(toml::Value::as_table) else {
        return false;
    };
    for key in ["WAYLODE_MCP_NO_DEVMAP", "GITPULSE_MCP_NO_DEVMAP"] {
        if map
            .get(key)
            .and_then(toml::Value::as_str)
            .is_some_and(is_truthy_env_flag)
        {
            return true;
        }
    }
    false
}

fn word_is_embedded_devmap_host(word: &str) -> bool {
    Path::new(word).file_name().is_some_and(|name| {
        let lower = name.to_string_lossy().to_ascii_lowercase();
        let stem = lower
            .strip_suffix(".exe")
            .or_else(|| lower.strip_suffix(".cmd"))
            .or_else(|| lower.strip_suffix(".bat"))
            .or_else(|| lower.strip_suffix(".ps1"))
            .unwrap_or(&lower);
        matches!(stem, "waylode-mcp" | "gitpulse-mcp")
    })
}

fn command_is_embedded_devmap_host(command: &str, args: &[&str]) -> bool {
    word_is_embedded_devmap_host(command)
        || args.iter().any(|arg| word_is_embedded_devmap_host(arg))
}

fn entry_disabled_json(entry: &serde_json::Value, is_opencode: bool) -> bool {
    entry.get("disabled").and_then(serde_json::Value::as_bool) == Some(true)
        || (is_opencode && entry.get("enabled").and_then(serde_json::Value::as_bool) == Some(false))
}

fn detect_json_server_map_providers(
    servers: &serde_json::Map<String, serde_json::Value>,
    site: &McpConfigSite,
    project_key: Option<&str>,
    found: &mut Vec<DetectedProvider>,
) {
    for (name, entry) in servers {
        if entry_disabled_json(entry, false) {
            continue;
        }
        let command = entry.get("command").and_then(serde_json::Value::as_str);
        let args: Vec<&str> = entry
            .get("args")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        if name == claude::MCP_SERVER_NAME && (args.contains(&"mcp") || command.is_some()) {
            found.push(DetectedProvider {
                server_name: name.clone(),
                pinned: integrate::entry_is_pinned(entry),
                embedded: false,
                project_key: project_key.map(str::to_string),
            });
        } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
            && !site.profile_disables_embedded_devmap
            && !env_disables_embedded_devmap_json(entry)
        {
            found.push(DetectedProvider {
                server_name: name.clone(),
                pinned: false,
                embedded: true,
                project_key: project_key.map(str::to_string),
            });
        }
    }
}

fn detect_devmap_providers(site: &McpConfigSite, cwd: &Path) -> Vec<DetectedProvider> {
    let Ok(text) = integrate::read_host_config(&site.path) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    match site.format {
        McpConfigFormat::JsonMcpServers => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            let filter = if site.is_claude_global_config() {
                claude::config_scope::ProjectFilter::Matching(cwd)
            } else {
                claude::config_scope::ProjectFilter::None
            };
            for scoped in claude::config_scope::mcp_server_maps(&value, filter) {
                detect_json_server_map_providers(
                    scoped.servers,
                    site,
                    scoped.scope.project_key(),
                    &mut found,
                );
            }
        }
        McpConfigFormat::JsonBareMap => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            let Some(servers) = value.as_object() else {
                return Vec::new();
            };
            detect_json_server_map_providers(servers, site, None, &mut found);
        }
        McpConfigFormat::TomlMcpServers => {
            let Ok(table) = text.parse::<toml::Table>() else {
                return Vec::new();
            };
            let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) else {
                return Vec::new();
            };
            for (name, entry) in servers {
                let Some(entry_table) = entry.as_table() else {
                    continue;
                };
                if entry_table.get("disabled").and_then(toml::Value::as_bool) == Some(true)
                    || entry_table.get("enabled").and_then(toml::Value::as_bool) == Some(false)
                {
                    continue;
                }
                let command = entry_table.get("command").and_then(toml::Value::as_str);
                let args: Vec<&str> = entry_table
                    .get("args")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(toml::Value::as_str)
                    .collect();
                if name == claude::MCP_SERVER_NAME && (args.contains(&"mcp") || command.is_some()) {
                    let pinned = args.iter().any(|a| *a == "--root" || *a == "--db");
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned,
                        embedded: false,
                        project_key: None,
                    });
                } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
                    && !env_disables_embedded_devmap_toml(entry_table)
                {
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned: false,
                        embedded: true,
                        project_key: None,
                    });
                }
            }
        }
        McpConfigFormat::JsonOpenCodeMcp => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            let Some(servers) = value.get("mcp").and_then(serde_json::Value::as_object) else {
                return Vec::new();
            };
            for (name, entry) in servers {
                if entry_disabled_json(entry, true) {
                    continue;
                }
                let (command, args): (Option<&str>, Vec<&str>) = match entry.get("command") {
                    Some(serde_json::Value::Array(items)) => {
                        let strs: Vec<&str> =
                            items.iter().filter_map(serde_json::Value::as_str).collect();
                        (strs.first().copied(), strs.into_iter().skip(1).collect())
                    }
                    Some(serde_json::Value::String(cmd)) => (
                        Some(cmd.as_str()),
                        entry
                            .get("args")
                            .and_then(serde_json::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(serde_json::Value::as_str)
                            .collect(),
                    ),
                    _ => (None, Vec::new()),
                };
                if name == claude::MCP_SERVER_NAME && (args.contains(&"mcp") || command.is_some()) {
                    let pinned = args.iter().any(|a| *a == "--root" || *a == "--db");
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned,
                        embedded: false,
                        project_key: None,
                    });
                } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
                    && !site.profile_disables_embedded_devmap
                    && !env_disables_embedded_devmap_json(entry)
                {
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned: false,
                        embedded: true,
                        project_key: None,
                    });
                }
            }
        }
    }
    found
}

/// Registrations of `devmap mcp` (and embedded `devmap_*` providers inside
/// `waylode-mcp`/`gitpulse-mcp`) across every inspected host and profile.
///
/// `global` and `pinned` hold what a host loads, each row naming that host;
/// `not_loaded` holds documents that name the server but that no host loads as
/// they stand (a plugin bundle source, a disabled plugin, a project server
/// rejected by `disabledMcpjsonServers`).
pub(crate) fn mcp_registration_inventory(root: &Path) -> serde_json::Value {
    let home = user_home_dir();
    mcp_registration_inventory_for(home.as_deref(), root)
}

fn mcp_registration_inventory_for(home: Option<&Path>, cwd: &Path) -> serde_json::Value {
    let sites = host_mcp_config_sites(home, cwd);
    mcp_registration_inventory_of(&sites, home, cwd)
}

fn mcp_registration_inventory_of(
    sites: &[McpConfigSite],
    home: Option<&Path>,
    cwd: &Path,
) -> serde_json::Value {
    let mut global = Vec::new();
    let mut pinned = Vec::new();
    let mut not_loaded = Vec::new();
    for site in sites {
        if !site.path.is_file() {
            continue;
        }
        for provider in detect_devmap_providers(site, cwd) {
            let rejected = site.claude_project_mcp
                && claude::claude_project_server_rejected(home, cwd, &provider.server_name);
            let effective_host = if rejected { None } else { site.host.as_ref() };
            let mut label = if rejected {
                format!("{} (rejected by disabledMcpjsonServers)", site.label)
            } else if let Some(project_key) = &provider.project_key {
                claude::config_scope::McpScope::Project(project_key.clone()).label_for(&site.label)
            } else {
                site.label.clone()
            };
            if provider.embedded {
                label = format!("{label} [{} embeds devmap_*]", provider.server_name);
            }
            let row = serde_json::json!({
                "label": label,
                "path": site.path.display().to_string(),
                "host": effective_host.map(McpHost::as_str),
                "plugin": site.plugin,
                "server": provider.server_name,
                "embedded": provider.embedded,
            });
            if effective_host.is_none() {
                not_loaded.push(row);
            } else if provider.pinned {
                pinned.push(row);
            } else {
                global.push(row);
            }
        }
    }
    serde_json::json!({ "global": global, "pinned": pinned, "not_loaded": not_loaded })
}

pub(crate) fn duplicate_mcp_registration_warning(root: &Path) -> Option<String> {
    duplicate_registration_message(&mcp_registration_inventory(root))
}

/// A duplicate is one host/profile loading `devmap_*` tools more than once — a
/// `~/.claude.json` or project `.mcp.json` entry beside an enabled plugin's
/// `.mcp.json`, two global/plugin entries in Antigravity/Cursor/Codex/OpenCode,
/// or a standalone `devmap` beside an embedded `waylode-mcp`/`gitpulse-mcp`
/// server without `WAYLODE_MCP_NO_DEVMAP=1`. One registration per host/profile
/// across several hosts is the intended shape and says nothing.
///
/// Pinned (`--root`/`--db`) entries count beside an enabled plugin or embedded
/// provider, because neither collapses with a standalone `devmap` entry.
pub(crate) fn duplicate_registration_message(inventory: &serde_json::Value) -> Option<String> {
    let rows = |key: &str| {
        inventory
            .get(key)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let host_of = |row: &serde_json::Value| {
        row.get("host")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let global = rows("global");
    let plugin_or_embedded_hosts: std::collections::BTreeSet<String> = global
        .iter()
        .filter(|row| {
            row.get("plugin").and_then(serde_json::Value::as_bool) == Some(true)
                || row.get("embedded").and_then(serde_json::Value::as_bool) == Some(true)
        })
        .filter_map(host_of)
        .collect();
    let (counted_pinned, other_pinned): (Vec<_>, Vec<_>) = rows("pinned")
        .into_iter()
        .partition(|row| host_of(row).is_some_and(|host| plugin_or_embedded_hosts.contains(&host)));
    // Each entry is (server_key, shown, embedded). Claude Code "connects to it
    // once, using the definition from the highest-precedence source" when its
    // own scopes name the same server, so `~/.claude.json` and a project
    // `.mcp.json` naming `devmap` are one server between them; a plugin server
    // or a differently-named embedded server stands apart.
    let mut by_host: std::collections::BTreeMap<String, Vec<(String, String, bool)>> =
        Default::default();
    for row in global.iter().chain(&counted_pinned) {
        let (Some(host), Some(label), Some(path)) = (
            host_of(row),
            row.get("label").and_then(serde_json::Value::as_str),
            row.get("path").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let plugin = row.get("plugin").and_then(serde_json::Value::as_bool) == Some(true);
        let embedded = row.get("embedded").and_then(serde_json::Value::as_bool) == Some(true);
        let server_name = row
            .get("server")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(claude::MCP_SERVER_NAME);
        let server = if host.starts_with("claude-code") && !plugin {
            format!("claude-code scopes:{server_name}")
        } else {
            format!("{path}#{server_name}")
        };
        by_host
            .entry(host)
            .or_default()
            .push((server, format!("{label} ({path})"), embedded));
    }
    let mut any_embedded = false;
    let duplicated: Vec<String> = by_host
        .into_iter()
        .filter(|(_, entries)| {
            entries
                .iter()
                .map(|(server, _, _)| server)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                > 1
        })
        .map(|(host, entries)| {
            if entries.iter().any(|(_, _, embedded)| *embedded) {
                any_embedded = true;
            }
            let shown: Vec<String> = entries.into_iter().map(|(_, shown, _)| shown).collect();
            format!("{host} loads {}", shown.join("; "))
        })
        .collect();
    if duplicated.is_empty() {
        return None;
    }
    let mut message = format!(
        "`devmap mcp` is registered more than once for one host: {}. Each registration is its \
         own server for that host; keep one. Registrations in different hosts are not \
         duplicates, and neither replaces passing repo_path",
        duplicated.join(" | ")
    );
    if any_embedded {
        message.push_str(
            ". Embedded devmap_* tools from waylode-mcp / gitpulse-mcp count as a second \
             provider beside standalone devmap; set WAYLODE_MCP_NO_DEVMAP=1 on the embedded \
             server or keep only one registration",
        );
    }
    if !counted_pinned.is_empty() {
        message.push_str(
            ". A pinned (--root/--db) entry beside an enabled plugin or embedded provider is \
             counted: hosts do not collapse separate server registrations; run `devmap integrate \
             claude --retire-duplicates` (or `devcouncil integrate claude --apply \
             --retire-duplicates`) to retire self-owned Claude project duplicates",
        );
    }
    if !other_pinned.is_empty() {
        let pinned_list = other_pinned
            .iter()
            .filter_map(|row| row.get("path")?.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        message.push_str(&format!(
            ". Pinned (--root/--db) registrations are listed separately and are not duplicates: \
             {pinned_list}"
        ));
    }
    Some(message)
}

fn stray_state_dir_without_store(dir: &Path, is_home_devcouncil: bool) -> bool {
    if !dir.is_dir() || dir.join("codeintel").join("devmap.sqlite").is_file() {
        return false;
    }
    if is_home_devcouncil {
        // `$HOME/.devcouncil` may legitimately hold non-codeintel DevCouncil
        // files (config, task store, logs, caches). Only flag it as stray when
        // it is empty or contains nothing outside `codeintel/`.
        if let Ok(entries) = std::fs::read_dir(dir) {
            if entries
                .flatten()
                .any(|entry| entry.file_name().as_os_str() != "codeintel")
            {
                return false;
            }
        }
    }
    true
}

pub(crate) fn stray_state_warning() -> Option<String> {
    let mut hits = Vec::new();
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(home) = user_home_dir() {
        candidates.push((home.join(".devcouncil"), true));
        candidates.push((home.join(".devmap"), false));
    }
    for base in ["/tmp", "/private/tmp"] {
        candidates.push((PathBuf::from(base).join(".devcouncil"), false));
        candidates.push((PathBuf::from(base).join(".devmap"), false));
    }
    if let Ok(tmpdir) = std::env::var("TMPDIR") {
        if !tmpdir.is_empty() {
            let base = PathBuf::from(tmpdir);
            candidates.push((base.join(".devcouncil"), false));
            candidates.push((base.join(".devmap"), false));
        }
    }
    for (dir, is_home_devcouncil) in candidates {
        if stray_state_dir_without_store(&dir, is_home_devcouncil) {
            hits.push(dir.display().to_string());
        }
    }
    if hits.is_empty() {
        return None;
    }
    Some(format!(
        "state directory exists without a store: {} — leftover from an unresolved MCP session \
         log or a refused index; safe to delete after confirming it is not a repository",
        hits.join(", ")
    ))
}

/// Problems with the plugin Claude Code actually loads, each repaired by
/// regenerating and reinstalling the bundle. SessionStart injects this, so it
/// must never carry anything that remedy does not fix — see
/// [`plugin_cleanup_note`] and [`codex_trust_warning`] for what it deliberately
/// leaves out.
pub(crate) fn plugin_warning() -> Option<String> {
    let home = user_home_dir()?;
    let issues = plugin_health(&home).issues;
    (!issues.is_empty()).then(|| issues.join("; "))
}

/// Stale Codex `hooks.trust` records in `~/.codex/config.toml` that point to a
/// missing `hooks.json`. Kept separate from [`plugin_warning`] because
/// regenerating the Claude plugin bundle does not repair Codex configuration.
pub(crate) fn codex_trust_warning() -> Option<String> {
    let home = user_home_dir()?;
    let issues = codex_trust_issues(&home);
    (!issues.is_empty()).then(|| issues.join("; "))
}

/// The active Claude Code profile registers the Dev Map MCP server (via
/// `~/.claude.json`, an active `<cwd>/.mcp.json`, or an enabled Dev Map
/// plugin's `.mcp.json`) but is missing required Dev Map lifecycle hooks.
///
/// A seat profile pinned with `CLAUDE_CONFIG_DIR` has its own `.claude.json`
/// and `settings.json`; the MCP queries still land in the store, but no
/// SessionStart/UserPromptSubmit/SessionEnd hook runs, so sessions never get
/// context injection, nudges, or end with a report. Each hook counts when the
/// profile's `settings.json` or the project's `.claude/settings*.json` names
/// `devmap` under that event, or when the enabled Dev Map plugin's
/// `hooks/hooks.json` has an entry for it. A document that exists but cannot
/// be read is reported as unchecked, never as clean.
pub(crate) fn profile_hooks_warning(cwd: &Path) -> Option<String> {
    let home = user_home_dir()?;
    let config_dir = claude::claude_config_dir(&home);
    let global = claude::claude_global_config(&home);
    let install = claude::claude_plugin_install(&home);
    let read_json = |path: &Path| -> Result<Option<serde_json::Value>, String> {
        match integrate::read_host_config(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| format!("{} is not JSON: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    };
    let has_devmap = |servers: Option<&serde_json::Value>| {
        servers
            .and_then(|servers| servers.get(claude::MCP_SERVER_NAME))
            .is_some()
    };
    let registers_global = |config: &serde_json::Value| {
        !claude::config_scope::server_entries(
            config,
            claude::MCP_SERVER_NAME,
            claude::config_scope::ProjectFilter::Matching(cwd),
        )
        .is_empty()
    };
    let unchecked_registration = |error: String| {
        format!(
            "cannot tell whether this Claude Code profile registers the Dev Map MCP server \
             ({error}); its hooks are unchecked"
        )
    };
    let mut registration_path = match read_json(&global) {
        Ok(Some(config)) if registers_global(&config) => Some(global),
        Ok(_) => None,
        Err(error) => return Some(unchecked_registration(error)),
    };
    if registration_path.is_none() {
        let project_mcp = cwd.join(".mcp.json");
        match read_json(&project_mcp) {
            Ok(Some(config))
                if has_devmap(config.get("mcpServers"))
                    && !claude::claude_project_server_rejected(
                        Some(&home),
                        cwd,
                        claude::MCP_SERVER_NAME,
                    ) =>
            {
                registration_path = Some(project_mcp);
            }
            Ok(_) => {}
            Err(error) => return Some(unchecked_registration(error)),
        }
    }
    if registration_path.is_none() && install.enabled == Some(true) {
        for plugin in &install.loaded {
            let plugin_mcp = plugin.dir.join(".mcp.json");
            match read_json(&plugin_mcp) {
                Ok(Some(config)) if has_devmap(config.get("mcpServers")) => {
                    registration_path = Some(plugin_mcp);
                    break;
                }
                Ok(_) => {}
                Err(error) => return Some(unchecked_registration(error)),
            }
        }
    }
    let registration_path = registration_path?;
    // Check all three lifecycle hooks that drive DevMap adoption and telemetry:
    // SessionStart (context injection), UserPromptSubmit (no-query nudge), and
    // SessionEnd (session report generation). Hooks may be split across profile
    // settings, project settings, and an enabled Dev Map plugin.
    const REQUIRED_HOOKS: [&str; 3] = ["SessionStart", "UserPromptSubmit", "SessionEnd"];
    let mut found = [false; 3];
    let project_settings = cwd.join(".claude");
    let settings = [
        config_dir.join("settings.json"),
        project_settings.join("settings.json"),
        project_settings.join("settings.local.json"),
    ];
    for path in &settings {
        match read_json(path) {
            Ok(Some(config)) => {
                if let Some(hooks) = config.get("hooks") {
                    for (idx, hook_name) in REQUIRED_HOOKS.iter().enumerate() {
                        if !found[idx]
                            && hooks
                                .get(*hook_name)
                                .is_some_and(|entry| entry.to_string().contains("devmap"))
                        {
                            found[idx] = true;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                return Some(format!(
                    "cannot read {error}; whether this Claude Code profile loads the Dev Map \
                     hooks is unchecked"
                ))
            }
        }
    }
    if found.iter().all(|&ok| ok) {
        return None;
    }
    if install.enabled == Some(true) {
        for plugin in &install.loaded {
            let hooks_path = plugin.dir.join("hooks").join("hooks.json");
            match read_json(&hooks_path) {
                Ok(Some(config)) => {
                    if let Some(hooks) = config.get("hooks") {
                        for (idx, hook_name) in REQUIRED_HOOKS.iter().enumerate() {
                            if !found[idx] && hooks.get(*hook_name).is_some() {
                                found[idx] = true;
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    return Some(format!(
                        "cannot read {error}; whether this Claude Code profile loads the Dev Map \
                         hooks is unchecked"
                    ))
                }
            }
        }
    }
    let missing: Vec<&str> = REQUIRED_HOOKS
        .iter()
        .enumerate()
        .filter_map(|(idx, hook_name)| (!found[idx]).then_some(*hook_name))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let missing_list = missing.join(", ");
    Some(format!(
        "the Claude Code profile at {} registers the Dev Map MCP server ({}) but is missing \
         Dev Map {missing_list} hook(s): no `devmap` entry for {missing_list} in its \
         settings.json, the project's .claude/settings*.json, or an enabled Dev Map plugin's \
         hooks.json. Enable the Dev Map plugin in this profile, or add the `devmap hook <event>` \
         entries to its settings.json",
        config_dir.display(),
        registration_path.display()
    ))
}

/// Whether a DevMap `UserPromptSubmit` hook is configured for `cwd` in the
/// active Claude profile, project `.claude/settings*.json`, an enabled Claude
/// DevMap plugin, or a project `.codex-plugin/hooks/hooks.json`. Read-only.
pub(crate) fn user_prompt_submit_configured(cwd: &Path) -> bool {
    let project_settings = cwd.join(".claude");
    let mut settings_docs = vec![
        project_settings.join("settings.json"),
        project_settings.join("settings.local.json"),
        cwd.join(".codex-plugin").join("hooks").join("hooks.json"),
    ];
    let mut plugin_docs = Vec::new();
    if let Some(home) = user_home_dir() {
        let config_dir = claude::claude_config_dir(&home);
        settings_docs.push(config_dir.join("settings.json"));
        let install = claude::claude_plugin_install(&home);
        if install.enabled == Some(true) {
            for plugin in &install.loaded {
                plugin_docs.push(plugin.dir.join("hooks").join("hooks.json"));
            }
        }
    }
    user_prompt_submit_configured_in(&settings_docs, &plugin_docs)
}

/// [`user_prompt_submit_configured`] over explicit settings and plugin hook
/// documents.
pub(crate) fn user_prompt_submit_configured_in(
    settings_docs: &[PathBuf],
    plugin_docs: &[PathBuf],
) -> bool {
    let read_hooks = |path: &Path| -> Option<serde_json::Value> {
        let text = integrate::read_host_config(path).ok()?;
        let config: serde_json::Value = serde_json::from_str(&text).ok()?;
        config.get("hooks").cloned()
    };
    for path in settings_docs {
        if let Some(hooks) = read_hooks(path) {
            if hooks
                .get("UserPromptSubmit")
                .is_some_and(|entry| entry.to_string().contains("devmap"))
            {
                return true;
            }
        }
    }
    for path in plugin_docs {
        if let Some(hooks) = read_hooks(path) {
            if hooks.get("UserPromptSubmit").is_some() {
                return true;
            }
        }
    }
    false
}

/// Dev Map's PostToolUse hook is installed with a matcher older than the one
/// this binary writes.
///
/// A matcher without `Bash` still refreshes the index after an Edit-tool write
/// and misses every git operation, in-place edit and formatter run through the
/// shell. That is outdated, not broken, so it is a warning that names the fix.
/// Looks where Claude Code would: the active profile's settings.json, the
/// project's `.claude/settings*.json`, and an enabled plugin's hooks.json.
pub(crate) fn post_tool_use_matcher_warning(cwd: &Path) -> Option<String> {
    let home = user_home_dir()?;
    let config_dir = claude::claude_config_dir(&home);
    let project_settings = cwd.join(".claude");
    let mut documents = vec![
        config_dir.join("settings.json"),
        project_settings.join("settings.json"),
        project_settings.join("settings.local.json"),
    ];
    let install = claude::claude_plugin_install(&home);
    if install.enabled == Some(true) {
        for plugin in &install.loaded {
            documents.push(plugin.dir.join("hooks").join("hooks.json"));
        }
    }
    outdated_post_tool_use_matcher(&documents)
}

/// [`post_tool_use_matcher_warning`] over an explicit list of documents.
///
/// A document that exists and cannot be read is reported as unchecked when
/// nothing outdated was found, never as current: a check that could not run must
/// not read as one that passed. A matcher that matches every tool (`""`, `*`) or
/// names `Bash` is current; a regular-expression matcher cannot be checked
/// statically, so it is reported as unchecked, not as current.
fn outdated_post_tool_use_matcher(documents: &[PathBuf]) -> Option<String> {
    let mut outdated = Vec::new();
    let mut unchecked = Vec::new();
    for path in documents {
        let text = match crate::integrate::read_host_config(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                unchecked.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
            unchecked.push(format!("{} is not JSON", path.display()));
            continue;
        };
        let Some(groups) = document
            .pointer("/hooks/PostToolUse")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for group in groups {
            let runs_ours = group
                .get("hooks")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|handlers| handlers.iter().any(is_devmap_post_tool_use_handler));
            if !runs_ours {
                continue;
            }
            let matcher = group
                .get("matcher")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let covers_shell = match claude::classify_matcher("PostToolUse", matcher) {
                claude::MatcherKind::All => true,
                // Claude Code reads it as a regular expression; whether that
                // matches Bash is not decidable here, and an unknown must not
                // read as current.
                claude::MatcherKind::Regex => {
                    unchecked.push(format!(
                        "{} (matcher {matcher:?} is a regular expression)",
                        path.display()
                    ));
                    continue;
                }
                claude::MatcherKind::Exact(tools) => tools.iter().any(|tool| tool == "Bash"),
            };
            if !covers_shell {
                outdated.push(format!("{} (matcher {matcher:?})", path.display()));
            }
        }
    }
    if !outdated.is_empty() {
        return Some(format!(
            "Dev Map's PostToolUse hook is outdated in {}: its matcher does not include Bash, so \
             git operations, in-place edits and formatters run through the shell do not refresh \
             the index until the next Edit-tool write or session start. Reinstall the Dev Map \
             plugin or re-run `devmap integrate` to get {:?}",
            outdated.join(", "),
            claude::WRITE_TOOL_MATCHER
        ));
    }
    (!unchecked.is_empty()).then(|| {
        format!(
            "cannot check {}; whether Dev Map's PostToolUse matcher covers shell calls is unchecked",
            unchecked.join(", ")
        )
    })
}

/// A hook handler that runs `devmap hook post-tool-use`, as a shell-form
/// `command` or as `command` plus `args`, wherever the `devmap` binary lives.
fn is_devmap_post_tool_use_handler(handler: &serde_json::Value) -> bool {
    let Some(command) = handler.get("command").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let args = handler
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let line = format!("{command} {args}");
    // Both words: another tool's own `hook post-tool-use` (the DevCouncil CLI has
    // one) is not Dev Map's and says nothing about Dev Map's matcher.
    line.contains("devmap") && line.contains("hook post-tool-use")
}

/// Cache directories from earlier installs that Claude Code no longer loads.
///
/// Kept out of [`plugin_warning`] on purpose. Checking every directory under
/// the cache made a leftover `0.2.3` beside an active `0.2.4` read as "installed
/// plugin version 0.2.3 does not match binary 0.2.4" in every session brief,
/// with a remedy (reinstall) that leaves the leftover where it is. Diagnostics
/// still name them, as housekeeping rather than as a fault.
pub(crate) fn plugin_cleanup_note() -> Option<String> {
    let home = user_home_dir()?;
    let cleanup = plugin_health(&home).cleanup;
    (!cleanup.is_empty()).then(|| cleanup.join("; "))
}

struct PluginHealth {
    issues: Vec<String>,
    cleanup: Vec<String>,
}

/// Compare embedded plugin skills and binary assets in `plugin_dir` against the
/// digests embedded in this binary. Returns relative paths of missing or
/// differing files.
pub(crate) fn plugin_content_digest_drift(plugin_dir: &Path) -> Vec<String> {
    let mut drifted = Vec::new();
    let skills_root = plugin_dir.join("skills");
    if skills_root.is_dir() {
        for (name, body) in claude::PLUGIN_SKILLS {
            let mut expected = (*body).to_string();
            if !expected.ends_with('\n') {
                expected.push('\n');
            }
            let expected_hash = sha256::sha256_hex(expected.as_bytes());
            let rel = format!("skills/{name}/SKILL.md");
            let path = plugin_dir.join(&rel);
            match std::fs::read(&path) {
                Ok(actual) if sha256::sha256_hex(&actual) == expected_hash => {}
                Ok(_) => drifted.push(rel),
                Err(_) => drifted.push(format!("{rel} (missing)")),
            }
        }
    }
    let plugin_prefix = Path::new(claude::PLUGIN_NAME);
    for (rel_with_prefix, expected_bytes) in claude::plugin_binary_assets() {
        let Ok(rel) = rel_with_prefix.strip_prefix(plugin_prefix) else {
            continue;
        };
        let path = plugin_dir.join(rel);
        if !path.is_file() {
            continue;
        }
        let expected_hash = sha256::sha256_hex(expected_bytes);
        match std::fs::read(&path) {
            Ok(actual) if sha256::sha256_hex(&actual) == expected_hash => {}
            _ => drifted.push(rel.display().to_string()),
        }
    }
    drifted
}

fn plugin_health(home: &Path) -> PluginHealth {
    let mut issues = Vec::new();
    let mut cleanup = Vec::new();
    let binary_version = env!("CARGO_PKG_VERSION");
    let mut checked_dirs = std::collections::BTreeSet::new();

    for profile in claude::claude_profiles(home) {
        let prefix = if profile.is_active {
            String::new()
        } else {
            format!("[{}] ", profile.host_label)
        };
        let install = claude::claude_plugin_install_in(&profile.config_dir);
        if let Some(error) = &install.record_error {
            issues.push(format!(
                "{prefix}cannot tell which Dev Map plugin version Claude Code loads ({error}); \
                 the installed version is unchecked"
            ));
        }
        if install.enabled != Some(false) {
            if let Some(error) = &install.load_error {
                issues.push(format!(
                    "{prefix}cannot tell whether Claude Code loads the Dev Map plugin in place from \
                     its marketplace ({error}); only the install record's copy is checked, and it \
                     may not be the one sessions load"
                ));
            }
        }
        if !install.leftovers.is_empty() {
            let names = install
                .leftovers
                .iter()
                .filter_map(|dir| dir.file_name()?.to_str())
                .collect::<Vec<_>>()
                .join(", ");
            let active = if install.loaded.is_empty() {
                "no install record names any version".to_string()
            } else {
                format!(
                    "the active install is {}",
                    install
                        .loaded
                        .iter()
                        .map(|plugin| plugin.dir.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            cleanup.push(format!(
                "{prefix}leftover Dev Map plugin cache version(s) {names} under {}: Claude Code \
                 does not load them ({active}); safe to delete",
                install.cache.display()
            ));
        }
        // A third state, neither loaded nor a leftover: the record still names a
        // cache copy, but the plugin loads in place. Not deletable — the record
        // names it — and not checked, because no session reads it.
        if install
            .loaded
            .iter()
            .any(|plugin| plugin.origin == claude::LoadOrigin::InPlace)
            && !install.recorded.is_empty()
        {
            cleanup.push(format!(
                "{prefix}installed_plugins.json names {}, but the {} marketplace is a local \
                 directory, so sessions load the plugin in place from {}; the cache copy is not \
                 checked",
                install
                    .recorded
                    .iter()
                    .map(|dir| dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                claude::MARKETPLACE_NAME,
                install
                    .loaded
                    .iter()
                    .map(|plugin| plugin.dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if install.enabled != Some(false) {
            for plugin in &install.loaded {
                let dir = &plugin.dir;
                let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
                if !checked_dirs.insert(canonical) {
                    continue;
                }
                if !dir.is_dir() {
                    let named_by = match plugin.origin {
                        claude::LoadOrigin::InstallRecord => {
                            "installed_plugins.json names this install"
                        }
                        claude::LoadOrigin::InPlace => {
                            "the local marketplace loads the plugin in place from here"
                        }
                    };
                    issues.push(format!(
                        "{prefix}{}: {named_by}, and it does not exist",
                        dir.display()
                    ));
                    continue;
                }
                let hooks = dir.join("hooks").join("hooks.json");
                let mcp = dir.join(".mcp.json");
                if !hooks.is_file() || !mcp.is_file() {
                    issues.push(format!(
                        "{prefix}{}: installed plugin dir is missing hooks/hooks.json or .mcp.json at \
                         root (malformed layout)",
                        dir.display()
                    ));
                    continue;
                }
                match plugin.version.as_deref() {
                    Some(version) if version == binary_version => {
                        let drifted = plugin_content_digest_drift(dir);
                        if !drifted.is_empty() {
                            issues.push(format!(
                                "{prefix}{}: installed plugin content digest differs from binary \
                                 {binary_version} ({} drifted file(s): {}); regenerate with \
                                 `devmap claude plugin`",
                                dir.display(),
                                drifted.len(),
                                drifted.join(", ")
                            ));
                        }
                    }
                    Some(version) => issues.push(format!(
                        "{prefix}{}: installed plugin version {version} does not match binary \
                         {binary_version}",
                        dir.display()
                    )),
                    None => issues.push(format!(
                        "{prefix}{}: no version could be read for the loaded plugin (`version` in \
                         .claude-plugin/plugin.json for an in-place copy, the directory name for a \
                         cached one); its version is unchecked",
                        dir.display()
                    )),
                }
                if let Ok(text) = integrate::read_host_config(&hooks) {
                    if text.contains("\"args\"") || text.contains("\"async\"") {
                        issues.push(format!(
                            "{prefix}{}: hooks still use args/async; regenerate with `devmap claude \
                             plugin` (shell-form required for Cursor/Codex)",
                            hooks.display()
                        ));
                    }
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(groups) = value
                            .pointer("/hooks/SessionEnd")
                            .and_then(|v| v.as_array())
                        {
                            for group in groups {
                                if let Some(handlers) =
                                    group.get("hooks").and_then(|v| v.as_array())
                                {
                                    for handler in handlers {
                                        if let Some(timeout) = handler
                                            .get("timeout")
                                            .and_then(serde_json::Value::as_f64)
                                        {
                                            if timeout
                                                > f64::from(claude::SESSION_END_MAX_TIMEOUT_SECS)
                                            {
                                                issues.push(format!(
                                                    "{prefix}{}: SessionEnd timeout {timeout} exceeds \
                                                     host budget (max {})",
                                                    hooks.display(),
                                                    claude::SESSION_END_MAX_TIMEOUT_SECS
                                                ));
                                            }
                                        }
                                        if let Some(command) = handler
                                            .get("command")
                                            .and_then(serde_json::Value::as_str)
                                        {
                                            if let Some(why) = claude::command_word_defect(command)
                                            {
                                                issues.push(format!(
                                                    "{prefix}{}: hook command {:?} starts with an \
                                                     executable that {why}; use an absolute \
                                                     shell-form path",
                                                    hooks.display(),
                                                    command.trim()
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    PluginHealth { issues, cleanup }
}

fn codex_trust_issues(home: &Path) -> Vec<String> {
    let mut issues = Vec::new();
    // Codex trust records naming a missing hooks.json.
    let codex_config = home.join(".codex").join("config.toml");
    if let Ok(text) = integrate::read_host_config(&codex_config) {
        if let Ok(table) = text.parse::<toml::Table>() {
            if let Some(trust) = table.get("hooks").and_then(|v| v.get("trust")) {
                if let Some(map) = trust.as_table() {
                    for (key, _) in map {
                        let path = PathBuf::from(key);
                        if key.contains("hooks.json") && !path.is_file() {
                            issues.push(format!(
                                "Codex hooks.trust names missing {}: stale trust record",
                                path.display()
                            ));
                        }
                    }
                }
            }
        }
    }
    issues
}

pub(crate) fn stale_server_warning(root: &Path) -> Option<String> {
    crate::process_inspect::stale_server_warning(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Instant;

    #[test]
    fn path_binary_candidates_matches_devmap_exe_on_windows() {
        let dir = Path::new("/tools/bin");
        let win = path_binary_candidates(dir, "devmap", true);
        assert_eq!(win, vec![dir.join("devmap.exe"), dir.join("devmap")]);
        let already_exe = path_binary_candidates(dir, "devmap.exe", true);
        assert_eq!(already_exe, vec![dir.join("devmap.exe")]);
        let unix = path_binary_candidates(dir, "devmap", false);
        assert_eq!(unix, vec![dir.join("devmap")]);
    }

    #[test]
    fn user_home_falls_back_to_userprofile_when_home_unset_or_empty() {
        use std::ffi::OsStr;
        assert_eq!(
            resolve_home_from_vars(
                Some(OsStr::new("/home/alice")),
                Some(OsStr::new("C:\\Users\\alice"))
            ),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(
            resolve_home_from_vars(None, Some(OsStr::new("C:\\Users\\alice"))),
            Some(PathBuf::from("C:\\Users\\alice"))
        );
        assert_eq!(
            resolve_home_from_vars(Some(OsStr::new("")), Some(OsStr::new("C:\\Users\\alice"))),
            Some(PathBuf::from("C:\\Users\\alice"))
        );
        assert_eq!(resolve_home_from_vars(None, None), None);
        assert_eq!(
            resolve_home_from_vars(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn reads_claude_json_per_project_mcp_servers() {
        let base =
            std::env::temp_dir().join(format!("devmap-claude-projects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let cfg = base.join(".claude.json");
        std::fs::write(
            &cfg,
            r#"{
                "mcpServers": {
                    "devmap": { "command": "/opt/global/devmap", "args": ["mcp"] }
                },
                "projects": {
                    "/work/repo-a": {
                        "mcpServers": {
                            "devmap": { "command": "/opt/repo-a/devmap", "args": ["mcp"] },
                            "devcouncil": { "command": "/opt/repo-a/devcouncil", "args": ["mcp"] }
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let site = McpConfigSite {
            label: "~/.claude.json".to_string(),
            path: cfg,
            format: McpConfigFormat::JsonMcpServers,
            host: Some(McpHost::ClaudeCode("claude-code".to_string())),
            plugin: false,
            claude_project_mcp: false,
            profile_disables_embedded_devmap: false,
            project_scoped: false,
        };

        let devmap_cmds = read_server_commands_from_site(&site, "devmap");
        assert_eq!(
            devmap_cmds,
            vec![
                (
                    "~/.claude.json".to_string(),
                    "/opt/global/devmap".to_string()
                ),
                (
                    "~/.claude.json [project: /work/repo-a]".to_string(),
                    "/opt/repo-a/devmap".to_string()
                ),
            ]
        );
        let devcouncil_cmds = read_server_commands_from_site(&site, "devcouncil");
        assert_eq!(
            devcouncil_cmds,
            vec![(
                "~/.claude.json [project: /work/repo-a]".to_string(),
                "/opt/repo-a/devcouncil".to_string()
            )]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn binary_skew_warning_fires_on_build_id_mismatch_with_equal_versions() {
        let binaries = vec![
            serde_json::json!({
                "path": "/tmp/a/devmap",
                "version": "0.1.1",
                "build_id": "aaa111",
                "sha256": "aa".repeat(32),
            }),
            serde_json::json!({
                "path": "/tmp/b/devmap",
                "version": "0.1.1",
                "build_id": "bbb222",
                "sha256": "aa".repeat(32),
            }),
        ];
        let warning = binaries_skew_warning(&binaries)
            .expect("equal version strings with different build ids are skew");
        assert!(
            warning.contains("build") || warning.contains("aaa111") || warning.contains("bbb222"),
            "{warning}"
        );
    }

    /// A check that could not run must never report the same result as a check
    /// that ran and passed. Two binaries whose versions and build ids agree but
    /// whose bytes were never compared are *unverified*, not *identical*.
    #[test]
    fn a_hash_that_could_not_be_taken_is_not_reported_as_agreement() {
        let binaries = vec![
            serde_json::json!({
                "path": "/tmp/a/devmap",
                "version": "0.2.1",
                "build_id": "aaa111",
                "sha256": "aa".repeat(32),
                "sha256_status": "hashed",
            }),
            serde_json::json!({
                "path": "/tmp/b/devmap",
                "version": "0.2.1",
                "build_id": "aaa111",
                "sha256": serde_json::Value::Null,
                "sha256_status": "unavailable",
                "sha256_error": "not hashed: exceeded the 3s shared budget",
            }),
        ];
        let warning = binaries_skew_warning(&binaries)
            .expect("a hash comparison that never ran must not read as 'no skew'");
        assert!(warning.contains("/tmp/b/devmap"), "{warning}");
        assert!(warning.contains("unverified"), "{warning}");
    }

    /// …and the gap is appended to a real skew report too, because the sha256
    /// list that report prints is then a subset of the binaries found.
    #[test]
    fn a_skew_report_says_when_its_hash_list_is_incomplete() {
        let binaries = vec![
            serde_json::json!({
                "path": "/tmp/a/devmap",
                "version": "0.2.1",
                "build_id": "aaa111",
                "sha256": "aa".repeat(32),
                "sha256_status": "hashed",
            }),
            serde_json::json!({
                "path": "/tmp/b/devmap",
                "version": "0.2.0",
                "build_id": "bbb222",
                "sha256": serde_json::Value::Null,
                "sha256_status": "unavailable",
                "sha256_error": "not hashed: exceeded the 3s shared budget",
            }),
        ];
        let warning = binaries_skew_warning(&binaries).expect("differing versions are skew");
        assert!(warning.contains("0.2.0"), "{warning}");
        assert!(warning.contains("incomplete"), "{warning}");
    }

    #[test]
    fn missing_binary_warning_fires_when_a_listed_path_is_not_a_file() {
        let binaries = vec![
            serde_json::json!({
                "path": "/tmp/a/devmap",
                "source": "PATH",
                "version": "0.2.0",
                "build_id": "aaa111",
                "sha256": "aa".repeat(32),
                "exists": true,
            }),
            serde_json::json!({
                "path": "/no/such/devmap-binary",
                "source": "~/.claude.json",
                "version": serde_json::Value::Null,
                "build_id": serde_json::Value::Null,
                "sha256": serde_json::Value::Null,
                "exists": false,
            }),
        ];
        let warning = missing_binary_warning(&binaries)
            .expect("a host config path that is not a file is a distinct warning from skew");
        assert!(warning.contains("/no/such/devmap-binary"), "{warning}");
        assert!(
            binaries_skew_warning(&binaries).is_none(),
            "one real binary plus a missing path is not version skew"
        );
    }

    #[cfg(unix)]
    #[test]
    fn passive_identity_cannot_wait_for_a_hung_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("devmap-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("devmap");
        std::fs::write(&program, "#!/bin/sh\nexec /bin/sleep 3\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let probe = inspect_devmap_identity(&program);
        assert!(probe.version.is_none());
        assert_eq!(probe.status, "skipped");
        assert!(probe
            .error
            .as_deref()
            .unwrap()
            .contains("execution skipped"));
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "passive inspection waited for the hung program"
        );
    }

    #[test]
    fn dirty_flag_fails_closed_on_anything_but_clean() {
        assert_eq!(dirty_flag("0"), (false, "clean"));
        assert_eq!(dirty_flag("1"), (true, "dirty"));
        assert_eq!(dirty_flag("unknown"), (true, "unknown"));
        assert_eq!(dirty_flag(""), (true, "unknown"));
        assert_eq!(dirty_flag("2"), (true, "unknown"));
    }

    #[test]
    fn an_unjudgeable_word_is_could_not_check_never_clean() {
        let found = HostEntries {
            entries: vec![HostEntry {
                at: "cfg".to_string(),
                rewrite: "cursor",
                hook: false,
                words: vec![
                    crate::claude::absolute_fixture_slashed("/usr/bin/devmap"),
                    "mcp".to_string(),
                ],
            }],
            unchecked: Vec::new(),
        };
        // The repository cannot be resolved, so the word cannot be judged.
        let warning = command_defects(
            &found,
            None,
            Some(Path::new("/nonexistent/repo/for/doctor")),
        )
        .expect("an evaluation error must be reported");
        assert!(warning.contains("could not check cfg"), "{warning}");
        // Judged against no repository, the same entry is fine.
        assert_eq!(command_defects(&found, None, None), None);
    }

    #[test]
    fn shell_words_and_pieces_show_substitution_and_cluster_payloads() {
        assert_eq!(
            shell_words("\"$P\"/devmap hook x"),
            ["$P/devmap", "hook", "x"]
        );
        let words = expand_launch_words(&shell_words("bash -lc './devmap hook x'"), 0);
        assert!(words.iter().any(|w| w == "./devmap"), "{words:?}");
        let pieces: Vec<&str> = word_pieces("$(./devmap").collect();
        assert!(pieces.contains(&"./devmap"), "{pieces:?}");
        assert!(word_references_devmap("DEVMAP.PS1") && word_references_devmap("./devmap.cmd"));
        assert!(!word_references_devmap("devmapper") && !word_references_devmap("devmap.txt"));
        assert_eq!(
            shell_words(r"& 'C:\Users\100%dev\O''Brien\devmap.exe' hook session-start"),
            [
                r"C:\Users\100%dev\O'Brien\devmap.exe",
                "hook",
                "session-start"
            ]
        );
        assert_eq!(
            shell_words(r#""C:\Users\R&D\devmap.exe" hook post-tool-use"#),
            [r"C:\Users\R&D\devmap.exe", "hook", "post-tool-use"]
        );
        assert_eq!(
            shell_words_with("'/opt/O'\\''Brien/devmap' hook session-end", false),
            ["/opt/O'Brien/devmap", "hook", "session-end"]
        );
        assert_eq!(
            shell_words("& './devmap' hook session-start"),
            ["./devmap", "hook", "session-start"]
        );
    }

    #[test]
    fn shell_words_windows_preserves_backslashes_in_double_quoted_paths() {
        for path in [
            r"C:\Users\R&D\bin\devmap.exe",
            r"\\server\share\devmap.exe",
            r"C:\$dir\devmap.exe",
            r"C:\Program Files\devmap\devmap.exe",
        ] {
            assert_eq!(
                shell_words_with(&format!("\"{path}\" hook session-start"), true),
                [path, "hook", "session-start"]
            );
        }
        assert_eq!(
            host_shell_words(r#"bash -lc "\"C:/tools/devmap.exe\" hook x""#, true),
            vec!["bash", "-lc", "\"C:/tools/devmap.exe\" hook x"]
        );
        assert_eq!(
            shell_words_with(r"C:\tools\devmap.exe hook x", true),
            [r"C:\tools\devmap.exe", "hook", "x"]
        );
    }

    #[test]
    fn claude_profile_settings_env_suppresses_embedded_waylode_devmap_duplicate() {
        let base =
            std::env::temp_dir().join(format!("devmap-claude-env-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let claude_dir = base.join(".claude");
        let waylode_dir = base.join("waylode-plugin");
        let devmap_dir = claude_dir.join("plugins/cache/devmap-local/devmap/0.2.5");
        std::fs::create_dir_all(claude_dir.join("plugins")).unwrap();
        std::fs::create_dir_all(&waylode_dir).unwrap();
        std::fs::create_dir_all(&devmap_dir).unwrap();

        std::fs::write(
            devmap_dir.join(".mcp.json"),
            r#"{"mcpServers":{"devmap":{"type":"stdio","command":"/usr/local/bin/devmap","args":["mcp"]}}}"#,
        )
        .unwrap();
        std::fs::write(
            waylode_dir.join(".mcp.json"),
            r#"{"mcpServers":{"waylode":{"type":"stdio","command":"waylode-mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            claude_dir.join("plugins/installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "devmap@devmap-local": [{"scope": "user", "installPath": devmap_dir}],
                    "waylode@waylode": [{"scope": "user", "installPath": waylode_dir}]
                }
            })
            .to_string(),
        )
        .unwrap();

        // Without settings.json env, embedded waylode triggers duplicate warning.
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"enabledPlugins":{"devmap@devmap-local":true,"waylode@waylode":true}}"#,
        )
        .unwrap();
        let inv_before = mcp_registration_inventory_for(Some(&base), &base);
        assert!(
            duplicate_registration_message(&inv_before).is_some(),
            "expected duplicate warning without WAYLODE_MCP_NO_DEVMAP"
        );

        // With settings.json env WAYLODE_MCP_NO_DEVMAP=1, duplicate warning clears.
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"enabledPlugins":{"devmap@devmap-local":true,"waylode@waylode":true},"env":{"WAYLODE_MCP_NO_DEVMAP":"1"}}"#,
        )
        .unwrap();
        let inv_after = mcp_registration_inventory_for(Some(&base), &base);
        assert_eq!(
            duplicate_registration_message(&inv_after),
            None,
            "settings.json env WAYLODE_MCP_NO_DEVMAP=1 should suppress embedded duplicate: {inv_after}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn extract_opencode_spawn_sync_handles_literals_and_fails_closed() {
        let valid_double = r#"
// spawnSync("ignored-in-comment")
/* spawnSync("ignored-in-block-comment") */
import { spawnSync } from "node:child_process";
export const Hook = async () => ({
  "tool.execute.after": async () => {
    spawnSync("/usr/local/bin/devmap", ["--root", projectRoot, "hook", "post-tool-use"]);
  },
});
"#;
        assert_eq!(
            extract_opencode_spawn_sync_executables(valid_double).unwrap(),
            vec!["/usr/local/bin/devmap"]
        );

        let valid_single = r#"child_process.spawnSync('./devmap', ['hook']);"#;
        assert_eq!(
            extract_opencode_spawn_sync_executables(valid_single).unwrap(),
            vec!["./devmap"]
        );

        assert!(extract_opencode_spawn_sync_executables("// no call here").is_err());
        assert!(extract_opencode_spawn_sync_executables("spawnSync(cmd, [])").is_err());
        assert!(extract_opencode_spawn_sync_executables("spawnSync(`${dir}/devmap`, [])").is_err());
        assert!(extract_opencode_spawn_sync_executables("spawnSync(\"unterminated").is_err());
    }

    #[test]
    fn host_mcp_config_sites_covers_every_integrate_host_including_warp() {
        let root = Path::new("/tmp/project-root");
        let sites = host_mcp_config_sites(None, root);
        let warp_site = sites
            .iter()
            .find(|s| s.host == Some(McpHost::Warp))
            .expect("Warp project site must be present");
        assert_eq!(warp_site.format, McpConfigFormat::JsonBareMap);
        assert_eq!(
            warp_site.path,
            root.join(".devcouncil/integrations/warp-mcp.json")
        );
        for &host in integrate::Host::all() {
            let expected = McpHost::from_integrate_host(host);
            assert!(
                sites.iter().any(|s| s.host.as_ref() == Some(&expected)),
                "missing project site for host {:?}",
                host
            );
        }
    }

    #[test]
    fn windows_path_detection_finds_devmap_exe() {
        let base =
            std::env::temp_dir().join(format!("devmap-win-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let exe_a = dir_a.join("devmap.exe");
        let bin_b = dir_b.join("devmap");
        std::fs::write(&exe_a, b"fake exe").unwrap();
        std::fs::write(&bin_b, b"fake posix").unwrap();

        let win_found = resolve_devmap_in_path_dirs([dir_a.clone(), dir_b.clone()], true);
        assert_eq!(win_found.len(), 2, "win_found = {win_found:?}");
        assert_eq!(win_found[0], exe_a.canonicalize().unwrap());

        let posix_found = resolve_devmap_in_path_dirs([dir_a, dir_b], false);
        assert_eq!(posix_found.len(), 1, "posix_found = {posix_found:?}");
        assert_eq!(posix_found[0], bin_b.canonicalize().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_scope_claude_entries_are_detected_for_duplicates_symlinks_and_sibling_profiles() {
        let base =
            std::env::temp_dir().join(format!("devmap-local-scope-doctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let repo = base.join("repo");
        let other_repo = base.join("other-repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other_repo).unwrap();

        // Set up an enabled Dev Map plugin in default ~/.claude and in sibling ~/.claude-seat.
        for profile_dir in [home.join(".claude"), home.join(".claude-seat")] {
            let plugin_dir = profile_dir
                .join("plugins")
                .join("cache")
                .join(claude::MARKETPLACE_NAME)
                .join(claude::PLUGIN_NAME)
                .join("1.0.0");
            std::fs::create_dir_all(&plugin_dir).unwrap();
            std::fs::write(
                plugin_dir.join(".mcp.json"),
                r#"{"mcpServers":{"devmap":{"command":"/opt/plugin/devmap","args":["mcp"]}}}"#,
            )
            .unwrap();
            std::fs::write(
                profile_dir.join("plugins").join("installed_plugins.json"),
                serde_json::json!({
                    "plugins": {
                        format!("{}@{}", claude::PLUGIN_NAME, claude::MARKETPLACE_NAME): [{
                            "installPath": plugin_dir.display().to_string()
                        }]
                    }
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                profile_dir.join("settings.json"),
                serde_json::json!({
                    "enabledPlugins": {
                        format!("{}@{}", claude::PLUGIN_NAME, claude::MARKETPLACE_NAME): true
                    }
                })
                .to_string(),
            )
            .unwrap();
        }

        let repo_key = format!("{}/", repo.display());
        let other_key = other_repo.display().to_string();
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": { "command": "/opt/local/devmap", "args": ["mcp"] }
                        }
                    },
                    other_key.clone(): {
                        "mcpServers": {
                            "devmap": { "command": "/opt/other/devmap", "args": ["mcp"] }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Sibling profile registers local-scope devmap for the same repo.
        std::fs::write(
            home.join(".claude-seat").join(".claude.json"),
            serde_json::json!({
                "projects": {
                    repo.display().to_string(): {
                        "mcpServers": {
                            "devmap": { "command": "/opt/seat/devmap", "args": ["mcp"] }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let inventory = mcp_registration_inventory_for(Some(&home), &repo);
        let global = inventory["global"].as_array().unwrap();
        assert!(
            global.iter().any(|row| {
                row["label"]
                    .as_str()
                    .is_some_and(|l| l == format!("~/.claude.json [project: {repo_key}]"))
            }),
            "expected tagged local-scope row in global inventory: {inventory}"
        );
        assert!(
            global.iter().any(|row| {
                row["label"].as_str().is_some_and(|l| {
                    l == format!("~/.claude-seat/.claude.json [project: {}]", repo.display())
                })
            }),
            "expected sibling-profile local-scope row in global inventory: {inventory}"
        );
        assert!(
            !global.iter().any(|row| {
                row["label"]
                    .as_str()
                    .is_some_and(|l| l.contains(&other_key))
            }),
            "unrelated project must not appear in repo inventory: {inventory}"
        );

        let warning = duplicate_registration_message(&inventory)
            .expect("expected duplicate warning for local-scope entry beside enabled plugin");
        assert!(
            warning.contains(&format!("[project: {repo_key}]")),
            "warning = {warning}"
        );
        assert!(
            warning.contains("claude-code (.claude-seat)"),
            "expected sibling profile duplicate in warning: {warning}"
        );

        #[cfg(unix)]
        {
            let link_repo = base.join("repo-symlink");
            std::os::unix::fs::symlink(&repo, &link_repo).unwrap();
            let sym_inventory = mcp_registration_inventory_for(Some(&home), &link_repo);
            let sym_warning = duplicate_registration_message(&sym_inventory)
                .expect("symlinked cwd must still detect local-scope duplicate");
            assert!(sym_warning.contains(&format!("[project: {repo_key}]")));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_scope_claude_command_defects_are_flagged() {
        let base =
            std::env::temp_dir().join(format!("devmap-local-scope-defect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let repo = base.join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let repo_key = repo.display().to_string();
        let in_repo_bin = repo.join("target").join("debug").join("devmap");
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": { "command": "./devmap", "args": ["mcp"] }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let entries = host_devmap_entries(Some(&home), &repo);
        let warning = command_defects(&entries, Some(&home), Some(&repo))
            .expect("expected relative command defect on local-scope entry");
        assert!(
            warning.contains(&format!("[project: {repo_key}]")),
            "warning = {warning}"
        );

        // Also check an in-repo absolute command under local scope.
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({
                "projects": {
                    repo_key.clone(): {
                        "mcpServers": {
                            "devmap": {
                                "command": in_repo_bin.display().to_string(),
                                "args": ["mcp"]
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let entries = host_devmap_entries(Some(&home), &repo);
        let warning = command_defects(&entries, Some(&home), Some(&repo))
            .expect("expected in-repo command defect on local-scope entry");
        assert!(
            warning.contains(&format!("[project: {repo_key}]")),
            "warning = {warning}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
