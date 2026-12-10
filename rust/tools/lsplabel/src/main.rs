//! `lsplabel`: multi-language LSP ground-truth oracle for DevMap accuracy.

use std::io::Write;
use std::process::ExitCode;

use lsplabel::cli::{parse, Command, USAGE};
use lsplabel::registry::ORACLE_SERVERS;
use lsplabel::server::label_checkout;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse(&args) {
        Ok(cmd) => cmd,
        Err(why) => {
            eprintln!("lsplabel: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match command {
        Command::ListServers => {
            let encoded = serde_json::to_string_pretty(ORACLE_SERVERS)
                .expect("ORACLE_SERVERS serializes to JSON");
            println!("{encoded}");
            ExitCode::SUCCESS
        }
        Command::Run(options) => match execute(&options) {
            Ok(cut_short) if cut_short.is_empty() => ExitCode::SUCCESS,
            Ok(cut_short) => {
                for why in cut_short {
                    eprintln!("lsplabel: partial run: {why}");
                }
                ExitCode::from(3)
            }
            Err(why) => {
                eprintln!("lsplabel: {why}");
                ExitCode::from(1)
            }
        },
    }
}

fn execute(options: &lsplabel::cli::Options) -> Result<Vec<String>, String> {
    let outcome = label_checkout(&options.root, &options.language, &options.config)?;
    if !outcome.report.balances() {
        return Err(format!(
            "internal: report buckets do not sum to sites_enumerated: {:?}",
            outcome.report
        ));
    }
    let encoded = outcome.labels.encode().map_err(|e| e.to_string())?;
    match &options.out {
        Some(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::write(path, &encoded).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        None => std::io::stdout()
            .write_all(&encoded)
            .map_err(|e| e.to_string())?,
    }
    let report = serde_json::to_string_pretty(&outcome.report).map_err(|e| e.to_string())?;
    if let Some(path) = &options.report {
        std::fs::write(path, format!("{report}\n"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if let Some(path) = &options.trace {
        let mut lines = outcome.trace.join("\n");
        lines.push('\n');
        std::fs::write(path, lines).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    eprintln!("{report}");
    Ok(outcome.report.cut_short())
}
