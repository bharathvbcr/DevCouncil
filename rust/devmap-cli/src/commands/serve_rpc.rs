//! Versioned framed stdio RPC server (`devmap serve-rpc`) built on `dc_proc::stdio_rpc`.
//!
//! Exposes all 27+ `devmap` commands over the unified `dc-stdio-rpc/1` framing
//! and startup version handshake while preserving identical `--json` output
//! (including unchanged `build` results) and keeping stdout strictly owned by
//! the framed RPC stream.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use clap::Args as ClapArgs;
use dc_proc::stdio_rpc::{RpcOutcome, ServerInfo, DEFAULT_MAX_FRAME_BYTES};

use crate::cli::Cli;

/// Default wall-clock ceiling for one served `devmap` command invocation.
const COMMAND_DEADLINE: Duration = Duration::from_secs(300);

/// Maximum stdout bytes captured from a single served `devmap` invocation.
const COMMAND_STDOUT_CAP: usize = DEFAULT_MAX_FRAME_BYTES;

/// Maximum stderr bytes captured from a single served `devmap` invocation.
const COMMAND_STDERR_CAP: usize = 64 * 1024;

/// All 27+ `devmap` methods advertised in the `READY` handshake.
pub(crate) const RPC_METHODS: &[&str] = &[
    "build",
    "status",
    "search",
    "ask",
    "deps",
    "impact",
    "neighbors",
    "trace",
    "dead",
    "skeleton",
    "suspects",
    "blast",
    "explore",
    "literals",
    "doc-drift",
    "affected",
    "preview",
    "clones",
    "manifest",
    "freshness",
    "paths",
    "history",
    "snapshots",
    "integrate",
    "skills",
    "agents",
    "version",
];

#[derive(ClapArgs)]
pub(crate) struct Args {}

pub(crate) fn run(cli: &Cli, _args: &Args) -> anyhow::Result<()> {
    dc_proc::stdio_rpc::install_secret_safe_panic_hook("devmap");
    let exe = std::env::current_exe()
        .map_err(|err| anyhow::anyhow!("resolving current devmap executable: {err}"))?;
    let default_root = cli.root.clone();
    let default_db = cli.db.clone();

    let info = ServerInfo {
        component: "devmap",
        component_version: env!("CARGO_PKG_VERSION"),
        capabilities: &["framed-rpc", "json-commands"],
        methods: RPC_METHODS,
    };

    let code = dc_proc::stdio_rpc::serve_stdio(&info, DEFAULT_MAX_FRAME_BYTES, |req| {
        dispatch_rpc(&exe, default_root.as_deref(), default_db.as_deref(), req)
    });
    if code != std::process::ExitCode::SUCCESS {
        std::process::exit(2);
    }
    Ok(())
}

fn dispatch_rpc(
    exe: &std::path::Path,
    default_root: Option<&std::path::Path>,
    default_db: Option<&std::path::Path>,
    req: &dc_proc::stdio_rpc::RpcRequest,
) -> RpcOutcome {
    let method = req.method.as_str();
    if matches!(method, "serve" | "serve-rpc" | "mcp") {
        return RpcOutcome::err(
            "invalid_request",
            format!("{method:?} cannot be nested inside serve-rpc"),
        );
    }
    if !RPC_METHODS.contains(&method) {
        return RpcOutcome::err(
            "unknown_method",
            format!("unknown devmap RPC method {method:?}"),
        );
    }

    let stdin_bytes = match req.stdin_bytes() {
        Ok(bytes) => bytes,
        Err(msg) => return RpcOutcome::err("invalid_request", msg),
    };

    let mut cmd = Command::new(exe);
    cmd.arg("--json");
    if let Some(root) = default_root {
        cmd.arg("--root").arg(root);
    }
    if let Some(db) = default_db {
        cmd.arg("--db").arg(db);
    }
    cmd.arg(method);
    cmd.args(&req.args);
    if let Some(cwd) = &req.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    if !stdin_bytes.is_empty() {
        cmd.stdin(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return RpcOutcome::err(
                    "command_failed",
                    format!("spawning devmap {method}: {err}"),
                );
            }
        };
        if let Some(mut child_stdin) = child.stdin.take() {
            let _ = child_stdin.write_all(&stdin_bytes);
        }
        let output = match child.wait_with_output() {
            Ok(out) => out,
            Err(err) => {
                return RpcOutcome::err(
                    "command_failed",
                    format!("waiting for devmap {method}: {err}"),
                );
            }
        };
        if output.stdout.len() > COMMAND_STDOUT_CAP {
            return RpcOutcome::err(
                "command_failed",
                format!("devmap {method} output exceeded {COMMAND_STDOUT_CAP} bytes"),
            );
        }
        return classify_output(
            method,
            output.status.success(),
            &output.stdout,
            &output.stderr,
        );
    }

    match dc_proc::run_bounded(
        &mut cmd,
        dc_proc::Bounds {
            deadline: COMMAND_DEADLINE,
            stdout_cap: COMMAND_STDOUT_CAP,
            stderr_cap: COMMAND_STDERR_CAP,
        },
    ) {
        Ok(captured) => {
            if captured.stdout_truncated {
                return RpcOutcome::err(
                    "command_failed",
                    format!("devmap {method} output exceeded {COMMAND_STDOUT_CAP} bytes"),
                );
            }
            classify_output(
                method,
                captured.status.success(),
                &captured.stdout,
                &captured.stderr,
            )
        }
        Err(err) => RpcOutcome::err("command_failed", err.to_string()),
    }
}

fn classify_output(method: &str, success: bool, stdout: &[u8], stderr: &[u8]) -> RpcOutcome {
    let stdout_str = String::from_utf8_lossy(stdout);
    let trimmed = stdout_str.trim();

    if !trimmed.is_empty() {
        let mut stream =
            serde_json::Deserializer::from_str(trimmed).into_iter::<serde_json::Value>();
        if let Some(Ok(parsed)) = stream.next() {
            let rendered = serde_json::to_string(&parsed).unwrap_or_else(|_| trimmed.to_string());
            if success {
                return RpcOutcome::Ok(rendered);
            }
            // Commands like `integrate --check` exit non-zero when check_ok is
            // false while printing the structured report first (followed by an
            // error line). Preserve that report as an Ok outcome.
            if parsed.get("check_ok").is_some() {
                return RpcOutcome::Ok(rendered);
            }
            if let Some(err_msg) = parsed.get("error").and_then(|v| v.as_str()) {
                return RpcOutcome::err("command_failed", err_msg.to_string());
            }
            return RpcOutcome::Ok(rendered);
        }
    }

    if success {
        return RpcOutcome::Ok("{}".to_string());
    }
    let stderr_str = String::from_utf8_lossy(stderr).trim().to_string();
    let msg = if !stderr_str.is_empty() {
        stderr_str
    } else {
        format!("devmap {method} failed without JSON output")
    };
    RpcOutcome::err("command_failed", msg)
}
