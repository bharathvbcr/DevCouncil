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

    /// Which tools to serve: `core` (the default, matching
    /// `protocols/devmap/tools.v1.json`) or `all` (every `devmap_*` tool).
    ///
    /// A host that defers tool schemas still puts every tool's name in each
    /// session's prompt, so a smaller set is a smaller prompt. Pass `--tools all`
    /// or set `DEVMAP_MCP_TOOLS=all` to serve all tools; the `devmap` CLI answers
    /// every question either way.
    #[arg(long, value_enum, env = "DEVMAP_MCP_TOOLS", default_value_t = Tools::Core)]
    pub(crate) tools: Tools,

    /// Let a server pinned with `--root` answer the five workspace tools
    /// (`devmap_workspace_search`, `devmap_workspace_links`,
    /// `devmap_federate_impact`, `devmap_workspace_clones`,
    /// `devmap_workspace_dead`), which read every repository the pinned
    /// repository's own untracked registry lists.
    ///
    /// Off by default: a pinned registration otherwise answers for its one
    /// repository and nothing else. An unpinned server answers the workspace
    /// tools without this flag.
    #[arg(long)]
    pub(crate) workspace_tools: bool,

    /// How much of an answer to send: `compact` (the default) or `full`.
    ///
    /// `compact` is for a model: caller rows carry the line to open, lists stop
    /// where `budget` really runs out, and a caveat is said once. `full` sends
    /// what the CLI prints, for a program that decides from the lists.
    #[arg(long, value_enum, env = "DEVMAP_MCP_ANSWERS", default_value_t = Answers::Compact)]
    pub(crate) answers: Answers,
}

/// `--answers`: see [`devmap_serve::StoreSlot::with_full_answers`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Answers {
    Compact,
    Full,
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
        answers,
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
        // Global registration: no `--db` or `--root`. The server resolves the
        // store from MCP roots/list, then cwd. Forward `--db` (taking
        // precedence over `--root`) or `--root` when explicit, append
        // `--workspace-tools`, and forward `DEVMAP_MCP_TOOLS` (and
        // `DEVMAP_MCP_ANSWERS=full` when full answers mode is selected) via
        // `env` for stdio configs so `--print-config` matches live
        // `devmap mcp` startup.
        let mut entry = match (http.as_deref(), cli.db.as_deref(), cli.root.as_deref()) {
            (None, None, Some(root)) => claude::mcp_entry_with_root(&executable, root, None)?,
            _ => claude::mcp_entry(&executable, cli.db.as_deref(), http.as_deref())?,
        };
        if http.is_none() {
            if let Some(object) = entry.as_object_mut() {
                if *workspace_tools {
                    if let Some(args) = object
                        .get_mut("args")
                        .and_then(serde_json::Value::as_array_mut)
                    {
                        args.push(serde_json::Value::String("--workspace-tools".to_string()));
                    }
                }
                let tools_env = match tools {
                    Tools::Core => "core",
                    Tools::All => "all",
                };
                let mut env = serde_json::Map::new();
                env.insert(
                    "DEVMAP_MCP_TOOLS".to_string(),
                    serde_json::Value::String(tools_env.to_string()),
                );
                if *answers == Answers::Full {
                    env.insert(
                        "DEVMAP_MCP_ANSWERS".to_string(),
                        serde_json::Value::String("full".to_string()),
                    );
                }
                object.insert("env".to_string(), serde_json::Value::Object(env));
            }
        }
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
    let slot = std::sync::Arc::new(
        devmap_serve::StoreSlot::resolving(cli.db.clone(), cwd, cli.root.clone())
            .with_tool_set((*tools).into())
            .with_workspace_tools(*workspace_tools)
            .with_full_answers(*answers == Answers::Full),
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn mcp_command_defaults_to_core_toolset() {
        let parsed = crate::cli::Cli::try_parse_from(["devmap", "mcp"]).expect("parse devmap mcp");
        match parsed.command {
            crate::cli::Commands::Mcp(args) => {
                if std::env::var_os("DEVMAP_MCP_TOOLS").is_none() {
                    assert_eq!(args.tools, Tools::Core);
                    assert_eq!(
                        devmap_serve::mcp::ToolSet::from(args.tools),
                        devmap_serve::mcp::ToolSet::Core
                    );
                }
            }
            _ => panic!("expected Mcp subcommand"),
        }
    }

    #[test]
    fn mcp_command_accepts_explicit_tools_all() {
        let parsed = crate::cli::Cli::try_parse_from(["devmap", "mcp", "--tools", "all"])
            .expect("parse devmap mcp --tools all");
        match parsed.command {
            crate::cli::Commands::Mcp(args) => {
                assert_eq!(args.tools, Tools::All);
                assert_eq!(
                    devmap_serve::mcp::ToolSet::from(args.tools),
                    devmap_serve::mcp::ToolSet::All
                );
            }
            _ => panic!("expected Mcp subcommand"),
        }
    }
}
