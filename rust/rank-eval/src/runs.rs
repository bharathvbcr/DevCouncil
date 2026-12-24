//! Query and run files, and the `dcgrep rank` runner.
//!
//! Queries: `{"id","query","relevant":[paths],"source"}` (`relevant` is absent
//! in an unlabelled questions file). Runs: `{"id","ranked":[paths]}`, one line
//! per query. Every arm, including the dense ones that are produced elsewhere,
//! writes the run format and is scored by the same code.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

pub struct QueryRow {
    pub id: String,
    pub query: String,
    pub relevant: Vec<String>,
}

pub fn read_queries(path: &Path) -> Result<Vec<QueryRow>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let v: Value =
            serde_json::from_str(line).map_err(|e| format!("{}:{}: {e}", path.display(), n + 1))?;
        let id = v["id"]
            .as_str()
            .ok_or_else(|| format!("{}:{}: no id", path.display(), n + 1))?;
        let query = v["query"]
            .as_str()
            .ok_or_else(|| format!("{}:{}: no query", path.display(), n + 1))?;
        let relevant = v["relevant"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        out.push(QueryRow {
            id: id.into(),
            query: query.into(),
            relevant,
        });
    }
    Ok(out)
}

pub fn read_run(path: &Path) -> Result<BTreeMap<String, Vec<String>>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = BTreeMap::new();
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let v: Value =
            serde_json::from_str(line).map_err(|e| format!("{}:{}: {e}", path.display(), n + 1))?;
        let id = v["id"]
            .as_str()
            .ok_or_else(|| format!("{}:{}: no id", path.display(), n + 1))?;
        let ranked = v["ranked"]
            .as_array()
            .ok_or_else(|| format!("{}:{}: no ranked list", path.display(), n + 1))?
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or("ranked entry is not a string")
            })
            .collect::<Result<Vec<_>, _>>()?;
        if out.insert(id.to_string(), ranked).is_some() {
            return Err(format!("{}: duplicate id {id}", path.display()));
        }
    }
    Ok(out)
}

