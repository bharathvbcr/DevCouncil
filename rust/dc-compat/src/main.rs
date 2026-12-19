//! `dc-compat` CLI — standalone compatibility verifier over JSON-on-stdio.

use std::io::Read;
use std::process::ExitCode;

use dc_compat::{
    manifest_digest, run_check, CheckRequest, COMPONENT_ID, MAX_REQUEST_BYTES, PROTOCOL_VERSION,
};
use dc_proc::cli::{collect_args, quote, version_object, wants_version};

const HELP_TEXT: &str = "\
dc-compat — canonical binary compatibility verifier over JSON-on-stdio

Usage:
  dc-compat [COMMAND]

Commands:
  check      Verify companion binaries (reads one JSON CheckRequest on stdin; default)
  version    Print build version, protocol_version, and manifest_digest JSON (--version, -V, -v, version)
  help       Print this help message (--help, -h, help)";

fn main() -> ExitCode {
    match run() {
        Ok(json) => {
            dc_proc::respond!("{json}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            dc_proc::respond!(
                "{{\"ok\":false,\"error\":{}}}",
                serde_json::to_string(&message)
                    .unwrap_or_else(|_| "\"error message was not renderable\"".to_string())
            );
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<String, String> {
    let args = collect_args()?;
    if wants_version(&args) {
        let protocol_version = PROTOCOL_VERSION.to_string();
        let digest = quote(&manifest_digest());
        return Ok(version_object(
            COMPONENT_ID,
            COMPONENT_ID,
            env!("CARGO_PKG_VERSION"),
            &[
                ("protocol_version", &protocol_version),
                ("manifest_digest", &digest),
            ],
        ));
    }

    match args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => Ok(HELP_TEXT.to_string()),
        Some("check") | None => {
            let mut raw = String::new();
            let read = std::io::stdin()
                .take(MAX_REQUEST_BYTES + 1)
                .read_to_string(&mut raw)
                .map_err(|e| format!("could not read request from stdin: {e}"))?;
            if read as u64 > MAX_REQUEST_BYTES {
                return Err(format!("request exceeds {MAX_REQUEST_BYTES}-byte limit"));
            }
            if raw.trim().is_empty() {
                return Err("no request on stdin".to_string());
            }
            let req: CheckRequest = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid CheckRequest JSON: {e}"))?;
            let resp = run_check(&req)?;
            serde_json::to_string(&resp)
                .map_err(|e| format!("could not serialize CheckResponse: {e}"))
        }
        Some(other) => Err(format!(
            "unknown command {other:?} (check, --version, -V, -v, version, --help, -h, help)"
        )),
    }
}
