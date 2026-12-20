use std::path::Path;
use std::process::Command;

use devmap_extract::model::{ParseOutcome, SymbolKind};
use serde_json::{json, Map, Value};

use crate::cli::Cli;
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "Signatures")]
pub(crate) struct Args {
    /// Optional git revision (commit SHA or ref) to read files from via `git show <rev>:<path>`.
    /// When omitted, files are read from the working tree under the repository root.
    #[arg(long)]
    pub(crate) rev: Option<String>,
    /// Repository-relative file paths to extract AST symbol signatures for (repeatable).
    #[arg(long = "path", value_name = "PATH", required = true)]
    pub(crate) paths: Vec<String>,
}

fn validate_repo_path(p: &str) -> anyhow::Result<()> {
    if p.is_empty() || p.contains('\0') || p.contains('\\') || p.starts_with('/') {
        anyhow::bail!("invalid repository-relative path: {p:?}");
    }
    for part in p.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            anyhow::bail!("non-normalised repository-relative path: {p:?}");
        }
    }
    Ok(())
}

fn read_source(root: &Path, rev: Option<&str>, rel_path: &str) -> anyhow::Result<Option<String>> {
    if let Some(rev) = rev {
        if rev.is_empty() || rev.starts_with('-') || rev.contains('\0') || rev.contains('\n') {
            anyhow::bail!("invalid git revision: {rev:?}");
        }
        let spec = format!("{rev}:{rel_path}");
        let out = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "protocol.file.allow=never",
                "show",
                &spec,
            ])
            .output()?;
        if !out.status.success() {
            return Ok(None);
        }
        if out.stdout.contains(&0) {
            return Ok(None);
        }
        return Ok(String::from_utf8(out.stdout).ok());
    }
    let full = root.join(rel_path);
    let bytes = match std::fs::read(&full) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if bytes.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

fn parse_outcome_label(outcome: &ParseOutcome) -> &'static str {
    match outcome {
        ParseOutcome::Clean => "clean",
        ParseOutcome::Partial { .. } => "partial",
        ParseOutcome::Failed { .. } => "failed",
        ParseOutcome::Fallback { .. } => "fallback",
        ParseOutcome::Skipped { .. } => "skipped",
    }
}

pub(crate) fn extract_signatures_json(
    root: &Path,
    rev: Option<&str>,
    paths: &[String],
) -> anyhow::Result<Value> {
    let mut files = Vec::with_capacity(paths.len());
    for rel_path in paths {
        validate_repo_path(rel_path)?;
        let Some(source) = read_source(root, rev, rel_path)? else {
            files.push(json!({
                "path": rel_path,
                "language": "",
                "parse_outcome": "missing",
                "symbols": [],
            }));
            continue;
        };
        let ext = devmap_extract::extract_file(rel_path, &source);
        let outcome = parse_outcome_label(&ext.parse_outcome);
        let file_exact = if ext.parse_outcome == ParseOutcome::Clean {
            devmap_extract::file_exact_hash(rel_path, &source).map(|h| format!("{h:016x}"))
        } else {
            None
        };
        let mut syms: Vec<_> = ext
            .symbols
            .into_iter()
            .filter(|s| s.kind != SymbolKind::File)
            .collect();
        syms.sort_by(|a, b| {
            a.qualified_name
                .cmp(&b.qualified_name)
                .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
                .then_with(|| a.name.cmp(&b.name))
        });
        let sym_values: Vec<Value> = syms
            .into_iter()
            .map(|s| {
                let mut m = Map::new();
                m.insert("name".to_string(), Value::String(s.name));
                m.insert(
                    "qualified_name".to_string(),
                    Value::String(s.qualified_name),
                );
                m.insert(
                    "kind".to_string(),
                    Value::String(s.kind.as_str().to_string()),
                );
                if let Some(dh) = s.declaration_hash {
                    m.insert(
                        "declaration_hash".to_string(),
                        Value::String(format!("{dh:016x}")),
                    );
                }
                if let Some(bs) = s.body_signature {
                    m.insert(
                        "body_exact".to_string(),
                        Value::String(format!("{:016x}", bs.exact)),
                    );
                    m.insert("body_nodes".to_string(), Value::from(bs.nodes));
                }
                Value::Object(m)
            })
            .collect();

        let mut file_obj = Map::new();
        file_obj.insert("path".to_string(), Value::String(rel_path.clone()));
        file_obj.insert("language".to_string(), Value::String(ext.language));
        file_obj.insert(
            "parse_outcome".to_string(),
            Value::String(outcome.to_string()),
        );
        if let Some(fe) = file_exact {
            file_obj.insert("file_exact".to_string(), Value::String(fe));
        }
        file_obj.insert("symbols".to_string(), Value::Array(sym_values));
        files.push(Value::Object(file_obj));
    }
    Ok(json!({ "files": files }))
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let root =
        std::path::absolute(cli.root_hint()).unwrap_or_else(|_| cli.root_hint().to_path_buf());
    let report = extract_signatures_json(&root, args.rev.as_deref(), &args.paths)?;
    if cli.json {
        emit_json(cli, &report)?;
    } else if let Some(files) = report["files"].as_array() {
        for f in files {
            outln!(
                "{} ({}, {}): {} symbol(s)",
                f["path"].as_str().unwrap_or(""),
                f["language"].as_str().unwrap_or(""),
                f["parse_outcome"].as_str().unwrap_or(""),
                f["symbols"].as_array().map_or(0, Vec::len),
            );
        }
    }
    Ok(())
}
