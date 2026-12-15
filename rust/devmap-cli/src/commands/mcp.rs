use std::path::PathBuf;

use crate::claude;
use crate::cli::Cli;
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "Mcp")]
pub(crate) struct Args {
    /// Serve MCP 2.0 (protocol 2026-07-28) over HTTP on this address
    /// instead of speaking stdio.
    ///
    /// That revision is not reachable over stdio at all: its requests are
    /// self-contained POSTs carrying their own protocol version, and the
    /// `initialize` handshake every stdio client uses tops out at
    /// 2025-11-25. This flag is the only way to reach it.
    ///
    /// Defaults to loopback when given a bare port. A code index is a map of
    /// a private repository, so binding it to a routable interface publishes
    /// that map — do that deliberately or not at all.
    #[arg(long, value_name = "ADDR")]
    pub(crate) http: Option<String>,

    /// Print the MCP server entry an agent host needs, and exit.
    ///
    /// Creates nothing and starts nothing — the same contract as
    /// `serve --print-socket-path`, and for the same reason: a second
    /// implementation of "how do I reach this server" living in a host's
    /// config generator can disagree with this binary, and the disagreement
    /// is invisible from either side. This is the authority.
    ///
    /// The emitted `command` is this executable's own absolute path, not the
    /// bare name `devmap`. A host config that says `devmap` works only when
    /// something already put it on PATH, which on a fresh machine is exactly
    /// what has not happened.
    #[arg(long)]
    pub(crate) print_config: bool,

    /// Which tools to serve: `all` (the default) or `core`, the navigation
    /// tools the agent guide names plus `devmap_status`.
    ///
    /// A host that defers tool schemas still puts every tool's name in each
    /// session's prompt, so a smaller set is a smaller prompt. The Dev Map
    /// plugin sets `DEVMAP_MCP_TOOLS=core` in its server entry; the `devmap`
    /// CLI answers every question either way.
    #[arg(long, value_enum, env = "DEVMAP_MCP_TOOLS", default_value_t = Tools::All)]
    pub(crate) tools: Tools,

    /// Let a server pinned with `--root` answer the three workspace tools
    /// (`devmap_workspace_search`, `devmap_workspace_links`,
    /// `devmap_federate_impact`), which read every repository the pinned
    /// repository's own untracked registry lists.
    ///
    /// Off by default: a pinned registration otherwise answers for its one
    /// repository and nothing else. An unpinned server answers the workspace
    /// tools without this flag.
    #[arg(long)]
    pub(crate) workspace_tools: bool,

    /// Opt in to MCP symbol-edit write tools (`devmap_replace_symbol_body`,
    /// `devmap_insert_after_symbol`, `devmap_rename_symbol`,
    /// `devmap_safe_delete_symbol`). Disabled by default (fail-closed).
    #[arg(long, env = "DEVMAP_MCP_ALLOW_WRITES", default_value_t = false)]
    pub(crate) allow_writes: bool,

    /// Glob pattern(s) of repository-relative paths allowed for MCP symbol-edit
    /// writes when `--allow-writes` is enabled. When omitted, all non-secret
    /// repository paths are eligible unless matched by `--write-deny`.
    #[arg(
        long = "write-allow",
        env = "DEVMAP_MCP_WRITE_ALLOW",
        value_delimiter = ','
    )]
    pub(crate) write_allow: Vec<String>,

    /// Glob pattern(s) of repository-relative paths denied for MCP symbol-edit
    /// writes. Deny always wins over allow; secret paths and `.git`/`.devmap`
    /// are unconditionally denied.
    #[arg(
        long = "write-deny",
        env = "DEVMAP_MCP_WRITE_DENY",
        value_delimiter = ','
    )]
    pub(crate) write_deny: Vec<String>,
}

/// `--tools`: see [`devmap_serve::mcp::ToolSet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Tools {
    All,
    Core,
}

impl From<Tools> for devmap_serve::mcp::ToolSet {
    fn from(tools: Tools) -> Self {
        match tools {
            Tools::All => Self::All,
            Tools::Core => Self::Core,
        }
    }
}

pub(crate) async fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        http,
        print_config,
        tools,
        workspace_tools,
        allow_writes,
        write_allow,
        write_deny,
    } = args;
    // Nothing but JSON-RPC frames may reach stdout on this transport.
    // `main` installs the tracing subscriber before this match, and
    // `FmtSubscriber::builder()` writes to stdout by default — see the
    // `.with_writer(std::io::stderr)` there, which this transport
    // depends on and which `--json` output depended on already.
    if *print_config {
        // Before the store is touched: this must create no file and open
        // no database, so it can be run against a repository that has
        // never been indexed — which is when a user configures a host.
        // The same resolution plugin and integrate use: an in-repository build
        // is refused here too rather than printed as a config to paste.
        let executable = claude::reachable_command(
            &std::env::current_exe()?,
            None,
            claude::cwd_repository()?.as_deref(),
        )?;
        // One owner for "how do I reach this server": the plugin bundle
        // calls the same builder, so a host configured from one cannot
        // point at a different server than a host configured from the
        // other. It also refuses a non-UTF-8 path rather than writing
        // `display()`'s replacement characters into a `command` that
        // then names no file on disk.
        //
        // Global registration: no `--db`. The server resolves the store
        // from MCP roots/list, then cwd. Passing `--db` only when the
        // flag was explicit keeps legacy per-project configs working.
        let entry = claude::mcp_entry(&executable, cli.db.as_deref(), http.as_deref())?;
        emit_json(
            cli,
            &serde_json::json!({"mcpServers": {claude::MCP_SERVER_NAME: entry}}),
        )?;
        return Ok(());
    }

    // Global registration: resolve from MCP roots/list and cwd. An
    // explicit `--root` is a pin (not folded into cwd), so a per-project
    // registration keeps answering that repository when other tabs'
    // roots also have stores.
    let cwd = std::env::current_dir()
        .ok()
        .unwrap_or_else(|| PathBuf::from("."));
    let write_policy = if *allow_writes {
        let allow = if write_allow.is_empty() {
            vec!["**".to_string()]
        } else {
            write_allow.clone()
        };
        devmap_serve::WritePolicy::new(allow, write_deny.clone())
    } else {
        devmap_serve::WritePolicy::disabled()
    };
    let slot = std::sync::Arc::new(
        devmap_serve::StoreSlot::resolving(cli.db.clone(), cwd, cli.root.clone())
            .with_tool_set((*tools).into())
            .with_workspace_tools(*workspace_tools)
            .with_write_policy(write_policy),
    );
    match http {
        Some(address) => {
            // A bare port means loopback. Spelling the default out here
            // rather than accepting "8080" as 0.0.0.0 is the difference
            // between serving one machine and serving a network.
            let address = claude::normalize_http_address(address);
            let parsed: std::net::SocketAddr = address.parse().map_err(|err| {
                anyhow::anyhow!("could not parse --http address '{address}': {err}")
            })?;
            devmap_serve::serve_http(slot, parsed).await?;
        }
        None => devmap_serve::serve_stdio(slot).await?,
    }
    Ok(())
}
