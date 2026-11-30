//! `tslabel` writes the TypeScript half of a DevMap accuracy labels file: what
//! the TypeScript checker says every in-repo call, `new`, JSX tag and function
//! reference in a checkout binds to.
//!
//! It is the oracle the corpus record is scored against
//! (`rust/devmap-analyze/tests/real_corpus_accuracy.rs` reads the output as
//! `<checkout>/.devmap-accuracy/labels.json`). The labels name private paths
//! and symbols, so for a private corpus they are written beside it, never into
//! this repository.
//!
//! ```text
//! npm ci --prefix rust/tools/tslabel/shim
//! cargo run -p devmap-tslabel --release -- -root <checkout> [-dead <dead.json>] \
//!   -o <labels.json> -report <report.json>
//! ```
//!
//! Exit codes: 0 labelled every file it meant to (the report says how many
//! sites went unanswered) · 1 it could not label (no node, no pinned compiler,
//! a tsconfig the checker cannot read) · 2 usage · 3 a partial run: the
//! deadline passed, `-max-sites` was reached or the shim stopped partway. On 3
//! every output is still written, and stderr says why.

use std::io::Write;
use std::process::ExitCode;

use rustlabel::labels::DeadLabel;
use rustlabel::server::with_dead;
use tslabel::cli::{parse, USAGE};
use tslabel::shim::{check_prerequisites, label_checkout};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&args) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("tslabel: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match execute(&options) {
        Ok(cut_short) if cut_short.is_empty() => ExitCode::SUCCESS,
        Ok(cut_short) => {
            for why in cut_short {
                eprintln!("tslabel: partial run: {why}");
            }
            ExitCode::from(3)
        }
        Err(why) => {
            eprintln!("tslabel: {why}");
            ExitCode::from(1)
        }
    }
}

/// Labels the checkout and writes every output, then returns
/// [`tslabel::run::Report::cut_short`]: empty when every file was labelled.
fn execute(options: &tslabel::cli::Options) -> Result<Vec<String>, String> {
    let dead: Vec<DeadLabel> = match &options.dead {
        Some(path) => {
            let raw =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => Vec::new(),
    };
    if let Some(bad) = dead.iter().find(|d| d.language != "typescript") {
        return Err(format!(
            "-dead holds a {} row ({}); this oracle writes typescript labels only",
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
