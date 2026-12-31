use serde_json::Value;
use std::process::Command;

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

#[test]
fn devmap_merge_queue_train_dry_run_json_prints_deterministic_eight_branch_trace() {
    let run_once = || {
        let out = Command::new(devmap_bin())
            .args(["merge-queue-train", "--dry-run", "--json"])
            .output()
            .expect("spawn devmap merge-queue-train");
        assert!(
            out.status.success(),
            "expected exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf-8 stdout")
    };

    let stdout_a = run_once();
    let stdout_b = run_once();
    assert_eq!(
        stdout_a, stdout_b,
        "dry-run JSON trace must be 100% deterministic across runs"
    );

    let doc: Value = serde_json::from_str(stdout_a.trim()).expect("valid JSON output");
    assert_eq!(doc["mode"], "dry_run");
    assert_eq!(doc["serial_baseline_runs"], 8);
    assert_eq!(doc["false_evictions"], 0);
    assert!(
        doc["gate_run_reduction_pct"].as_u64().unwrap_or(0) >= 40,
        "expected >= 40% reduction, got {doc}"
    );
    assert_eq!(doc["evicted_targets"], serde_json::json!(["branch-8-fail"]));
    let landed = doc["landed_targets"].as_array().expect("landed_targets");
    assert_eq!(landed.len(), 7);
    assert!(landed.iter().any(|v| v == "branch-2-flake"));
    let actions = doc["actions"].as_array().expect("actions array");
    assert!(!actions.is_empty());
}

