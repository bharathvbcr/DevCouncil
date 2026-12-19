//! `dc-parity` — unified cross-repository schema parity verifier.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use dc_parity::{DEFAULT_APP_PATH, DEFAULT_TIMEOUT_MS, Options, run_parity, run_vendor_check};
use dc_proc::cli::{collect_args, version_object, wants_version};

const COMPONENT_ID: &str = "dc-parity";
const IDENTITY: &str = "dc-parity";

fn usage() -> String {
    format!(
        "\
dc-parity — Verify DevCouncil schema parity across manifests, vendored crates, git pins, and installed binaries.

Usage:
  dc-parity [options]

Options:
  --json                   Emit machine-readable JSON
  --source-only            Check source manifests, vendored crates, pins, and contracts only (skip binary probes)
  --vendor-check           Check Waylode vendored devmap schemas (store, extract, lease) against devmap CLI
  --allow-missing-cli      With --vendor-check, pass when devmap is not installed
  --devcouncil <path>      Path to DevCouncil checkout
  --waylode <path>         Path to Waylode/GitPulse checkout
  --manvi <path>           Path to Manvi checkout
  --jarvis <path>          Path to Jarvis checkout
  --app <path>             Path to Waylode.app bundle (default {DEFAULT_APP_PATH})
  --timeout <ms>           Per-server MCP handshake timeout in ms (default {DEFAULT_TIMEOUT_MS})
  --devmap-bin <path>      Override devmap binary path
  --dcstore-bin <path>     Override dcstore binary path
  --dcverify-bin <path>    Override dcverify binary path
  --dcgrep-bin <path>      Override dcgrep binary path
  --waylode-mcp-bin <path> Override waylode-mcp binary path
  --version, -V, -v        Print version JSON
  --help, -h               Show this message

Exit codes:
  0  every present check matches
  1  one or more checks are stale or unverifiable
  2  usage or unreadable local files"
    )
}

fn main() -> ExitCode {
    let args = match collect_args() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("FAIL: {err}");
            return ExitCode::from(2);
        }
    };

    if wants_version(&args) {
        let json = version_object(COMPONENT_ID, IDENTITY, env!("CARGO_PKG_VERSION"), &[]);
        println!("{json}");
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }

    let mut json = false;
    let mut vendor_check = false;
    let mut allow_missing_cli = false;
    let mut opts = Options::default();

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next_val = |flag: &str, idx: &mut usize| -> Result<String, String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };

        let res: Result<(), String> = match arg {
            "--json" => {
                json = true;
                Ok(())
            }
            "--source-only" => {
                opts.source_only = true;
                Ok(())
            }
            "--vendor-check" => {
                vendor_check = true;
                Ok(())
            }
            "--allow-missing-cli" => {
                allow_missing_cli = true;
                Ok(())
            }
            "--devcouncil" => {
                next_val(arg, &mut i).map(|v| opts.devcouncil = Some(PathBuf::from(v)))
            }
            "--waylode" => next_val(arg, &mut i).map(|v| opts.waylode = Some(PathBuf::from(v))),
            "--manvi" => next_val(arg, &mut i).map(|v| opts.manvi = Some(PathBuf::from(v))),
            "--jarvis" => next_val(arg, &mut i).map(|v| opts.jarvis = Some(PathBuf::from(v))),
            "--app" => next_val(arg, &mut i).map(|v| opts.app = PathBuf::from(v)),
            "--timeout" => next_val(arg, &mut i).and_then(|v| {
                v.parse::<u64>()
                    .ok()
                    .filter(|&ms| ms > 0)
                    .map(|ms| opts.timeout = Duration::from_millis(ms))
                    .ok_or_else(|| {
                        "--timeout takes a positive whole number of milliseconds".to_string()
                    })
            }),
            "--devmap-bin" => {
                next_val(arg, &mut i).map(|v| opts.devmap_bin = Some(PathBuf::from(v)))
            }
            "--dcstore-bin" => {
                next_val(arg, &mut i).map(|v| opts.dcstore_bin = Some(PathBuf::from(v)))
            }
            "--dcverify-bin" => {
                next_val(arg, &mut i).map(|v| opts.dcverify_bin = Some(PathBuf::from(v)))
            }
            "--dcgrep-bin" => {
                next_val(arg, &mut i).map(|v| opts.dcgrep_bin = Some(PathBuf::from(v)))
            }
            "--waylode-mcp-bin" => {
                next_val(arg, &mut i).map(|v| opts.waylode_mcp_bin = Some(PathBuf::from(v)))
            }
            other => Err(format!("unknown option {other:?}")),
        };

        if let Err(err) = res {
            eprintln!("FAIL: {err}\n");
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
        i += 1;
    }

    if vendor_check {
        let (report, code) = run_vendor_check(&opts, allow_missing_cli);
        if json {
            println!(
                "{}",
                serde_json::to_string(&report).expect("VendorCheckReport must serialize")
            );
        } else if let Some(err) = &report.error {
            eprintln!("FAIL: {err}");
        } else if !report.cli.available {
            let reason = report.cli.reason.as_deref().unwrap_or("unavailable");
            if allow_missing_cli {
                println!(
                    "OK: vendored schema {} (extract {}, lease {}); CLI unavailable ({reason}) — allowed",
                    report.vendored_schemas.store,
                    report.vendored_schemas.extract,
                    report.vendored_schemas.lease
                );
            } else {
                eprintln!(
                    "FAIL: vendored schema {} (extract {}, lease {}); CLI unavailable ({reason})",
                    report.vendored_schemas.store,
                    report.vendored_schemas.extract,
                    report.vendored_schemas.lease
                );
                eprintln!("Install `devmap` or pass --allow-missing-cli");
            }
        } else if report.ok {
            println!(
                "OK: vendored schemas (store {}, extract {}, lease {}) match CLI ({})",
                report.vendored_schemas.store,
                report.vendored_schemas.extract,
                report.vendored_schemas.lease,
                report.cli.version_line.as_deref().unwrap_or("")
            );
        } else {
            eprintln!(
                "FAIL: vendored schemas (store {}, extract {}, lease {}) disagree with CLI (store {:?}, extract {:?}, lease {:?}) ({})",
                report.vendored_schemas.store,
                report.vendored_schemas.extract,
                report.vendored_schemas.lease,
                report.cli.expected,
                report.cli.extract,
                report.cli.lease,
                report.cli.version_line.as_deref().unwrap_or("")
            );
            eprintln!("Re-vendor from DevCouncil: GITPULSE_DEVCOUNCIL_ROOT=… bun run vendor");
        }
        return ExitCode::from(code);
    }

    let report = run_parity(&opts);
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("ParityReport must serialize")
        );
    } else {
        let dc_label = report.devcouncil.as_deref().unwrap_or("compiled-in");
        println!(
            "DevCouncil writes {} ({dc_label})\n",
            report.owner.summary_line()
        );
        let width = report
            .rows
            .iter()
            .map(|r| r.reader.len())
            .max()
            .unwrap_or(0);
        for row in &report.rows {
            println!(
                "  {:<width$}  {:<12}  {}",
                row.reader,
                row.verdict.as_str(),
                row.detail
            );
        }
        println!("\n{}", report.summary);
    }

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
