# Study: per-repo tree-ensemble change-risk scoring (`DEVMAP_EXP_CHANGE_RISK`)

- **Study ID**: `change-risk-scoring`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CHANGE_RISK` (environment variable; `1|true|yes|on` enables it; off by default)
- **Code references**: `rust/devmap-query/src/change_risk.rs`, `rust/devmap-query/src/merge_queue.rs`, `benchmarks/change-risk/{extract_dataset.py,model.py,metrics.py,run_benchmark.py,test_change_risk.py}`
- **Status**: `iterate`
- **Owning loop**: `devmap-query`

## Pre-stated hypothesis

A lightweight per-repository gradient-boosted decision-tree ensemble (depth $\le 3$, capped at $\le 64$ trees, stored in a compact JSON sidecar `change-risk-model.v1.json` and evaluated in pure Rust) trained on historical commit features (`blast_radius`, `call_fan_in`, `touched_symbols`, `hot_file_overlap`, `total_body_nodes`, `file_churn`, `prior_fix_density`, `prior_revert_density`, `diff_dispersion`, and `diff_loc`) predicts historical bug-introducing or reverted commits better than both a diff-size baseline (`diff_loc`) and the current hardcoded `rust/devmap-query/src/merge_queue.rs:L647-L659` and `rust/devmap-analyze/src/graph_intel.rs:L547-L570` formulas, measured by PR-AUC and Recall@20% LOC effort across Rust (`BurntSushi/ripgrep`), Go (`uber-go/zap`), and TypeScript (`colinhacks/zod`).

## Refuting result

The approach is refuted (and must not be adopted as default) if the per-repo tree ensemble fails to beat the diff-size baseline with a paired bootstrap 95% confidence interval excluding zero (2,000 resamples, fixed seed `20261217`) on PR-AUC and Recall@20% LOC effort across repeated rolling temporal splits on `BurntSushi/ripgrep`, `uber-go/zap`, and `colinhacks/zod`, or if release-build p95 inference latency exceeds 250 ms per commit or offline fitting exceeds bounded `dc-regress` history limits (`COMMIT_CAP = 2,000`).

## Baseline comparison

### Experimental setup

- **Corpus**: Pinned external non-owner repositories from `benchmarks/accuracy/corpus.json` (`BurntSushi/ripgrep@3e85c6c`, `uber-go/zap@4892335`, `colinhacks/zod@3202ced`). Owner repositories (`GitPulse`, `DevCouncil`, `Manvi`, `Portfolio-VBCR`) are excluded by `validate_non_owner_repo`.
- **Execution guardrails**: Offline, clean detached worktrees (`GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_GLOBAL=/dev/null`, `CARGO_NET_OFFLINE=true`, `GOPROXY=off`, `NO_PROXY=*`), bounded history (`COMMIT_CAP = 2,000`), bounded `git blame --line-porcelain` (`BLAME_DEADLINE = 20s`, `BLAME_OUTPUT_CAP = 32 MiB`), and merge commits refused (`parents > 1`).
- **Temporal evaluation & leakage prevention**: 5 expanding-window rolling temporal splits per repository (40%, 50%, 60%, 70%, 80% chronological prefixes; 15% future test window; 1,915 pooled out-of-sample commit evaluations, 430 labeled defects). Training labels are strictly masked by `first_fix_timestamp < split_timestamp` so future fixes never leak into training folds.
- **Cold-start guard**: Folds with `< 30` labeled historical fix commits report degraded cold-start status and fall back to the existing heuristic scorer.
- **Bootstrap**: 2,000 paired bootstrap resamples, fixed seed `20261217`.

### Per-repository and pooled arm performance

| Repository | Commits (Defects) | GBDT PR-AUC | Diff-Size PR-AUC | `merge_queue.rs` PR-AUC | `graph_intel.rs` PR-AUC | Linear PR-AUC | GBDT R@20%LOC | Diff-Size R@20%LOC | `merge_queue.rs` R@20%LOC | `graph_intel.rs` R@20%LOC | Linear R@20%LOC |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `BurntSushi/ripgrep` (Rust) | 968 (156) | 0.3643 | **0.4775** | 0.3134 | 0.3298 | 0.2427 | **0.0800** | 0.0100 | 0.0300 | 0.0200 | 0.0100 |
| `uber-go/zap` (Go) | 447 (99) | 0.3237 | **0.4565** | 0.3407 | 0.3594 | 0.3922 | **0.2297** | 0.0541 | 0.0946 | 0.1081 | 0.0946 |
| `colinhacks/zod` (TS) | 1,137 (344) | 0.5554 | **0.5887** | 0.5253 | 0.5172 | 0.5394 | 0.0312 | 0.0117 | 0.0234 | **0.1445** | 0.0742 |
| **Pooled (1,915 test evals)** | **2,552 (599)** | **0.4048** | **0.5232** | **0.4470** | **0.4421** | **0.4466** | **0.0930** | **0.0070** | **0.0791** | **0.1186** | **0.0140** |

### Paired bootstrap 95% confidence intervals (`GBDT - baseline`, 2,000 resamples, seed `20261217`)

| Slice | Comparison | PR-AUC Diff (95% CI) | PR-AUC Clears 0? | Recall@20% LOC Diff (95% CI) | R@20%LOC Clears 0? |
|---|---|---:|:---:|---:|:---:|
| `ripgrep` | GBDT vs Diff-Size | `-0.1132` (`[-0.1840, -0.0399]`) | No | `+0.0700` (`[+0.0200, +0.1386]`) | **Yes** |
| `ripgrep` | GBDT vs `merge_queue.rs` | `+0.0509` (`[-0.0436, +0.1470]`) | No | `+0.0500` (`[-0.0645, +0.1171]`) | No |
| `ripgrep` | GBDT vs Linear Ablation | `+0.1216` (`[+0.0235, +0.2159]`) | **Yes** | `+0.0700` (`[-0.0306, +0.1346]`) | No |
| `zap` | GBDT vs Diff-Size | `-0.1328` (`[-0.2346, -0.0237]`) | No | `+0.1757` (`[+0.0147, +0.2603]`) | **Yes** |
| `zap` | GBDT vs `merge_queue.rs` | `-0.0170` (`[-0.1083, +0.0671]`) | No | `+0.1351` (`[+0.0000, +0.2319]`) | No |
| `zap` | GBDT vs Linear Ablation | `-0.0684` (`[-0.1749, +0.0437]`) | No | `+0.1351` (`[+0.0000, +0.2500]`) | No |
| `zod` | GBDT vs Diff-Size | `-0.0333` (`[-0.0769, +0.0095]`) | No | `+0.0195` (`[+0.0037, +0.0458]`) | **Yes** |
| `zod` | GBDT vs `merge_queue.rs` | `+0.0301` (`[-0.0150, +0.0777]`) | No | `+0.0078` (`[-0.0484, +0.0320]`) | No |
| `zod` | GBDT vs Linear Ablation | `+0.0159` (`[-0.0354, +0.0656]`) | No | `-0.0430` (`[-0.1102, +0.0000]`) | No |
| **Pooled** | **GBDT vs Diff-Size** | **`-0.1184` (`[-0.1612, -0.0755]`)** | **No** | **`+0.0860` (`[+0.0439, +0.1414]`)** | **Yes** |
| **Pooled** | **GBDT vs `merge_queue.rs`** | **`-0.0422` (`[-0.0825, +0.0014]`)** | **No** | **`+0.0140` (`[-0.0235, +0.0728]`)** | **No** |
| **Pooled** | **GBDT vs `graph_intel.rs`** | **`-0.0373` (`[-0.0831, +0.0059]`)** | **No** | **`-0.0256` (`[-0.0675, +0.0248]`)** | **No** |
| **Pooled** | **GBDT vs Linear Ablation** | **`-0.0418` (`[-0.0877, +0.0042]`)** | **No** | **`+0.0791` (`[-0.0234, +0.1340]`)** | **No** |

### Overfitting, cold-start, sidecar size, and latency diagnostics

| Repository | Cold-Start Folds | Mean Train PR-AUC | Mean Test PR-AUC | Overfitting Gap (Train - Test) | Extraction Wall | Mean / Max Fold Fit | Sidecar Size |
|---|---:|---:|---:|---:|---:|---:|---:|
| `BurntSushi/ripgrep` | 0 / 5 (0.0%) | 0.6525 | 0.4175 | `+0.2350` | 18.14 s | 386.9 ms / 535.7 ms | 49,588 B |
| `uber-go/zap` | 1 / 5 (20.0%) | 0.7327 | 0.3979 | `+0.3348` | 2.85 s | 163.2 ms / 259.6 ms | 46,606 B |
| `colinhacks/zod` | 0 / 5 (0.0%) | 0.6916 | 0.5697 | `+0.1219` | 58.85 s | 691.6 ms / 1,263.6 ms | 52,373 B |
| **Overall** | **1 / 15 (6.7%)** | — | — | **`+0.1219` to `+0.3348`** | **2.9–58.9 s** | **0.16–1.26 s** | **46.6–52.4 KiB** |

- **Rust release-build inference latency** (`cargo test -p devmap-query --no-default-features --release --lib change_risk::tests::release_inference_latency_under_budget -- --nocapture`, worst-case 64 depth-3 trees, $n = 1{,}000$):
  - **p50**: `50.67 µs` (`0.051 ms`)
  - **p95**: `76.23 µs` (`0.076 ms`) — **3,279x under the 250 ms budget**
  - **p99**: `174.00 µs` (`0.174 ms`)

### Key diagnostic findings

1. **Latency and storage budgets are easily met**: Pure-Rust tree evaluation adds `< 0.1 ms` at p95 and sidecars are ~50 KiB (well under the 512 KiB cap). Offline extraction + fitting completes in 3–59 s within `COMMIT_CAP = 2,000`.
2. **Recall@20% LOC effort beats diff-size on all 3 repos**: Because `diff_loc` ranks the largest commits first, it exhausts the 20% LOC review budget on 1–2 oversized commits (pooled Recall@20% LOC `0.0070`). GBDT clears zero against `diff_loc` on every repository (`+0.0860` pooled, 95% CI `[+0.0439, +0.1414]`), though `graph_intel.rs` hotspot scoring achieves higher pooled Recall@20% LOC (`0.1186`) without any per-repo training.
3. **PR-AUC refutes the per-repo GBDT hypothesis**: Per-repo GBDTs overfit small SZZ-labeled commit windows (`+0.12` to `+0.33` train-minus-test PR-AUC gap, especially on `zap` with 447 commits and 20% cold-start rate) and lose to raw `diff_loc` on PR-AUC across all three repositories (`-0.1184` pooled, 95% CI `[-0.1612, -0.0755]`). They also fail to clear zero against `merge_queue.rs`, `graph_intel.rs`, or the linear ablation on pooled PR-AUC or Recall@20% LOC.

## Decision

**Status: `iterate` (do not adopt; retain behind `DEVMAP_EXP_CHANGE_RISK` off by default, and retire to `drop` unless the next effort-normalized / cross-repo iteration clears both gates).**

The first-trial evidence refutes adopting per-repo GBDT ensembles as the default merge-queue risk scorer: although release-build inference (`76.23 µs` p95) and Recall@20% LOC vs. diff-size (`+0.0860`, CI `[+0.0439, +0.1414]`) pass, the model overfits small per-repo histories (`+0.12` to `+0.33` train-test PR-AUC gap), fails to beat `diff_size` on PR-AUC (`-0.1184`, CI `[-0.1612, -0.0755]`), and does not justify its training/sidecar complexity over the existing `merge_queue.rs` and `graph_intel.rs` heuristics.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (`rust/devmap-query/src/change_risk.rs`, `rust/devmap-query/src/merge_queue.rs`).
- **Current contract & guardrails**:
  - `DEVMAP_EXP_CHANGE_RISK` remains **off by default**. When unset, `plan_merge_queue` performs zero sidecar I/O and emits byte-identical JSON and CLI/PR-gate output (`merge_queue_plan.rs`, `dedup.go`).
  - Blocking PR gate verdicts in `backend/go_orchestrator/devcouncil/prgate/evaluate.go` are untouched, and no trained repo-specific weights are committed into release artifacts.
  - Cold-start repositories (`labeled_fix_commits < 30`) or missing/invalid sidecars report explicit `experimental_risk_status` (`degraded_missing_sidecar`, `degraded_cold_start`, `degraded_invalid_sidecar`) and fall back safely to the existing heuristic formula.
- **Next iteration (or retirement path)**:
  1. Test an **effort-normalized objective** (`defect_density = label / log1p(diff_loc)`) and **depth-1/depth-2 stumps or pooled cross-repo priors** with stronger regularization to eliminate the `+0.12`–`+0.33` overfitting gap, using real DevMap CSR graph snapshots per fold rather than pinned-HEAD static approximations.
  2. Re-run `benchmarks/change-risk/run_benchmark.py` across `ripgrep`, `zap`, and `zod`.
  3. **Graduation criteria**: Paired 95% bootstrap intervals (2,000 resamples) must exclude zero on **both** PR-AUC and Recall@20% LOC against `diff_size`, `merge_queue.rs`, and the linear ablation, with release-build p95 latency `< 250 ms`. If the next iteration still fails either gate, set `status` to `"drop"` in `docs/research/ledger.json` and delete `DEVMAP_EXP_CHANGE_RISK` and `change_risk.rs` in the same PR.
