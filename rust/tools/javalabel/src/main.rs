//! `javalabel` writes the Java half of a DevMap accuracy labels file using
//! JDK `javac` semantic resolution (`jdk.compiler` `JavacTask` + `Trees`).
//!
//! Exit codes: 0 complete · 1 could not label · 2 usage · 3 partial run.

use std::io::Write;
use std::process::ExitCode;

use javalabel::cli::{parse, USAGE};
use javalabel::shim::{check_prerequisites, label_checkout};
use rustlabel::labels::DeadLabel;
use rustlabel::server::with_dead;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&args) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("javalabel: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match execute(&options) {
        Ok(cut_short) if cut_short.is_empty() => ExitCode::SUCCESS,
        Ok(cut_short) => {
            for why in cut_short {
                eprintln!("javalabel: partial run: {why}");
            }
            ExitCode::from(3)
        }
        Err(why) => {
            eprintln!("javalabel: {why}");
            ExitCode::from(1)
        }
    }
}

fn execute(options: &javalabel::cli::Options) -> Result<Vec<String>, String> {
    let dead: Vec<DeadLabel> = match &options.dead {
        Some(path) => {
            let raw =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => Vec::new(),
    };
    if let Some(bad) = dead.iter().find(|d| d.language != "java") {
        return Err(format!(
            "-dead holds a {} row ({}); this oracle writes java labels only",
            bad.language, bad.id
        ));
    }
    check_prerequisites(&options.config)?;
    let outcome = label_checkout(&options.root, &options.config)?;
    if !outcome.report.balances() {
        return Err(format!(
            "internal: the report's buckets do not add up to the sites enumerated: {:?}",
            outcome.report
        ));
    }
    let labels = with_dead(outcome.labels, dead);
    let encoded = labels.encode().map_err(|e| e.to_string())?;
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
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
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
