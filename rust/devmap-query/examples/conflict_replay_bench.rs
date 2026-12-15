//! Historical two-parent merge-commit replay benchmark for semantic conflict scoring.
//!
//! For each real two-parent merge commit `M` (parents `P1`, `P2`, merge-base `B`),
//! labels ground-truth merge breaks via `git merge-tree --write-tree P1 P2`
//! (textual merge conflict or non-trivial manual merge resolution where `M^{tree}`
//! differs from the auto-merged tree), builds a scratch DevMap store + CSR sidecar
//! at `B`, and times both baseline 1-hop (`scoring_enabled = false`) and tiered 2-hop
//! (`scoring_enabled = true`) `query_semantic_conflicts_with_scoring`.

use anyhow::{bail, Context, Result};
use devmap_query::{
    query_semantic_conflicts_with_scoring, ConflictSeverityTier, ConflictTierSummary,
};
use devmap_store::Store;
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Serialize)]
struct CommitReplayRecord {
    merge_sha: String,
    parent1: String,
    parent2: String,
    base_sha: String,
    subject: String,
    indexed_files: usize,
    textual_conflict: bool,
    semantic_resolution: bool,
    merge_break: bool,
    baseline_has_conflicts: bool,
    baseline_direct: usize,
    baseline_1hop: usize,
    baseline_latency_us: u64,
    scored_has_conflicts: bool,
    scored_direct: usize,
    scored_1hop: usize,
    scored_2hop: usize,
    scored_max_score: u64,
    scored_max_tier: Option<ConflictSeverityTier>,
    scored_min_distance: Option<u8>,
    scored_tier_summary: Option<ConflictTierSummary>,
    scored_budget_exhausted: bool,
    scored_latency_us: u64,
}

#[derive(Debug, Serialize)]
struct ReplayOutput {
    repo: String,
    commits_evaluated: usize,
    records: Vec<CommitReplayRecord>,
}

fn git_output(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {}", args.join(" ")))
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    let out = git_output(repo, args)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn is_source_file(path: &str) -> bool {
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "go" | "py" | "ts" | "tsx" | "js" | "jsx" | "c" | "cc" | "cpp" | "h" | "java"
    )
}

fn collect_base_files_for_index(
    repo: &Path,
    base_sha: &str,
    p1: &str,
    p2: &str,
    max_files: usize,
    max_diff_files: usize,
) -> Result<Vec<String>> {
    let d1 = git_stdout(repo, &["diff", "--name-only", base_sha, p1])?;
    let d2 = git_stdout(repo, &["diff", "--name-only", base_sha, p2])?;

    let changed_p1: BTreeSet<String> = d1
        .lines()
        .map(str::trim)
        .filter(|p| !p.is_empty() && is_source_file(p))
        .map(str::to_owned)
        .collect();
    let changed_p2: BTreeSet<String> = d2
        .lines()
        .map(str::trim)
        .filter(|p| !p.is_empty() && is_source_file(p))
        .map(str::to_owned)
        .collect();

    if changed_p1.is_empty() || changed_p2.is_empty() {
        return Ok(Vec::new());
    }
    if changed_p1.len() + changed_p2.len() > max_diff_files {
        return Ok(Vec::new());
    }

    // Prioritize files touched by BOTH parents so max_files never truncates direct overlaps.
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for p in changed_p1.intersection(&changed_p2) {
        if seen.insert(p.clone()) {
            ordered.push(p.clone());
        }
    }
    for p in changed_p1.iter().chain(changed_p2.iter()) {
        if ordered.len() >= max_files {
            break;
        }
        if seen.insert(p.clone()) {
            ordered.push(p.clone());
        }
    }
    let dirs: BTreeSet<String> = ordered
        .iter()
        .filter_map(|p| Path::new(p).parent())
        .map(|p| p.to_string_lossy().to_string())
        .filter(|d| !d.is_empty())
        .collect();

    if ordered.len() < max_files && !dirs.is_empty() {
        let mut args = vec!["ls-tree", "-r", "--name-only", base_sha, "--"];
        let dir_refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        args.extend(dir_refs);
        if let Ok(tree_out) = git_stdout(repo, &args) {
            for line in tree_out.lines().map(str::trim) {
                if ordered.len() >= max_files {
                    break;
                }
                if !line.is_empty() && is_source_file(line) && seen.insert(line.to_string()) {
                    ordered.push(line.to_string());
                }
            }
        }
    }

    Ok(ordered)
}

