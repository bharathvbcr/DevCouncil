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
pub(crate) fn inventory_devmap_binaries(
    digests: &mut crate::digest_cache::BinaryDigests,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    // One budget for the whole inventory. Per-file budgets would let n binaries
    // cost n times the bound the caller was promised.
    let mut budget = sha256::Budget::new(BINARY_HASH_WALL_BUDGET, BINARY_HASH_BYTE_BUDGET);
    if let Some(path_var) = std::env::var_os("PATH") {
        for candidate in find_devmap_binaries_on_path(&path_var, cfg!(windows)) {
            let Ok(resolved) = candidate.canonicalize() else {
                continue;
            };
            let key = resolved.display().to_string();
            if !seen.insert(key.clone()) {
                continue;
            }
            let probe = inspect_devmap_identity(&resolved);
            let hash = hash_binary(&resolved, resolved.is_file(), digests, &mut budget);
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
    for site in host_mcp_config_paths() {
        for (label, command) in read_devmap_commands_from_site(&site) {
            let resolved = resolve_devmap_command(&command);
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

/// The host (or Claude Code profile) that loads an MCP config document.
///
/// Two registrations are duplicates only when one host/profile loads both.
/// Cursor, Antigravity, Codex, OpenCode, and distinct Claude Code profiles
/// never share a process, so an entry in each is separate hosts served once
/// apiece.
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
}

impl McpHost {
    fn as_str(&self) -> &str {
        match self {
            Self::Cursor => "cursor",
            Self::ClaudeCode(label) => label.as_str(),
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    fn rewrite_host(&self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::ClaudeCode(_) => "claude",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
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
}

/// Marketplace-root `.mcp.json` files from the bundle layout before the plugin
/// moved into its own `<out>/devmap/` directory. No host loads a file at a
/// marketplace root; the in-place plugin a local marketplace does load is
/// reached through [`claude::claude_plugin_install`].
const PLUGIN_BUNDLE_SOURCES: &[&str] = &[
    ".devcouncil/devmap-plugin/.mcp.json",
    ".devmap/devmap-plugin/.mcp.json",
];

fn user_home_dir_from(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn user_home_dir() -> Option<PathBuf> {
    user_home_dir_from(&|k| std::env::var_os(k))
}

fn find_devmap_binaries_on_path(path_var: &std::ffi::OsStr, is_windows: bool) -> Vec<PathBuf> {
    let names: &[&str] = if is_windows {
        &["devmap.exe", "devmap"]
    } else {
        &["devmap"]
    };
    let mut out = Vec::new();
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                out.push(candidate);
            }
        }
    }
    out
}

fn host_mcp_config_paths() -> Vec<McpConfigSite> {
    let home = user_home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    host_mcp_config_sites(home.as_deref(), &cwd)
}

/// `path` spelled `~/...` when it lives under `home`, else as is.
fn display_under_home(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn host_mcp_config_sites(home: Option<&Path>, cwd: &Path) -> Vec<McpConfigSite> {
    let site = |label: String, path: PathBuf, format: McpConfigFormat, host: Option<McpHost>| {
        McpConfigSite {
            label,
            path,
            format,
            host,
            plugin: false,
            claude_project_mcp: false,
            profile_disables_embedded_devmap: false,
        }
    };
    let mut out = Vec::new();
    if let Some(home) = home {
        // Cursor global
        out.push(site(
            "~/.cursor/mcp.json".to_string(),
            home.join(".cursor/mcp.json"),
            McpConfigFormat::JsonMcpServers,
            Some(McpHost::Cursor),
        ));

        // Claude Code: scan EVERY profile (`~/.claude`, `CLAUDE_CONFIG_DIR`,
        // and sibling `~/.claude-*` profiles such as `~/.claude-chandra`).
        for profile in claude::claude_profiles(home) {
            let claude_host = McpHost::ClaudeCode(profile.host_label.clone());
            let profile_no_devmap = claude_settings_disables_embedded_devmap(&profile.config_dir);
            out.push(McpConfigSite {
                profile_disables_embedded_devmap: profile_no_devmap,
                ..site(
                    display_under_home(&profile.global_config, home),
                    profile.global_config.clone(),
                    McpConfigFormat::JsonMcpServers,
                    Some(claude_host.clone()),
                )
            });
            // Only the copy Claude Code loads: in place for a local-directory
            // marketplace, else the version its install record names.
            let install = claude::claude_plugin_install_in(&profile.config_dir);
            let plugin_host = (install.enabled == Some(true)).then(|| claude_host.clone());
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
            // Enabled non-devmap plugins in this profile (e.g. waylode@* or
            // gitpulse@*) that may serve embedded `devmap_*` tools.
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

        // Antigravity global config and installed plugins under
        // `~/.gemini/config/plugins/<plugin>/`.
        out.push(site(
            "~/.gemini/config/mcp_config.json".to_string(),
            home.join(".gemini/config/mcp_config.json"),
            McpConfigFormat::JsonMcpServers,
            Some(McpHost::Antigravity),
        ));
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
                // Pick at most one MCP manifest per plugin directory so a
                // plugin shipping both `mcp.json` and `mcp_config.json` for
                // compatibility does not self-duplicate.
                if let Some((file_name, mcp)) = ["mcp.json", ".mcp.json", "mcp_config.json"]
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

        // Codex global
        out.push(site(
            "~/.codex/config.toml".to_string(),
            home.join(".codex/config.toml"),
            McpConfigFormat::TomlMcpServers,
            Some(McpHost::Codex),
        ));

        // OpenCode global
        let opencode_dir = home.join(".config/opencode");
        out.push(site(
            "~/.config/opencode/opencode.json".to_string(),
            opencode_dir.join("opencode.json"),
            McpConfigFormat::JsonOpenCodeMcp,
            Some(McpHost::OpenCode),
        ));
        let opencode_jsonc = opencode_dir.join("opencode.jsonc");
        if opencode_jsonc.is_file() {
            out.push(site(
                "~/.config/opencode/opencode.jsonc".to_string(),
                opencode_jsonc,
                McpConfigFormat::JsonOpenCodeMcp,
                Some(McpHost::OpenCode),
            ));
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

    // Project-scoped configs
    out.push(site(
        ".cursor/mcp.json".to_string(),
        cwd.join(".cursor").join("mcp.json"),
        McpConfigFormat::JsonMcpServers,
        Some(McpHost::Cursor),
    ));
    // Claude Code's project scope. A server there connects only once approved
    // in an interactive session, but `claude -p`, Agent SDK and cloud sessions
    // load it without asking, so an unapproved one still counts. A rejection
    // in `disabledMcpjsonServers` blocks it in every mode.
    out.push(McpConfigSite {
        claude_project_mcp: true,
        ..site(
            ".mcp.json".to_string(),
            cwd.join(".mcp.json"),
            McpConfigFormat::JsonMcpServers,
            Some(McpHost::ClaudeCode("claude-code".to_string())),
        )
    });
    out.push(site(
        ".agents/mcp_config.json".to_string(),
        cwd.join(".agents").join("mcp_config.json"),
        McpConfigFormat::JsonMcpServers,
        Some(McpHost::Antigravity),
    ));
    out.push(site(
        ".codex/config.toml".to_string(),
        cwd.join(".codex").join("config.toml"),
        McpConfigFormat::TomlMcpServers,
        Some(McpHost::Codex),
    ));
    out.push(site(
        "opencode.json".to_string(),
        cwd.join("opencode.json"),
        McpConfigFormat::JsonOpenCodeMcp,
        Some(McpHost::OpenCode),
    ));
    for rel in PLUGIN_BUNDLE_SOURCES {
        let path = cwd.join(rel);
        if path.is_file() {
            out.push(site(
                rel.to_string(),
                path,
                McpConfigFormat::JsonMcpServers,
                None,
            ));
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

/// Every `devmap` launch an existing host entry makes: MCP documents, Codex's
/// `config.toml`, and the hook handlers in Cursor's `hooks.json` and Claude
/// Code's settings files.
fn host_devmap_entries(home: Option<&Path>, cwd: &Path) -> HostEntries {
    let mut found = HostEntries::default();
    for site in host_mcp_config_sites(home, cwd) {
        let Some(host) = site.host else { continue };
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
                let Some(entry) = value.pointer("/mcpServers/devmap") else {
                    continue;
                };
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
                found.entries.push(HostEntry {
                    at: site.path.display().to_string(),
                    rewrite,
                    hook: false,
                    words,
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
    let mut hook_files: Vec<(PathBuf, &'static str)> =
        vec![(cwd.join(".cursor").join("hooks.json"), "cursor")];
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
    found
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

/// Split a shell command string into words the way a POSIX shell would for
/// quoting: single quotes are literal, double quotes allow backslash escapes,
/// a backslash outside quotes escapes the next character, and unquoted `;|&()`
/// and whitespace separate words. Expansion is not performed: `$VAR` stays
/// text, which is what lets the caller see it.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = command.chars().peekable();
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
                        '\\' => {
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
            '\\' => {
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
        let shell = Path::new(word).file_name().is_some_and(|name| {
            matches!(name.to_str(), Some("sh" | "bash" | "zsh" | "dash" | "ksh"))
        });
        if !shell {
            continue;
        }
        if let Some(flag) = words[i + 1..].iter().position(|w| is_command_flag(w)) {
            if let Some(payload) = words.get(i + 1 + flag + 1) {
                out.extend(expand_launch_words(&shell_words(payload), depth + 1));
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
    let home = std::env::var_os("HOME").map(PathBuf::from);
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

fn resolve_devmap_command(command: &str) -> PathBuf {
    let path = PathBuf::from(command);
    if command.contains('/') || command.contains('\\') {
        return path.canonicalize().unwrap_or(path);
    }
    if let Some(found) = resolve_on_path(command) {
        return found;
    }
    path
}

fn resolve_on_path(command: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    resolve_on_path_in(command, &path_var, cfg!(windows))
}

fn resolve_on_path_in(
    command: &str,
    path_var: &std::ffi::OsStr,
    is_windows: bool,
) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate.canonicalize().unwrap_or(candidate));
        }
        if is_windows && !command.to_ascii_lowercase().ends_with(".exe") {
            let with_exe = dir.join(format!("{command}.exe"));
            if with_exe.is_file() {
                return Some(with_exe.canonicalize().unwrap_or(with_exe));
            }
        }
    }
    None
}

fn read_devmap_commands_from_site(site: &McpConfigSite) -> Vec<(String, String)> {
    read_server_commands_from_site(site, claude::MCP_SERVER_NAME)
        .into_iter()
        .map(|(label, cmd, _args)| (label, cmd))
        .collect()
}

/// Extract all `(label, command, args)` entries for `server_name` from a host
/// MCP config document. For JSON `mcpServers` documents (including
/// `~/.claude.json`), inspects both top-level `mcpServers` and per-project
/// `projects.<repo>.mcpServers`.
fn read_server_commands_from_site(
    site: &McpConfigSite,
    server_name: &str,
) -> Vec<(String, String, Vec<String>)> {
    let Ok(text) = integrate::read_host_config(&site.path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match site.format {
        McpConfigFormat::JsonMcpServers => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            let extract_from =
                |servers: &serde_json::Map<String, serde_json::Value>,
                 label: String,
                 out: &mut Vec<(String, String, Vec<String>)>| {
                    let Some(entry) = servers.get(server_name) else {
                        return;
                    };
                    if entry_disabled_json(entry, false) {
                        return;
                    }
                    let Some(cmd) = entry.get("command").and_then(serde_json::Value::as_str) else {
                        return;
                    };
                    let args = entry
                        .get("args")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect();
                    out.push((label, cmd.to_string(), args));
                };
            if let Some(servers) = value
                .get("mcpServers")
                .and_then(serde_json::Value::as_object)
            {
                extract_from(servers, site.label.clone(), &mut out);
            }
            if let Some(projects) = value.get("projects").and_then(serde_json::Value::as_object) {
                for (repo, project) in projects {
                    if let Some(servers) = project
                        .get("mcpServers")
                        .and_then(serde_json::Value::as_object)
                    {
                        extract_from(
                            servers,
                            format!("{} [project: {repo}]", site.label),
                            &mut out,
                        );
                    }
                }
            }
        }
        McpConfigFormat::TomlMcpServers => {
            let Ok(table) = text.parse::<toml::Table>() else {
                return Vec::new();
            };
            if let Some(entry) = table
                .get("mcp_servers")
                .and_then(toml::Value::as_table)
                .and_then(|s| s.get(server_name))
                .and_then(toml::Value::as_table)
            {
                if entry.get("disabled").and_then(toml::Value::as_bool) == Some(true)
                    || entry.get("enabled").and_then(toml::Value::as_bool) == Some(false)
                {
                    return out;
                }
                if let Some(cmd) = entry.get("command").and_then(toml::Value::as_str) {
                    let args = entry
                        .get("args")
                        .and_then(toml::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_string)
                        .collect();
                    out.push((site.label.clone(), cmd.to_string(), args));
                }
            }
        }
        McpConfigFormat::JsonOpenCodeMcp => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            if let Some(entry) = value
                .get("mcp")
                .and_then(serde_json::Value::as_object)
                .and_then(|s| s.get(server_name))
            {
                if entry_disabled_json(entry, true) {
                    return out;
                }
                match entry.get("command") {
                    Some(serde_json::Value::Array(items)) => {
                        let strs: Vec<String> = items
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_string)
                            .collect();
                        if let Some((first, rest)) = strs.split_first() {
                            out.push((site.label.clone(), first.clone(), rest.to_vec()));
                        }
                    }
                    Some(serde_json::Value::String(cmd)) => {
                        let args = entry
                            .get("args")
                            .and_then(serde_json::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_string)
                            .collect();
                        out.push((site.label.clone(), cmd.clone(), args));
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// Host-configured `devmap` and `devcouncil` MCP server entries discovered
/// across every inspected host config site.
///
/// `devmap` is the single owner of host MCP config layouts; `devcouncil doctor
/// --mcp` consumes this inventory instead of maintaining a second host-config
/// parser table.
pub(crate) fn host_mcp_servers_inventory(root: &Path) -> Vec<serde_json::Value> {
    let home = user_home_dir();
    let cwd = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    host_mcp_servers_inventory_for(home.as_deref(), &cwd)
}

fn host_mcp_servers_inventory_for(home: Option<&Path>, cwd: &Path) -> Vec<serde_json::Value> {
    let sites = host_mcp_config_sites(home, cwd);
    let mut rows = Vec::new();
    for site in &sites {
        let Some(host) = site.host.as_ref() else {
            continue;
        };
        if !site.path.is_file() {
            continue;
        }
        for server_name in [claude::MCP_SERVER_NAME, "devcouncil"] {
            if site.claude_project_mcp
                && claude::claude_project_server_rejected(home, cwd, server_name)
            {
                continue;
            }
            for (label, command, args) in read_server_commands_from_site(site, server_name) {
                let resolved = resolve_devmap_command(&command);
                let exists = resolved.is_file();
                rows.push(serde_json::json!({
                    "server": server_name,
                    "host": host.as_str(),
                    "config_label": label,
                    "config_path": site.path.display().to_string(),
                    "command": command,
                    "resolved_command": resolved.display().to_string(),
                    "args": args,
                    "exists": exists,
                }));
            }
        }
    }
    rows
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

fn detect_devmap_providers(site: &McpConfigSite) -> Vec<DetectedProvider> {
    let Ok(text) = integrate::read_host_config(&site.path) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    match site.format {
        McpConfigFormat::JsonMcpServers => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return Vec::new();
            };
            let Some(servers) = value
                .get("mcpServers")
                .and_then(serde_json::Value::as_object)
            else {
                return Vec::new();
            };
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
                    });
                } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
                    && !site.profile_disables_embedded_devmap
                    && !env_disables_embedded_devmap_json(entry)
                {
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned: false,
                        embedded: true,
                    });
                }
            }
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
                    });
                } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
                    && !env_disables_embedded_devmap_toml(entry_table)
                {
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned: false,
                        embedded: true,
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
                    });
                } else if command.is_some_and(|cmd| command_is_embedded_devmap_host(cmd, &args))
                    && !site.profile_disables_embedded_devmap
                    && !env_disables_embedded_devmap_json(entry)
                {
                    found.push(DetectedProvider {
                        server_name: name.clone(),
                        pinned: false,
                        embedded: true,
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
pub(crate) fn mcp_registration_inventory() -> serde_json::Value {
    let home = user_home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    mcp_registration_inventory_for(home.as_deref(), &cwd)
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
        for provider in detect_devmap_providers(site) {
            let rejected = site.claude_project_mcp
                && claude::claude_project_server_rejected(home, cwd, &provider.server_name);
            let effective_host = if rejected { None } else { site.host.as_ref() };
            let mut label = if rejected {
                format!("{} (rejected by disabledMcpjsonServers)", site.label)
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

pub(crate) fn duplicate_mcp_registration_warning() -> Option<String> {
    duplicate_registration_message(&mcp_registration_inventory())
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
fn duplicate_registration_message(inventory: &serde_json::Value) -> Option<String> {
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
             counted: hosts do not collapse separate server registrations",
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

fn stray_state_dir_without_store(dir: &Path) -> bool {
    dir.is_dir() && !dir.join("codeintel").join("devmap.sqlite").is_file()
}

pub(crate) fn stray_state_warning() -> Option<String> {
    let mut hits = Vec::new();
    let mut candidates = Vec::new();
    if let Some(home) = user_home_dir() {
        candidates.push(home.join(".devcouncil"));
        candidates.push(home.join(".devmap"));
    }
    for base in ["/tmp", "/private/tmp"] {
        candidates.push(PathBuf::from(base).join(".devcouncil"));
        candidates.push(PathBuf::from(base).join(".devmap"));
    }
    if let Ok(tmpdir) = std::env::var("TMPDIR") {
        if !tmpdir.is_empty() {
            let base = PathBuf::from(tmpdir);
            candidates.push(base.join(".devcouncil"));
            candidates.push(base.join(".devmap"));
        }
    }
    for dir in candidates {
        if stray_state_dir_without_store(&dir) {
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
/// [`plugin_cleanup_note`] for what it deliberately leaves out.
pub(crate) fn plugin_warning() -> Option<String> {
    let home = user_home_dir()?;
    let issues = plugin_health(&home).issues;
    (!issues.is_empty()).then(|| issues.join("; "))
}

/// The active Claude Code profile registers the Dev Map MCP server but loads
/// no SessionEnd hook.
///
/// A seat profile pinned with `CLAUDE_CONFIG_DIR` has its own `.claude.json`
/// and `settings.json`; the MCP queries still land in the store, but no
/// SessionStart/SessionEnd/PreToolUse hook runs, so sessions never end with a
/// report. The hook counts when the profile's `settings.json` or the project's
/// `.claude/settings*.json` names `devmap` under `SessionEnd`, or when the
/// enabled Dev Map plugin's `hooks/hooks.json` has a `SessionEnd` entry. A document that exists but cannot be read is
/// reported as unchecked, never as clean.
pub(crate) fn profile_hooks_warning(cwd: &Path) -> Option<String> {
    let home = user_home_dir()?;
    let config_dir = claude::claude_config_dir(&home);
    let global = claude::claude_global_config(&home);
    let read_json = |path: &Path| -> Result<Option<serde_json::Value>, String> {
        match integrate::read_host_config(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| format!("{} is not JSON: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    };
    let registers = |config: &serde_json::Value| {
        let has = |servers: Option<&serde_json::Value>| {
            servers
                .and_then(|servers| servers.get(claude::MCP_SERVER_NAME))
                .is_some()
        };
        has(config.get("mcpServers"))
            || config
                .get("projects")
                .and_then(|projects| projects.get(cwd.to_str()?))
                .is_some_and(|project| has(project.get("mcpServers")))
    };
    match read_json(&global) {
        Ok(Some(config)) if registers(&config) => {}
        Ok(_) => return None,
        Err(error) => {
            return Some(format!(
                "cannot tell whether this Claude Code profile registers the Dev Map MCP server \
                 ({error}); its hooks are unchecked"
            ))
        }
    }
    // SessionEnd is the hook that writes the report. A profile that runs only
    // `devmap hook pre-tool-use` still leaves no session record, so any other
    // devmap hook must not clear the warning.
    let names_devmap_hook = |config: &serde_json::Value| {
        config
            .get("hooks")
            .and_then(|hooks| hooks.get("SessionEnd"))
            .is_some_and(|hooks| hooks.to_string().contains("devmap"))
    };
    let project_settings = cwd.join(".claude");
    let settings = [
        config_dir.join("settings.json"),
        project_settings.join("settings.json"),
        project_settings.join("settings.local.json"),
    ];
    for path in &settings {
        match read_json(path) {
            Ok(Some(config)) if names_devmap_hook(&config) => return None,
            Ok(_) => {}
            Err(error) => {
                return Some(format!(
                    "cannot read {error}; whether this Claude Code profile loads the Dev Map \
                     hooks is unchecked"
                ))
            }
        }
    }
    let install = claude::claude_plugin_install(&home);
    if install.enabled == Some(true) {
        for plugin in &install.loaded {
            let hooks = plugin.dir.join("hooks").join("hooks.json");
            match read_json(&hooks) {
                Ok(Some(config))
                    if config
                        .get("hooks")
                        .and_then(|h| h.get("SessionEnd"))
                        .is_some() =>
                {
                    return None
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
    Some(format!(
        "the Claude Code profile at {} registers the Dev Map MCP server ({}) but loads no \
         Dev Map SessionEnd hook: no `devmap` SessionEnd entry in its settings.json, the \
         project's .claude/settings*.json, or an enabled Dev Map plugin's hooks.json. Sessions \
         under this profile never end with a session report; enable the Dev Map \
         plugin in this profile, or add the `devmap hook <event>` entries to its settings.json",
        config_dir.display(),
        global.display()
    ))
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
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let cleanup = plugin_health(&home).cleanup;
    (!cleanup.is_empty()).then(|| cleanup.join("; "))
}

struct PluginHealth {
    issues: Vec<String>,
    cleanup: Vec<String>,
}

fn plugin_health(home: &Path) -> PluginHealth {
    let mut issues = Vec::new();
    let mut cleanup = Vec::new();
    let binary_version = env!("CARGO_PKG_VERSION");
    let install = claude::claude_plugin_install(home);
    if let Some(error) = &install.record_error {
        issues.push(format!(
            "cannot tell which Dev Map plugin version Claude Code loads ({error}); the \
             installed version is unchecked"
        ));
    }
    if let Some(error) = &install.load_error {
        issues.push(format!(
            "cannot tell whether Claude Code loads the Dev Map plugin in place from its \
             marketplace ({error}); only the install record's copy is checked, and it may not \
             be the one sessions load"
        ));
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
            "leftover Dev Map plugin cache version(s) {names} under {}: Claude Code does not \
             load them ({active}); safe to delete",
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
            "installed_plugins.json names {}, but the {} marketplace is a local directory, so \
             sessions load the plugin in place from {}; the cache copy is not checked",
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
    for plugin in &install.loaded {
        let dir = &plugin.dir;
        if !dir.is_dir() {
            let named_by = match plugin.origin {
                claude::LoadOrigin::InstallRecord => "installed_plugins.json names this install",
                claude::LoadOrigin::InPlace => {
                    "the local marketplace loads the plugin in place from here"
                }
            };
            issues.push(format!(
                "{}: {named_by}, and it does not exist",
                dir.display()
            ));
            continue;
        }
        let hooks = dir.join("hooks").join("hooks.json");
        let mcp = dir.join(".mcp.json");
        if !hooks.is_file() || !mcp.is_file() {
            issues.push(format!(
                "{}: installed plugin dir is missing hooks/hooks.json or .mcp.json at root \
                 (malformed layout)",
                dir.display()
            ));
            continue;
        }
        match plugin.version.as_deref() {
            Some(version) if version == binary_version => {}
            Some(version) => issues.push(format!(
                "{}: installed plugin version {version} does not match binary {binary_version}",
                dir.display()
            )),
            None => issues.push(format!(
                "{}: no version could be read for the loaded plugin (`version` in \
                 .claude-plugin/plugin.json for an in-place copy, the directory name for a \
                 cached one); its version is unchecked",
                dir.display()
            )),
        }
        if let Ok(text) = integrate::read_host_config(&hooks) {
            if text.contains("\"args\"") || text.contains("\"async\"") {
                issues.push(format!(
                    "{}: hooks still use args/async; regenerate with `devmap claude plugin` \
                     (shell-form required for Cursor/Codex)",
                    hooks.display()
                ));
            }
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(groups) = value
                    .pointer("/hooks/SessionEnd")
                    .and_then(|v| v.as_array())
                {
                    for group in groups {
                        if let Some(handlers) = group.get("hooks").and_then(|v| v.as_array()) {
                            for handler in handlers {
                                if let Some(timeout) =
                                    handler.get("timeout").and_then(serde_json::Value::as_f64)
                                {
                                    if timeout > f64::from(claude::SESSION_END_MAX_TIMEOUT_SECS) {
                                        issues.push(format!(
                                            "{}: SessionEnd timeout {timeout} exceeds host budget \
                                             (max {})",
                                            hooks.display(),
                                            claude::SESSION_END_MAX_TIMEOUT_SECS
                                        ));
                                    }
                                }
                                if let Some(command) =
                                    handler.get("command").and_then(serde_json::Value::as_str)
                                {
                                    if let Some(why) = claude::command_word_defect(command) {
                                        issues.push(format!(
                                            "{}: hook command {:?} starts with an executable that \
                                             {why}; use an absolute shell-form path",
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

    PluginHealth { issues, cleanup }
}

/// Cross-platform liveness probe for a PID recorded in a live-server lease.
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        devmap_extract::process::windows_is_running(pid)
    }
}

/// Locate the currently installed `devcouncil` binary without executing it:
/// sibling of this `devmap` executable first, then `PATH`.
fn installed_devcouncil_path() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["devcouncil.exe", "devcouncil"]
    } else {
        &["devcouncil"]
    };
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate.canonicalize().unwrap_or(candidate));
                }
            }
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for name in names {
        if let Some(found) = resolve_on_path_in(name, &path_var, cfg!(windows)) {
            return Some(found);
        }
    }
    None
}

/// Strictly read-only stale-server check backed by the shared live-server lease
/// directory.
///
/// Never spawns `ps`, never deletes or modifies dead lease files, and never
/// returns a silent `None` when the lease directory is missing or unreadable.
pub(crate) fn stale_server_warning(_root: &Path) -> Option<String> {
    let lease_dir = match devmap_serve::lease::resolve_lease_dir() {
        Ok(dir) => dir,
        Err(err) => {
            return Some(format!(
                "stale-server check unavailable: lease directory could not be resolved: {err}"
            ));
        }
    };
    let current_devmap_exe = std::env::current_exe()
        .ok()
        .map(|p| p.canonicalize().unwrap_or(p));
    let current_devcouncil_exe = installed_devcouncil_path();
    stale_server_warning_in(
        &lease_dir,
        env!("DEVMAP_BUILD_ID"),
        current_devmap_exe.as_deref(),
        current_devcouncil_exe.as_deref(),
        &is_pid_alive,
    )
}

fn stale_server_warning_in(
    lease_dir: &Path,
    current_devmap_build_id: &str,
    current_devmap_exe: Option<&Path>,
    current_devcouncil_exe: Option<&Path>,
    pid_alive: &dyn Fn(u32) -> bool,
) -> Option<String> {
    let entries = match std::fs::read_dir(lease_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some(format!(
                "stale-server check unavailable: lease directory {} does not exist yet \
                 (no live server lease has been published)",
                lease_dir.display()
            ));
        }
        Err(err) => {
            return Some(format!(
                "stale-server check unavailable: lease directory {} could not be read: {err}",
                lease_dir.display()
            ));
        }
    };

    let mut stale = Vec::new();
    let mut unreadable = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                unreadable.push(err.to_string());
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                unreadable.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let lease: devmap_serve::lease::ServerLeaseRecord = match serde_json::from_str(&raw) {
            Ok(lease) => lease,
            Err(err) => {
                unreadable.push(format!("{} (invalid JSON: {err})", path.display()));
                continue;
            }
        };
        // Read-only: ignore dead lease files without deleting or modifying them.
        if !pid_alive(lease.pid) {
            continue;
        }
        if let Some(reason) = lease_staleness_reason(
            &lease,
            current_devmap_build_id,
            current_devmap_exe,
            current_devcouncil_exe,
        ) {
            let role_label = match lease.role.as_str() {
                devmap_serve::lease::ROLE_DEVMAP_MCP => "devmap mcp",
                devmap_serve::lease::ROLE_DEVMAP_SERVE => "devmap serve",
                devmap_serve::lease::ROLE_DEVCOUNCIL_MCP => "devcouncil mcp",
                other => other,
            };
            stale.push(format!(
                "{role_label} (pid {}, build_id={}, {reason})",
                lease.pid, lease.build_id
            ));
        }
    }

    stale.sort();
    unreadable.sort();

    let mut parts = Vec::new();
    if !stale.is_empty() {
        parts.push(format!(
            "stale running server(s) detected: {}; restart the MCP host or daemon so it loads the \
             current binary",
            stale.join("; ")
        ));
    }
    if !unreadable.is_empty() {
        parts.push(format!(
            "stale-server check could not read {} lease file(s): {}",
            unreadable.len(),
            unreadable.join("; ")
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

fn lease_staleness_reason(
    lease: &devmap_serve::lease::ServerLeaseRecord,
    current_devmap_build_id: &str,
    current_devmap_exe: Option<&Path>,
    current_devcouncil_exe: Option<&Path>,
) -> Option<String> {
    let resolved_path = (!lease.resolved_executable_path.is_empty())
        .then(|| PathBuf::from(&lease.resolved_executable_path));
    let launch_path = (!lease.launch_path.is_empty()).then(|| PathBuf::from(&lease.launch_path));

    // 1. Check whether the launch symlink was repointed (symlink-flip upgrade).
    if let (Some(launch), Some(resolved)) = (launch_path.as_deref(), resolved_path.as_deref()) {
        match std::fs::canonicalize(launch) {
            Ok(current_target) => {
                let expected =
                    std::fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
                if current_target != expected {
                    return Some(format!(
                        "launch path {} now points to {} instead of {}",
                        launch.display(),
                        current_target.display(),
                        resolved.display()
                    ));
                }
            }
            Err(_) => {
                return Some(format!(
                    "launch path {} is no longer present",
                    launch.display()
                ));
            }
        }
    }

    // 2. Check whether the backing executable was deleted or overwritten in place.
    if let Some(resolved) = resolved_path.as_deref() {
        match std::fs::metadata(resolved) {
            Ok(meta) => {
                if let Some(size) = lease.executable_size {
                    if meta.len() != size {
                        return Some(format!(
                            "binary {} changed size on disk",
                            resolved.display()
                        ));
                    }
                }
                if let (Some(recorded_ns), Ok(mtime)) = (lease.executable_mtime_ns, meta.modified())
                {
                    if let Some(current_ns) = devmap_serve::lease::system_time_to_unix_nanos(mtime)
                    {
                        if current_ns != recorded_ns {
                            return Some(format!(
                                "binary {} was modified on disk after server start",
                                resolved.display()
                            ));
                        }
                    }
                }
            }
            Err(_) => {
                return Some(format!(
                    "binary {} no longer exists on disk",
                    resolved.display()
                ));
            }
        }
    }

    // 3. Role-specific comparison against the installed binary / build ID.
    match lease.role.as_str() {
        devmap_serve::lease::ROLE_DEVMAP_MCP | devmap_serve::lease::ROLE_DEVMAP_SERVE => {
            if current_devmap_build_id != "unknown"
                && !current_devmap_build_id.is_empty()
                && lease.build_id != current_devmap_build_id
            {
                return Some(format!(
                    "outdated build_id {} != installed {}",
                    lease.build_id, current_devmap_build_id
                ));
            }
            if let (Some(resolved), Some(installed)) =
                (resolved_path.as_deref(), current_devmap_exe)
            {
                let lease_canon =
                    std::fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
                let inst_canon =
                    std::fs::canonicalize(installed).unwrap_or_else(|_| installed.to_path_buf());
                if lease_canon != inst_canon {
                    return Some(format!(
                        "running from {} instead of installed {}",
                        lease_canon.display(),
                        inst_canon.display()
                    ));
                }
            }
        }
        devmap_serve::lease::ROLE_DEVCOUNCIL_MCP => {
            if let (Some(resolved), Some(installed)) =
                (resolved_path.as_deref(), current_devcouncil_exe)
            {
                let lease_canon =
                    std::fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
                let inst_canon =
                    std::fs::canonicalize(installed).unwrap_or_else(|_| installed.to_path_buf());
                if lease_canon != inst_canon {
                    return Some(format!(
                        "running from {} instead of installed {}",
                        lease_canon.display(),
                        inst_canon.display()
                    ));
                }
            }
        }
        _ => {}
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Instant;

    #[test]
    fn missing_lease_dir_reports_explicit_warning() {
        let missing =
            std::env::temp_dir().join(format!("devmap-missing-lease-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let warning = stale_server_warning_in(&missing, "abc123", None, None, &|_| true)
            .expect("missing lease dir must not return silent clean");
        assert!(warning.contains("unavailable"), "{warning}");
        assert!(warning.contains("does not exist"), "{warning}");
    }

    #[test]
    fn lease_reader_reports_stale_servers_and_ignores_dead_leases_read_only() {
        let base = std::env::temp_dir().join(format!("devmap-lease-reader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let lease_dir = base.join("leases");
        std::fs::create_dir_all(&lease_dir).unwrap();

        let current_devmap = base.join("current-devmap");
        let old_devmap = base.join("old-devmap");
        let current_devcouncil = base.join("current-devcouncil");
        let old_devcouncil = base.join("old-devcouncil");
        for bin in [
            &current_devmap,
            &old_devmap,
            &current_devcouncil,
            &old_devcouncil,
        ] {
            std::fs::write(bin, b"bin").unwrap();
        }
        let current_devmap_canon = current_devmap.canonicalize().unwrap();
        let old_devmap_canon = old_devmap.canonicalize().unwrap();
        let current_devcouncil_canon = current_devcouncil.canonicalize().unwrap();
        let old_devcouncil_canon = old_devcouncil.canonicalize().unwrap();

        let write = |name: &str, rec: &devmap_serve::lease::ServerLeaseRecord| {
            std::fs::write(
                lease_dir.join(name),
                serde_json::to_string_pretty(rec).unwrap(),
            )
            .unwrap();
        };

        // 1. Live, up-to-date devmap mcp -> NOT stale.
        write(
            "devmap-mcp-1001.json",
            &devmap_serve::lease::ServerLeaseRecord {
                schema_version: 1,
                role: devmap_serve::lease::ROLE_DEVMAP_MCP.into(),
                pid: 1001,
                version: "0.2.5".into(),
                build_id: "newbuild1234".into(),
                launch_path: current_devmap_canon.display().to_string(),
                resolved_executable_path: current_devmap_canon.display().to_string(),
                started_at: "2026-12-09T20:00:00Z".into(),
                executable_size: None,
                executable_mtime_ns: None,
            },
        );
        // 2. Live, stale devmap serve (newly started host pinned to old binary path & old build_id).
        write(
            "devmap-serve-1002.json",
            &devmap_serve::lease::ServerLeaseRecord {
                schema_version: 1,
                role: devmap_serve::lease::ROLE_DEVMAP_SERVE.into(),
                pid: 1002,
                version: "0.2.5".into(),
                build_id: "oldbuild0000".into(),
                launch_path: old_devmap_canon.display().to_string(),
                resolved_executable_path: old_devmap_canon.display().to_string(),
                started_at: "2026-12-09T20:10:00Z".into(),
                executable_size: None,
                executable_mtime_ns: None,
            },
        );
        // 3. Live, stale devcouncil mcp pinned to old binary path.
        write(
            "devcouncil-mcp-1003.json",
            &devmap_serve::lease::ServerLeaseRecord {
                schema_version: 1,
                role: devmap_serve::lease::ROLE_DEVCOUNCIL_MCP.into(),
                pid: 1003,
                version: "0.2.5".into(),
                build_id: "olddc0000".into(),
                launch_path: old_devcouncil_canon.display().to_string(),
                resolved_executable_path: old_devcouncil_canon.display().to_string(),
                started_at: "2026-12-09T20:10:00Z".into(),
                executable_size: None,
                executable_mtime_ns: None,
            },
        );
        // 4. Dead lease -> ignored AND NOT deleted (strictly read-only!).
        let dead_path = lease_dir.join("devmap-mcp-9999.json");
        write(
            "devmap-mcp-9999.json",
            &devmap_serve::lease::ServerLeaseRecord {
                schema_version: 1,
                role: devmap_serve::lease::ROLE_DEVMAP_MCP.into(),
                pid: 9999,
                version: "0.2.5".into(),
                build_id: "deadbuild".into(),
                launch_path: old_devmap_canon.display().to_string(),
                resolved_executable_path: old_devmap_canon.display().to_string(),
                started_at: "2026-12-09T19:00:00Z".into(),
                executable_size: None,
                executable_mtime_ns: None,
            },
        );

        let warning = stale_server_warning_in(
            &lease_dir,
            "newbuild1234",
            Some(&current_devmap_canon),
            Some(&current_devcouncil_canon),
            &|pid| matches!(pid, 1001..=1003),
        )
        .expect("expected stale warning for pids 1002 and 1003");

        assert!(
            !warning.contains("1001"),
            "current live lease must not be flagged: {warning}"
        );
        assert!(
            warning.contains("devmap serve")
                && warning.contains("1002")
                && warning.contains("oldbuild0000"),
            "stale devmap serve must be reported: {warning}"
        );
        assert!(
            warning.contains("devcouncil mcp")
                && warning.contains("1003")
                && warning.contains("olddc0000"),
            "stale devcouncil mcp must be reported: {warning}"
        );
        assert!(
            !warning.contains("9999"),
            "dead lease must be ignored: {warning}"
        );
        assert!(
            dead_path.is_file(),
            "read-only lease reader must never delete dead lease files"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_path_discovery_userprofile_fallback_and_claude_project_mcp_servers() {
        let base =
            std::env::temp_dir().join(format!("devmap-win-claude-disc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin_dir = base.join("bin");
        let home_dir = base.join("userprofile");
        let repo_dir = base.join("myrepo");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();

        // 1. Windows PATH discovery finds devmap.exe.
        let win_exe = bin_dir.join("devmap.exe");
        std::fs::write(&win_exe, b"exe").unwrap();
        let found = find_devmap_binaries_on_path(bin_dir.as_os_str(), true);
        assert!(
            found.contains(&win_exe),
            "Windows PATH scan must match devmap.exe: {found:?}"
        );
        assert_eq!(
            resolve_on_path_in("devmap", bin_dir.as_os_str(), true),
            Some(win_exe.canonicalize().unwrap())
        );

        // 2. USERPROFILE fallback when HOME is unset.
        let home_from_userprofile = user_home_dir_from(&|key| match key {
            "USERPROFILE" => Some(home_dir.as_os_str().to_os_string()),
            _ => None,
        });
        assert_eq!(home_from_userprofile, Some(home_dir.clone()));

        // 3. Per-project `projects.<repo>.mcpServers` in ~/.claude.json.
        let claude_json = home_dir.join(".claude.json");
        let project_devmap = base.join("pinned-devmap");
        let project_devcouncil = base.join("pinned-devcouncil");
        std::fs::write(&project_devmap, b"dm").unwrap();
        std::fs::write(&project_devcouncil, b"dc").unwrap();
        std::fs::write(
            &claude_json,
            serde_json::json!({
                "projects": {
                    repo_dir.display().to_string(): {
                        "mcpServers": {
                            "devmap": {
                                "command": project_devmap.display().to_string(),
                                "args": ["mcp"]
                            },
                            "devcouncil": {
                                "command": project_devcouncil.display().to_string(),
                                "args": ["mcp"]
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let sites = host_mcp_config_sites(Some(&home_dir), &repo_dir);
        let claude_site = sites
            .iter()
            .find(|s| s.path == claude_json)
            .expect("claude global config site");
        let devmap_cmds = read_devmap_commands_from_site(claude_site);
        assert_eq!(devmap_cmds.len(), 1, "{devmap_cmds:?}");
        assert_eq!(devmap_cmds[0].1, project_devmap.display().to_string());

        let host_servers = host_mcp_servers_inventory_for(Some(&home_dir), &repo_dir);
        assert!(
            host_servers.iter().any(|row| {
                row["server"] == "devmap" && row["command"] == project_devmap.display().to_string()
            }),
            "host_mcp_servers must include per-project devmap: {host_servers:?}"
        );
        assert!(
            host_servers.iter().any(|row| {
                row["server"] == "devcouncil"
                    && row["command"] == project_devcouncil.display().to_string()
            }),
            "host_mcp_servers must include per-project devcouncil: {host_servers:?}"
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
}