pub fn write_run(path: &Path, rows: &[(String, Vec<String>)]) -> Result<(), String> {
    let mut text = String::new();
    for (id, ranked) in rows {
        text.push_str(&json!({"id": id, "ranked": ranked}).to_string());
        text.push('\n');
    }
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Run `dcgrep rank` for one query and return the ranked paths.
pub fn dcgrep_rank(
    bin: &Path,
    root: &Path,
    query: &str,
    max_results: usize,
) -> Result<Vec<String>, String> {
    let mut child = Command::new(bin)
        .arg("rank")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let request = json!({"query": query, "root": root, "max_results": max_results}).to_string();
    child
        .stdin
        .take()
        .ok_or("no stdin")?
        .write_all(request.as_bytes())
        .map_err(|e| format!("write request: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("wait: {e}"))?;
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("dcgrep rank output for {query:?}: {e}"))?;
    if v["ok"] != json!(true) {
        return Err(format!("dcgrep rank refused {query:?}: {v}"));
    }
    Ok(v["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f["path"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// Summary telemetry collected while running a DevMap retrieval arm.
#[derive(Debug, Default, Clone)]
pub struct RunTelemetry {
    pub latencies_ms: Vec<f64>,
    pub tokens_used: Vec<u64>,
    pub focal_counts: Vec<usize>,
    pub neighbor_counts: Vec<usize>,
    pub budget_exhausted: usize,
    pub csr_used: usize,
}

impl RunTelemetry {
    pub fn print_summary(&self, arm: &str) {
        if self.latencies_ms.is_empty() {
            return;
        }
        let mut sorted = self.latencies_ms.clone();
        sorted.sort_by(f64::total_cmp);
        let p50 = sorted[(sorted.len() - 1) / 2];
        let p95 = sorted[((sorted.len() - 1) as f64 * 0.95).round() as usize];
        let mean_ms = sorted.iter().sum::<f64>() / sorted.len() as f64;
        if self.tokens_used.is_empty() {
            eprintln!(
                "rank-eval {arm}: n={} latency mean={mean_ms:.1}ms p50={p50:.1}ms p95={p95:.1}ms",
                sorted.len()
            );
        } else {
            let mean_tok =
                self.tokens_used.iter().sum::<u64>() as f64 / self.tokens_used.len() as f64;
            let mean_focal = self.focal_counts.iter().sum::<usize>() as f64
                / self.focal_counts.len().max(1) as f64;
            let mean_nbr = self.neighbor_counts.iter().sum::<usize>() as f64
                / self.neighbor_counts.len().max(1) as f64;
            eprintln!(
                "rank-eval {arm}: n={} latency mean={mean_ms:.1}ms p50={p50:.1}ms p95={p95:.1}ms tokens_mean={mean_tok:.0} focal_mean={mean_focal:.1} neighbors_mean={mean_nbr:.1} budget_exhausted={} csr_used={}",
                sorted.len(),
                self.budget_exhausted,
                self.csr_used,
            );
        }
    }
}

fn push_unique(out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, path: &str) {
    if !path.is_empty() && seen.insert(path.to_string()) {
        out.push(path.to_string());
    }
}

/// Extract ordered deduplicated file paths from `devmap ask --json` or `devmap ask --evidence --json`.
pub fn parse_devmap_ask_paths(v: &Value, evidence: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if evidence {
        let ranked = v["ranked_files"]
            .as_array()
            .filter(|arr| !arr.is_empty())
            .or_else(|| v["files"].as_array());
        if let Some(files) = ranked {
            for f in files {
                if let Some(p) = f["file_path"].as_str() {
                    push_unique(&mut out, &mut seen, p);
                }
            }
        }
    } else if let Some(items) = v["items"].as_array() {
        for item in items {
            if let Some(p) = item["file_path"].as_str() {
                push_unique(&mut out, &mut seen, p);
            }
        }
    }
    out
}

/// Extract ordered deduplicated file paths from `devmap context-pack --json`
/// (focal symbols first in rank order, followed by neighbor skeletons in hop/rank order).
pub fn parse_context_pack_paths(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(focal) = v["focal"].as_array() {
        for sym in focal {
            if let Some(p) = sym["file_path"].as_str() {
                push_unique(&mut out, &mut seen, p);
            }
        }
    }
    if let Some(neighbors) = v["neighbors"].as_array() {
        for sym in neighbors {
            if let Some(p) = sym["file_path"].as_str() {
                push_unique(&mut out, &mut seen, p);
            }
        }
    }
    out
}

/// The query goes last, after `--`: a commit subject may itself start with `--`.
fn ask_rank_command(bin: &Path, db: &Path, query: &str, budget: u32, evidence: bool) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(["--no-daemon", "--no-freshness-walk", "--json", "--db"])
        .arg(db)
        .arg("ask")
        .args(["--budget", &budget.to_string()]);
    if evidence {
        cmd.arg("--evidence");
    }
    cmd.arg("--").arg(query);
    cmd
}

/// The query goes last, after `--`, for the same reason as [`ask_rank_command`].
#[allow(clippy::too_many_arguments)]
fn context_pack_command(
    bin: &Path,
    db: &Path,
    query: &str,
    budget: u32,
    max_hops: u32,
    max_nodes: usize,
    focal_count: usize,
    min_confidence: f32,
) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env("DEVMAP_EXP_CONTEXT_PACK", "1")
        .args(["--no-daemon", "--no-freshness-walk", "--json", "--db"])
        .arg(db)
        .arg("context-pack")
        .args([
            "--budget",
            &budget.to_string(),
            "--max-hops",
            &max_hops.to_string(),
            "--max-nodes",
            &max_nodes.to_string(),
            "--focal-count",
            &focal_count.to_string(),
            "--min-confidence",
            &format!("{min_confidence}"),
            "--",
        ])
        .arg(query);
    cmd
}

/// Run `devmap ask` (or `devmap ask --evidence`) for one query and return ranked file paths.
pub fn devmap_ask_rank(
    bin: &Path,
    db: &Path,
    query: &str,
    budget: u32,
    evidence: bool,
    telemetry: &mut RunTelemetry,
) -> Result<Vec<String>, String> {
    let started = std::time::Instant::now();
    let mut cmd = ask_rank_command(bin, db, query, budget, evidence);
    let out = cmd
        .output()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    telemetry
        .latencies_ms
        .push(started.elapsed().as_secs_f64() * 1000.0);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "devmap ask failed for {query:?} (exit {:?}): {stderr}",
            out.status.code()
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("devmap ask JSON for {query:?}: {e}"))?;
    Ok(parse_devmap_ask_paths(&v, evidence))
}

/// Run `devmap context-pack` with `DEVMAP_EXP_CONTEXT_PACK=1` for one query and return ranked file paths.
#[allow(clippy::too_many_arguments)]
pub fn devmap_context_pack_rank(
    bin: &Path,
    db: &Path,
    query: &str,
    budget: u32,
    max_hops: u32,
    max_nodes: usize,
    focal_count: usize,
    min_confidence: f32,
    telemetry: &mut RunTelemetry,
) -> Result<Vec<String>, String> {
    let started = std::time::Instant::now();
    let out = context_pack_command(
        bin,
        db,
        query,
        budget,
        max_hops,
        max_nodes,
        focal_count,
        min_confidence,
    )
    .output()
    .map_err(|e| format!("{}: {e}", bin.display()))?;
    telemetry
        .latencies_ms
        .push(started.elapsed().as_secs_f64() * 1000.0);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "devmap context-pack failed for {query:?} (exit {:?}): {stderr}",
            out.status.code()
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("devmap context-pack JSON for {query:?}: {e}"))?;
    if let Some(toks) = v["tokens_used"].as_u64() {
        telemetry.tokens_used.push(toks);
    }
    telemetry
        .focal_counts
        .push(v["focal"].as_array().map_or(0, Vec::len));
    telemetry
        .neighbor_counts
        .push(v["neighbors"].as_array().map_or(0, Vec::len));
    if v["omissions"]["budget_exhausted"] == json!(true) {
        telemetry.budget_exhausted += 1;
    }
    if v["omissions"]["csr_used"] == json!(true) {
        telemetry.csr_used += 1;
    }
    Ok(parse_context_pack_paths(&v))
}

/// Extract ranked, deduplicated repo-relative file paths from `devmap ask --evidence --json` stdout.
pub fn parse_devmap_ask_evidence(stdout: &[u8]) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_slice(stdout)
        .map_err(|e| format!("invalid devmap ask --evidence --json output: {e}"))?;
    let files = v["ranked_files"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .or_else(|| v["files"].as_array())
        .ok_or_else(|| "devmap ask --evidence --json output missing \"files\" array".to_string())?;
    let mut out = Vec::with_capacity(files.len());
    let mut seen = std::collections::HashSet::new();
    for entry in files {
        if let Some(raw) = entry["file_path"].as_str() {
            let path = raw.strip_prefix("./").unwrap_or(raw).to_string();
            if seen.insert(path.clone()) {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// Run `devmap ask --evidence --json` for one query and return the ranked file paths.
pub fn devmap_ask(
    bin: &Path,
    root: &Path,
    query: &str,
    budget: Option<u32>,
    min_confidence: Option<f32>,
) -> Result<Vec<String>, String> {
    let mut cmd = Command::new(bin);
    cmd.arg("--root")
        .arg(root)
        .arg("--no-daemon")
        .arg("--no-freshness-walk")
        .arg("--progress")
        .arg("never")
        .arg("ask")
        .arg("--evidence")
        .arg("--json");
    if let Some(b) = budget {
        cmd.arg("--budget").arg(b.to_string());
    }
    if let Some(mc) = min_confidence {
        cmd.arg("--min-confidence").arg(mc.to_string());
    }
    cmd.arg("--").arg(query);
    let out = cmd
        .output()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "devmap ask --evidence failed for {query:?} (status {}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_devmap_ask_evidence(&out.stdout)
        .map_err(|e| format!("devmap ask output for {query:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_starting_with_dashes_is_passed_after_the_option_terminator() {
        let (bin, db) = (Path::new("devmap"), Path::new("devmap.sqlite"));
        let query = "--evidence is ignored by the daemon";
        for cmd in [
            ask_rank_command(bin, db, query, 4000, false),
            ask_rank_command(bin, db, query, 4000, true),
            context_pack_command(bin, db, query, 4000, 2, 64, 5, 1.0),
        ] {
            let args: Vec<_> = cmd.get_args().collect();
            assert_eq!(args[args.len() - 2..], ["--", query], "{args:?}");
            assert!(args.contains(&std::ffi::OsStr::new("--budget")), "{args:?}");
        }
    }

    #[test]
    fn parse_devmap_ask_and_context_pack_dedup_in_rank_order() {
        let ask_val = json!({
            "items": [
                {"file_path": "a.rs"},
                {"file_path": "a.rs"},
                {"file_path": "b.rs"}
            ]
        });
        assert_eq!(
            parse_devmap_ask_paths(&ask_val, false),
            vec!["a.rs", "b.rs"]
        );

        let evidence_val = json!({
            "files": [
                {"file_path": "x.rs"},
                {"file_path": "y.rs"}
            ]
        });
        assert_eq!(
            parse_devmap_ask_paths(&evidence_val, true),
            vec!["x.rs", "y.rs"]
        );

        let pack_val = json!({
            "focal": [
                {"file_path": "focal1.rs"},
                {"file_path": "focal1.rs"},
                {"file_path": "focal2.rs"}
            ],
            "neighbors": [
                {"file_path": "focal2.rs"},
                {"file_path": "nbr1.rs"}
            ]
        });
        assert_eq!(
            parse_context_pack_paths(&pack_val),
            vec!["focal1.rs", "focal2.rs", "nbr1.rs"]
        );
    }

    #[test]
    fn parse_devmap_ask_evidence_extracts_ranked_files_and_deduplicates() {
        let payload = br#"{
            "files": [
                {"file_path": "rust/dc-grep/src/lexical.rs", "role": "implementation", "score": 9.5, "units": []},
                {"file_path": "./rust/dc-grep/src/index.rs", "role": "implementation", "score": 4.2, "units": []},
                {"file_path": "rust/dc-grep/src/lexical.rs", "role": "implementation", "score": 3.0, "units": []}
            ],
            "shown": 2,
            "hidden": 0,
            "total": 2,
            "truncated": false
        }"#;
        let ranked = parse_devmap_ask_evidence(payload).expect("valid payload");
        assert_eq!(
            ranked,
            vec!["rust/dc-grep/src/lexical.rs", "rust/dc-grep/src/index.rs"]
        );
    }

    #[test]
    fn parse_devmap_ask_evidence_handles_empty_files() {
        let payload = br#"{"files": [], "shown": 0, "hidden": 0, "total": 0, "truncated": false}"#;
        let ranked = parse_devmap_ask_evidence(payload).expect("empty files ok");
        assert!(ranked.is_empty());
    }

    #[test]
    fn parse_devmap_ask_evidence_rejects_missing_files_field() {
        let err = parse_devmap_ask_evidence(br#"{"ok": true}"#).unwrap_err();
        assert!(err.contains("missing \"files\" array"));
    }

    #[test]
    fn parse_devmap_ask_prefers_untruncated_ranked_files_when_present() {
        let payload = br#"{
            "files": [
                {"file_path": "a.rs", "role": "implementation", "score": 1.0, "units": []}
            ],
            "ranked_files": [
                {"file_path": "a.rs", "role": "implementation", "score": 1.0, "top_symbols": ["foo"]},
                {"file_path": "b.rs", "role": "implementation", "score": 0.8, "top_symbols": ["bar"]},
                {"file_path": "c.rs", "role": "test", "score": 0.5, "top_symbols": ["test_bar"]}
            ],
            "shown": 1,
            "hidden": 2,
            "total": 3,
            "truncated": true
        }"#;
        let ranked = parse_devmap_ask_evidence(payload).expect("valid payload");
        assert_eq!(ranked, vec!["a.rs", "b.rs", "c.rs"]);

        let v: Value = serde_json::from_slice(payload).unwrap();
        assert_eq!(
            parse_devmap_ask_paths(&v, true),
            vec!["a.rs", "b.rs", "c.rs"]
        );
    }
}