fn build_scratch_store_at_base(
    repo: &Path,
    base_sha: &str,
    files: &[String],
    scratch_db: &Path,
) -> Result<(Store, usize)> {
    let mut exts = Vec::new();
    for rel in files {
        let spec = format!("{base_sha}:{rel}");
        let Ok(out) = git_output(repo, &["show", &spec]) else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(src) = std::str::from_utf8(&out.stdout) else {
            continue;
        };
        exts.push(devmap_extract::extract_file(rel, src));
    }
    let indexed_count = exts.len();
    let store = Store::open(scratch_db)?;
    let repo_canon = repo.canonicalize()?;
    store.bind_repo_root(&repo_canon)?;
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts)?;
    let analysis = devmap_analyze::analyze(&exts, &res);
    store.save_generation_with_metadata(
        &exts,
        &res,
        &analysis,
        devmap_store::GenerationWriteOpts::default(),
        base_sha,
    )?;
    let _ = store.write_latest_csr_sidecar()?;
    Ok((store, indexed_count))
}

fn evaluate_ground_truth(repo: &Path, merge_sha: &str, p1: &str, p2: &str) -> Result<(bool, bool)> {
    let merge_tree = git_output(repo, &["merge-tree", "--write-tree", p1, p2])?;
    if !merge_tree.status.success() {
        return Ok((true, false));
    }
    let auto_tree = String::from_utf8_lossy(&merge_tree.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let actual_tree = git_stdout(repo, &["rev-parse", &format!("{merge_sha}^{{tree}}")])?
        .trim()
        .to_string();
    let semantic_resolution = !auto_tree.is_empty() && auto_tree != actual_tree;
    Ok((false, semantic_resolution))
}

fn main() -> Result<()> {
    let mut repo = PathBuf::from(".");
    let mut limit: usize = 60;
    let mut scan_merges: usize = 250;
    let mut max_files: usize = 80;
    let mut max_diff_files: usize = 80;
    let mut out_path: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--repo" => {
                repo = PathBuf::from(args.next().context("--repo requires a value")?);
            }
            "--limit" => {
                limit = args
                    .next()
                    .context("--limit requires a value")?
                    .parse()
                    .context("invalid --limit")?;
            }
            "--scan" => {
                scan_merges = args
                    .next()
                    .context("--scan requires a value")?
                    .parse()
                    .context("invalid --scan")?;
            }
            "--max-files" => {
                max_files = args
                    .next()
                    .context("--max-files requires a value")?
                    .parse()
                    .context("invalid --max-files")?;
            }
            "--max-diff-files" => {
                max_diff_files = args
                    .next()
                    .context("--max-diff-files requires a value")?
                    .parse()
                    .context("invalid --max-diff-files")?;
            }
            "--out" => {
                out_path = Some(PathBuf::from(
                    args.next().context("--out requires a value")?,
                ));
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    let log_out = git_stdout(
        &repo,
        &[
            "log",
            "--merges",
            "--min-parents=2",
            "--max-parents=2",
            &format!("-n{scan_merges}"),
            "--format=%H\t%P\t%s",
        ],
    )?;

    let scratch_root =
        std::env::temp_dir().join(format!("devmap-conflict-replay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch_root);
    std::fs::create_dir_all(&scratch_root)?;

    let mut records = Vec::new();
    for (idx, line) in log_out.lines().enumerate() {
        if records.len() >= limit {
            break;
        }
        let mut parts = line.splitn(3, '\t');
        let Some(merge_sha) = parts.next() else {
            continue;
        };
        let Some(parents_str) = parts.next() else {
            continue;
        };
        let subject = parts.next().unwrap_or("").to_string();
        let parents: Vec<&str> = parents_str.split_whitespace().collect();
        if parents.len() != 2 {
            continue;
        }
        let (p1, p2) = (parents[0], parents[1]);
        let Ok(base_sha_raw) = git_stdout(&repo, &["merge-base", p1, p2]) else {
            continue;
        };
        let base_sha = base_sha_raw.trim().to_string();
        if base_sha.is_empty() || base_sha == p1 || base_sha == p2 {
            continue;
        }

        let Ok(files) =
            collect_base_files_for_index(&repo, &base_sha, p1, p2, max_files, max_diff_files)
        else {
            continue;
        };
        if files.is_empty() {
            continue;
        }

        let (textual_conflict, semantic_resolution) =
            match evaluate_ground_truth(&repo, merge_sha, p1, p2) {
                Ok(pair) => pair,
                Err(_) => continue,
            };

        let scratch_db = scratch_root.join(format!("replay-{idx}.sqlite"));
        let Ok((store, indexed_files)) =
            build_scratch_store_at_base(&repo, &base_sha, &files, &scratch_db)
        else {
            let _ = std::fs::remove_file(&scratch_db);
            continue;
        };
        if indexed_files == 0 {
            drop(store);
            let _ = std::fs::remove_file(&scratch_db);
            continue;
        }

        let t0 = Instant::now();
        let baseline = query_semantic_conflicts_with_scoring(
            &repo,
            &store,
            p1,
            p2,
            Some(&base_sha),
            64,
            false,
        )?;
        let baseline_latency_us = t0.elapsed().as_micros() as u64;

        let t1 = Instant::now();
        let scored = query_semantic_conflicts_with_scoring(
            &repo,
            &store,
            p1,
            p2,
            Some(&base_sha),
            64,
            true,
        )?;
        let scored_latency_us = t1.elapsed().as_micros() as u64;

        let scored_max_score = scored
            .ranked_conflicts
            .first()
            .map(|c| c.score)
            .unwrap_or(0);
        let scored_max_tier = scored.ranked_conflicts.first().map(|c| c.tier);
        let scored_min_distance = scored.ranked_conflicts.iter().map(|c| c.distance).min();

        records.push(CommitReplayRecord {
            merge_sha: merge_sha.to_string(),
            parent1: p1.to_string(),
            parent2: p2.to_string(),
            base_sha,
            subject,
            indexed_files,
            textual_conflict,
            semantic_resolution,
            merge_break: textual_conflict || semantic_resolution,
            baseline_has_conflicts: baseline.has_conflicts.unwrap_or(false),
            baseline_direct: baseline.direct_dirty_node_overlap,
            baseline_1hop: baseline.caller_callee_linked_nodes,
            baseline_latency_us,
            scored_has_conflicts: scored.has_conflicts.unwrap_or(false),
            scored_direct: scored.direct_dirty_node_overlap,
            scored_1hop: scored.caller_callee_linked_nodes,
            scored_2hop: scored.caller_callee_2hop_linked_nodes,
            scored_max_score,
            scored_max_tier,
            scored_min_distance,
            scored_tier_summary: scored.tier_summary,
            scored_budget_exhausted: scored.traversal_budget_exhausted,
            scored_latency_us,
        });

        drop(store);
        let _ = std::fs::remove_file(&scratch_db);
        let _ = std::fs::remove_file(scratch_db.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(scratch_db.with_extension("sqlite-shm"));
    }

    let _ = std::fs::remove_dir_all(&scratch_root);

    let output = ReplayOutput {
        repo: repo.display().to_string(),
        commits_evaluated: records.len(),
        records,
    };
    let json = serde_json::to_string_pretty(&output)?;
    if let Some(path) = out_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &json)?;
    } else {
        println!("{json}");
    }
    Ok(())
}