#[test]
fn devmap_merge_queue_train_refuses_degraded_plan_unless_fifo_fallback() {
    let dir = std::env::temp_dir().join(format!(
        "devmap-mqt-degraded-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let plan_path = dir.join("degraded-plan.json");

    let mut report = devmap_query::MergeQueuePlanReport::degraded(
        &["b1".to_string(), "b2".to_string()],
        Some("base-deg".to_string()),
        "CSR sidecar missing",
    );
    report.recommended_order = vec!["b1".to_string(), "b2".to_string()];
    std::fs::write(&plan_path, serde_json::to_vec(&report).unwrap()).unwrap();

    // Without --fifo-fallback: must fail closed.
    let fail_out = Command::new(devmap_bin())
        .args([
            "merge-queue-train",
            "--dry-run",
            "--json",
            "--plan-file",
            plan_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn degraded check");
    assert!(
        !fail_out.status.success(),
        "degraded plan must fail closed without --fifo-fallback"
    );

    // With --fifo-fallback: must succeed sequentially.
    let ok_out = Command::new(devmap_bin())
        .args([
            "merge-queue-train",
            "--dry-run",
            "--json",
            "--fifo-fallback",
            "--plan-file",
            plan_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn fifo fallback");
    assert!(
        ok_out.status.success(),
        "fifo fallback must succeed, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let doc: Value = serde_json::from_slice(&ok_out.stdout).expect("valid JSON");
    assert_eq!(doc["config"]["max_speculative_batches"], 1);
    assert_eq!(doc["config"]["pfd"], 0);
    assert_eq!(doc["landed_targets"], serde_json::json!(["b1", "b2"]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn devmap_merge_queue_train_forge_sched_adapter_submits_land_priority_and_cancels_superseded() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "devmap-mqt-forge-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let log_file = dir.join("forge-sched.log");
    let fake_bin = dir.join("fake-forge-sched");
    let plan_path = dir.join("plan.json");

    let plan = devmap_query::MergeQueuePlanReport {
        index_state: devmap_query::IndexState::Ready,
        recovery_action: None,
        source_freshness: devmap_query::SourceFreshness::default(),
        status: "clean".to_string(),
        verified: true,
        csr_graph_available: true,
        csr_generation: Some(1),
        base_head_sha: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        degraded_reason: None,
        diagnostic_note: None,
        has_conflicts: Some(false),
        targets_requested: 3,
        targets_analyzed: 3,
        truncated: false,
        targets: Vec::new(),
        recommended_order: vec![
            "bad-1".to_string(),
            "good-2".to_string(),
            "good-3".to_string(),
        ],
        conflict_matrix: Vec::new(),
        advisory_links: Vec::new(),
        compatible_batches: vec![
            devmap_query::CompatibleBatch {
                batch_index: 0,
                targets: vec!["bad-1".to_string()],
                max_risk_score: 10,
                total_risk_score: 10,
            },
            devmap_query::CompatibleBatch {
                batch_index: 1,
                targets: vec!["good-2".to_string()],
                max_risk_score: 10,
                total_risk_score: 10,
            },
            devmap_query::CompatibleBatch {
                batch_index: 2,
                targets: vec!["good-3".to_string()],
                max_risk_score: 10,
                total_risk_score: 10,
            },
        ],
    };
    std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();

    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
STATE_DIR="{state_dir}"
LOG_FILE="{log_file}"
echo "$*" >> "$LOG_FILE"
cmd="$1"
shift
case "$cmd" in
  submit)
    has_land=0
    cum=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --priority)
          if [[ "$2" == "land" ]]; then has_land=1; fi
          shift 2
          ;;
        --env)
          if [[ "$2" == DEVMAP_CUMULATIVE_TARGETS=* ]]; then
            cum="${{2#DEVMAP_CUMULATIVE_TARGETS=}}"
          fi
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    if [[ "$has_land" -ne 1 ]]; then
      echo "missing --priority land" >&2
      exit 2
    fi
    n=0
    if [[ -f "$STATE_DIR/counter" ]]; then
      n=$(cat "$STATE_DIR/counter")
    fi
    n=$((n + 1))
    echo "$n" > "$STATE_DIR/counter"
    id="job-$n"
    echo "$cum" > "$STATE_DIR/$id.targets"
    echo "$id"
    ;;
  wait)
    id="$1"
    cum=$(cat "$STATE_DIR/$id.targets")
    if [[ "$id" == "job-3" ]]; then
      for _ in $(seq 1 40); do
        if [[ -f "$STATE_DIR/$id.cancelled" ]]; then
          exit 130
        fi
        sleep 0.05
      done
      exit 1
    fi
    if [[ "$id" == "job-2" ]]; then
      sleep 0.05
    fi
    if [[ "$cum" == *"bad-1"* ]]; then
      echo "deterministic failure in bad-1" >&2
      exit 1
    fi
    exit 0
    ;;
  cancel)
    id="$1"
    touch "$STATE_DIR/$id.cancelled"
    exit 0
    ;;
  *)
    echo "unknown cmd $cmd" >&2
    exit 2
    ;;
esac
"#,
        state_dir = state_dir.display(),
        log_file = log_file.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(devmap_bin())
        .args([
            "merge-queue-train",
            "--forge-sched-bin",
            fake_bin.to_str().unwrap(),
            "--plan-file",
            plan_path.to_str().unwrap(),
            "--repo",
            "devcouncil",
            "--account",
            "test-acct",
            "--gate-cmd",
            "cargo test",
            "--json",
        ])
        .output()
        .expect("spawn devmap merge-queue-train --forge-sched-bin");

    assert!(
        out.status.success(),
        "forge-sched adapter run failed, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["mode"], "forge_sched");
    assert_eq!(doc["evicted_targets"], serde_json::json!(["bad-1"]));
    assert_eq!(
        doc["landed_targets"],
        serde_json::json!(["good-2", "good-3"])
    );
    assert_eq!(doc["metrics"]["cancelled_jobs"], 1);

    let log_text = std::fs::read_to_string(&log_file).expect("read fake forge-sched log");
    assert!(
        log_text.contains("submit") && log_text.contains("--priority land"),
        "expected submit --priority land in log:\n{log_text}"
    );
    assert!(
        log_text.contains("cancel job-3"),
        "expected cancel job-3 for superseded speculative batch in log:\n{log_text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
