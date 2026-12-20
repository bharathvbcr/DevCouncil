# Study: static semantic-conflict prediction (`DEVMAP_EXP_SEMANTIC_CONFLICT`)

- **Study ID**: `semantic-conflict-prediction`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_SEMANTIC_CONFLICT` (environment variable; `1|true|yes|on|hybrid` enables hybrid mode, `callgraph|2310` enables unaliased call-graph ablation, `alias|2507` enables scoped alias-filtered override ablation; off by default)
- **Code references**: `rust/devmap-query/src/merge_queue.rs`, `benchmarks/semantic-conflict/{corpus.json,corpus_v2_historical.json,report_v2_historical.json,run_benchmark.py,test_semantic_conflict.py,README.md}` (`rust/devmap-query/src/semantic_conflict.rs` and `DEVMAP_EXP_SEMANTIC_CONFLICT` removed upon `drop`)
- **Status**: `drop` (Trial 1: `iterate`; Trial 2 historical OSS validation refuted `exp_hybrid`)
- **Owning loop**: `devmap-query`

## Pre-stated hypothesis

Extending `rust/devmap-query/src/merge_queue.rs` behind `DEVMAP_EXP_SEMANTIC_CONFLICT` with deterministic static left-right interference checks—combining bounded 2-hop cross-branch caller-callee mutation and new call-site detection (`arXiv:2310.04269`), signature/contract drift detection, and scoped receiver/owner alias-filtered shared-state override assignment analysis (`arXiv:2507.20081`)—improves semantic merge-conflict F1 over the `git merge-tree` plus existing CSR dirty-bitmap (`merge_queue.rs`) baseline by at least `0.10` on a labeled multi-language (Rust, Go, TypeScript) merge corpus while keeping median per-merge analysis latency under `5 s` (within the `15 s` merge-queue wall-clock budget) and spending `$0.00` in model/API credits.

## Refuting result

The approach is refuted (and must be dropped or iterated before any default-on adoption) if any of the following hold on the offline labeled multi-language merge corpus:

1. F1 gain of `DEVMAP_EXP_SEMANTIC_CONFLICT=1` (`exp_hybrid`) over the existing `merge_queue.rs` CSR dirty-bitmap baseline (`DEVMAP_EXP_SEMANTIC_CONFLICT=0`) is below `0.05`.
2. False-positive rate (FPR) increases by more than `15` percentage points over the existing `merge_queue.rs` baseline.
3. Timeout rate exceeds `5%` or median per-merge analysis latency exceeds `5 s` (or breaches the `15 s` merge-queue wall-clock budget).
4. Enabling `DEVMAP_EXP_SEMANTIC_CONFLICT` weakens fail-closed degradation in `merge_queue.rs` when CSR sidecars or base revisions are missing, or alters default-off output when the flag is unset.

## Baseline comparison

### Experimental setup

- **Corpus**: `benchmarks/semantic-conflict/corpus.json` (`devmap-semantic-conflict-v1`), 30 labeled merge-commit scenarios evenly balanced across **Rust** (10), **Go** (10), and **TypeScript** (10): 15 `semantic_conflict` positives (1-hop caller-callee mutation, 2-hop transitive caller-callee mutation, newly added caller targeting mutated callee, shared-state override assignment on structs/globals, signature/contract drift, and 1 subtle implicit JSON wire-format drift with no static graph/state edge) and 15 `clean_merge` negatives (including hard negatives: distinct non-aliasing struct/class fields sharing leaf names such as `Order::status` vs `Shipment::status`, identical local variable names, disjoint sibling functions, benign comments, and benign 2-hop logging).
- **Textual cleanliness verification**: `test_semantic_conflict.py` verifies that all 30/30 cases merge with exit code `0` (zero textual conflicts) under `git merge-tree --write-tree`.
- **Execution guardrails**: 100% offline (`GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_GLOBAL=/dev/null`), zero network calls, zero paid API spend. Each case is materialized into a fresh temporary git repository and indexed into a scratch DevMap SQLite + CSR database in `/tmp` (never mutating `.devcouncil/` or `benchmarks/results/`).
- **Timing methodology**: 5 full repeated passes per arm (`--repeats 5`) using the real `devmap` CLI binary (`devmap --db <scratch> --json merge-queue-plan --base-ref <base_sha> left right`), reporting repeated median latency (median of per-repeat medians), latency noise floor (median absolute deviation, MAD, across repeats), and p95 latency.
- **Prior literature baselines**:
  - `arXiv:2310.04269` (*Detecting Semantic Conflicts using Static Analysis*, ICSE 2024): lightweight static interference analyses on 99 labeled merge units reached `0.43` precision, `0.60` recall, and `0.50` F1 in `17.8 s` median runtime with zero LLM spend.
  - `arXiv:2507.20081` (*The Effect of Pointer Analysis on Semantic Conflict Detection*, Jul 2025): Override Assignment with pointer/alias analysis on 99 labeled and 920 unlabeled merge units cut timeouts by `94%` and false positives by `44.4%`, at the cost of a `75%` drop in recall.

### Overall arm comparison (`n = 30`, 5 repeats)

| Arm | `DEVMAP_EXP_SEMANTIC_CONFLICT` | TP | FP | TN | FN | Precision | Recall | F1 | FPR | Timeout Rate | Median Latency (ms) | Noise Floor MAD (ms) | p95 Latency (ms) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `git_merge_tree` | *(n/a)* | 0 | 0 | 15 | 15 | 0.0000 | 0.0000 | 0.0000 | 0.0000 | 0.0% | 5.12 | 0.07 | 5.45 |
| `baseline` (`merge_queue.rs`) | `0` | 7 | 0 | 15 | 8 | 1.0000 | 0.4667 | 0.6364 | 0.0000 | 0.0% | 269.32 | 2.47 | 310.79 |
| `exp_callgraph` (`arXiv:2310.04269`) | `callgraph` | 14 | 7 | 8 | 1 | 0.6667 | 0.9333 | 0.7778 | 0.4667 | 0.0% | 308.26 | 3.92 | 355.73 |
| `exp_alias` (`arXiv:2507.20081`) | `alias` | 11 | 0 | 15 | 4 | 1.0000 | 0.7333 | 0.8462 | 0.0000 | 0.0% | 308.24 | 4.97 | 352.55 |
| `exp_hybrid` (combined) | `1` | 14 | 1 | 14 | 1 | **0.9333** | **0.9333** | **0.9333** | **0.0667** | **0.0%** | **304.94** | **1.94** | **345.61** |

### Paired deltas and refutation-gate audit

| Metric | Measured Value | Target / Refutation Gate | Result |
|---|---:|---:|:---:|
| `exp_hybrid` vs `baseline` F1 gain | **`+0.2969`** (`0.6364 -> 0.9333`) | Hypothesis `>= +0.10`; Refute `< +0.05` | **Pass** |
| `exp_hybrid` vs `baseline` FPR delta | **`+6.67 pp`** (`0.00% -> 6.67%`) | Refute `> +15.0 pp` | **Pass** |
| `exp_hybrid` vs `exp_callgraph` FPR reduction | **`-40.00 pp`** (`46.67% -> 6.67%`) | Scoped alias filtering eliminates non-aliasing field FPs | **Pass** |
| `exp_alias` vs `exp_callgraph` recall tradeoff | **`-0.2000`** (`0.9333 -> 0.7333`) | Directly reproduces `arXiv:2507.20081` precision-vs-recall tradeoff | **Observed** |
| Timeout rate (`exp_hybrid`) | **`0.0%`** | Refute `> 5.0%` | **Pass** |
| Median per-merge latency (`exp_hybrid`, debug binary) | **`304.94 ms`** (MAD `1.94 ms`, p95 `345.61 ms`) | Target `< 5,000 ms`; Budget `< 15,000 ms` | **Pass** |
| Latency overhead vs `baseline` | **`+35.62 ms`** (`+13.2%`, `> 14x` above MAD noise floor) | Deterministic bounded cost | **Pass** |

### Per-language breakdown

| Language | `baseline` F1 (P / R) | `exp_callgraph` F1 (P / R / FPR) | `exp_alias` F1 (P / R / FPR) | `exp_hybrid` F1 (P / R / FPR) |
|---|---|---|---|---|
| **Rust** (`n = 10`) | 0.7500 (1.00 / 0.60) | 0.7692 (0.63 / 1.00 / 0.60) | 0.8889 (1.00 / 0.80 / 0.00) | **0.9091** (0.83 / 1.00 / 0.20) |
| **Go** (`n = 10`) | 0.5714 (1.00 / 0.40) | 0.8333 (0.71 / 1.00 / 0.40) | 0.8889 (1.00 / 0.80 / 0.00) | **1.0000** (1.00 / 1.00 / 0.00) |
| **TypeScript** (`n = 10`) | 0.5714 (1.00 / 0.40) | 0.7273 (0.67 / 0.80 / 0.40) | 0.7500 (1.00 / 0.60 / 0.00) | **0.8889** (1.00 / 0.80 / 0.00) |

### Key diagnostic findings

1. **Ablation directly reproduces `arXiv:2310.04269` vs `arXiv:2507.20081`**: Unaliased `exp_callgraph` achieves `0.9333` recall (`14/15` positives) but triggers `6` false positives on non-aliasing struct/class fields sharing leaf names (`Order::status` vs `Shipment::status`, `HttpClient::timeout` vs `DbPool::timeout`, `CacheConfig::Timeout` vs `RetryPolicy::Timeout`, `QueueOpts::Limit` vs `PageOpts::Limit`, `CartState::count` vs `MetricsBatch::count`, `JobRunner::status` vs `UploadTask::status`), driving FPR to `46.67%`. Enabling scoped alias filtering (`exp_alias`) eliminates all `6` field-name false positives (`0.00%` FPR, `1.0000` precision) while dropping recall to `0.7333` (`-0.2000`) because 2-hop transitive caller-callee conflicts are omitted.
2. **Hybrid mode captures both gains**: Combining bounded 2-hop CSR reachability, added call-site checks, signature/contract drift, and scoped alias-filtered shared-state override detection (`exp_hybrid`) achieves `0.9333` precision, `0.9333` recall, `0.9333` F1 (`+0.2969` over baseline), and `6.67%` FPR (`-40.00 pp` vs `exp_callgraph`) with `0.0%` timeouts in `304.94 ms` median latency (even on an unoptimized debug binary).
3. **Honest residual error modes**:
   - **False negative (`ts-pos-05-implicit-wire-format-drift`)**: `producer.ts` changes an untyped JSON object key (`event_id -> eventId`) while `consumer.ts` parses `obj.event_id` with no call edge, signature change, or shared state. Static graph/alias analysis cannot detect untyped wire-protocol drift.
   - **False positive (`rust-neg-05-benign-2hop-logging`)**: A comment-only edit in a 2-hop caller (`top_handler`) combined with an internal constant tweak in a callee (`leaf_check`) triggers a 2-hop CSR reachability edge because CSR dirty-node collection marks symbols on comment-only hunks.

### Trial 2: Historical open-source validation (`devmap-semantic-conflict-v2-historical`, `n = 25`, 5 repeats, release binary)

Before evaluating on historical open-source merges, we implemented the required comment-only and whitespace-only hunk filter before 2-hop CSR dirty-node propagation in `semantic_conflict.rs` and confirmed it eliminated `rust-neg-05-benign-2hop-logging` on the v1 synthetic corpus (`exp_hybrid` v1 FPR dropped from `6.67%` to `0.00%`, precision `1.0000`, F1 `0.9286` on release build).

We then mined `benchmarks/semantic-conflict/corpus_v2_historical.json` (`devmap-semantic-conflict-v2-historical`) from 6 pinned non-owner open-source repositories across **Rust** (`serde-rs/json`, 8 merges), **Go** (`stretchr/testify`, `hashicorp/hcl`, `prometheus/client_golang`, 9 merges including verified semantic merge conflict `prometheus/client_golang@be83395b5a` where both parents pass `go test -c ./prometheus`, `git merge-tree --write-tree` succeeds cleanly, and the auto-merged tree fails to compile at `prometheus/value.go:339`), and **TypeScript** (`immerjs/immer`, `gvergnaud/ts-pattern`, 8 merges). All 25/25 cases merge cleanly under `git merge-tree --write-tree` and have test/compiler-verified ground-truth labels (`$0.00` API spend, offline execution, `--repeats 5`, full report committed at `benchmarks/semantic-conflict/report_v2_historical.json`).

#### Overall arm comparison on historical OSS merges (`n = 25`, 5 repeats, release binary)

| Arm | `DEVMAP_EXP_SEMANTIC_CONFLICT` | TP | FP | TN | FN | Precision | Recall | F1 | FPR | Timeout Rate | Median Latency (ms) | Noise Floor MAD (ms) | p95 Latency (ms) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `git_merge_tree` | *(n/a)* | 0 | 0 | 24 | 1 | 0.0000 | 0.0000 | 0.0000 | 0.0000 | 0.0% | 4.43 | 0.07 | 6.64 |
| `baseline` (`merge_queue.rs`) | `0` | 1 | 16 | 8 | 0 | 0.0588 | 1.0000 | 0.1111 | 0.6667 | 0.0% | 787.99 | 4.23 | 1469.78 |
| `exp_callgraph` (`arXiv:2310.04269`) | `callgraph` | 1 | 20 | 4 | 0 | 0.0476 | 1.0000 | 0.0909 | 0.8333 | 0.0% | 1112.78 | 3.18 | 2203.24 |
| `exp_alias` (`arXiv:2507.20081`) | `alias` | 1 | 16 | 8 | 0 | 0.0588 | 1.0000 | 0.1111 | 0.6667 | 0.0% | 1114.97 | 7.81 | 2277.99 |
| `exp_hybrid` (combined) | `1` | 1 | 20 | 4 | 0 | **0.0476** | **1.0000** | **0.0909** | **0.8333** | **0.0%** | **1127.86** | **8.49** | **2189.14** |

#### Trial 2 graduation & refutation gate audit

| Metric | Measured Value | Target / Refutation Gate | Result |
|---|---:|---:|:---:|
| `exp_hybrid` vs `baseline` F1 gain | **`-0.0202`** (`0.1111 -> 0.0909`) | Graduation `>= +0.10`; Refute `< +0.05` | **Refuted** |
| `exp_hybrid` vs `baseline` FPR delta | **`+16.66 pp`** (`66.67% -> 83.33%`) | Graduation `<= +10.0 pp`; Refute `> +15.0 pp` | **Refuted** |
| `exp_hybrid` vs `exp_callgraph` FPR delta | **`+0.00 pp`** (`83.33% -> 83.33%`) | Alias filtering does not curb 2-hop/call-site FPs | **Observed** |
| Timeout rate (`exp_hybrid`) | **`0.0%`** | Graduation `< 2.0%`; Refute `> 5.0%` | **Pass** |
| Release median latency (`exp_hybrid`) | **`1,127.86 ms`** (MAD `8.49 ms`, p95 `2,189.14 ms`) | Graduation `< 2,000 ms` | **Pass** |
| Latency overhead vs `baseline` | **`+339.87 ms`** (`+43.1%`, `> 40x` above MAD noise floor) | Significant runtime cost for negative F1 gain | **Regressed** |

#### Trial 2 per-language breakdown

| Language | Cases (`n`) | `baseline` FP / TN (FPR) | `exp_callgraph` FP / TN (FPR) | `exp_alias` FP / TN (FPR) | `exp_hybrid` FP / TN (FPR) |
|---|---:|---|---|---|---|
| **Rust** (`serde-rs/json`) | 8 (0 pos, 8 neg) | 4 / 4 (50.00%) | 7 / 1 (87.50%) | 4 / 4 (50.00%) | **7 / 1 (87.50%, +37.50 pp)** |
| **Go** (`testify`, `hcl`, `client_golang`) | 9 (1 pos, 8 neg) | 7 / 1 (87.50%) | 7 / 1 (87.50%) | 7 / 1 (87.50%) | **7 / 1 (87.50%, +0.00 pp)** |
| **TypeScript** (`immer`, `ts-pattern`) | 8 (0 pos, 8 neg) | 5 / 3 (62.50%) | 6 / 2 (75.00%) | 5 / 3 (62.50%) | **6 / 2 (75.00%, +12.50 pp)** |

#### Trial 2 diagnostic findings

Even with comment-only and whitespace-only hunks filtered out before 2-hop propagation, `exp_hybrid` flipped 4 verified clean historical merges (`oss-rust-serde-json-779ce6ec35`, `oss-rust-serde-json-8af71cc0d7`, `oss-rust-serde-json-96576bad53`, and `oss-typescript-immer-df2fca2296`) from `clean` under `baseline` to false-positive `semantic_interference` conflicts, while adding `0` true positives (the verified historical semantic conflict `oss-go-client-golang-be83395b5a` was already detected by `baseline` via `same_csr_node`). On real open-source repositories, 2-hop CSR reachability and added-call-site leaf matching fire broadly across unrelated concurrent edits that share common utility/type neighborhoods, increasing latency by `+43.1%` (`+339.87 ms`, MAD `8.49 ms`) while degrading F1 (`-0.0202`) and inflating FPR (`+16.66 pp`).

## Decision

**Decision: `drop` (`status: "drop"` in `docs/research/ledger.json`; remove `DEVMAP_EXP_SEMANTIC_CONFLICT` and `rust/devmap-query/src/semantic_conflict.rs` in the same PR).**

Trial 2 historical open-source validation (`devmap-semantic-conflict-v2-historical`, `n = 25`, 5 repeats, release binary, `$0.00` spend) triggered two pre-stated refutation gates simultaneously:

1. `exp_hybrid` F1 gain over `merge_queue.rs` baseline was **`-0.0202`** (`0.1111 -> 0.0909`), breaching the `< +0.05` refutation criterion.
2. `exp_hybrid` FPR delta over `merge_queue.rs` baseline was **`+16.66 pp`** (`66.67% -> 83.33%`), breaching the `> +15.0 pp` refutation criterion.

Per the study protocol, `docs/research/ledger.json` is updated to `"status": "drop"`, and `DEVMAP_EXP_SEMANTIC_CONFLICT` plus `rust/devmap-query/src/semantic_conflict.rs` are removed in the same PR. `merge_queue.rs` returns to its baseline CSR dirty-bitmap + 1-hop + native `git merge-tree` fail-closed planner, and `scripts/check-research-ledger.mjs` is hardened to reject default-on environment flags on any future `active` or `iterate` study.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (`rust/devmap-query/src/merge_queue.rs`).
- **Closure state**:
  - `DEVMAP_EXP_SEMANTIC_CONFLICT` and `rust/devmap-query/src/semantic_conflict.rs` are removed; zero dangling references remain in production code.
  - All baseline fail-closed degradation paths in `merge_queue.rs` (missing CSR sidecar, unresolved base revision, base SHA mismatch, wall-clock budget expiration/truncation, native `git merge-tree`) remain intact and verified under both default features and `--no-default-features`.
  - Both `benchmarks/semantic-conflict/corpus.json` (v1 synthetic baseline) and `benchmarks/semantic-conflict/corpus_v2_historical.json` + `report_v2_historical.json` (v2 historical OSS validation) are preserved as reproducible offline artifacts for any future research proposal.
  - Any future semantic-conflict research proposal must open a new registered study in `docs/research/ledger.json` (default-off, enforced by `scripts/check-research-ledger.mjs`) and demonstrate positive precision/F1 gain without 2-hop call-graph FPR inflation on `corpus_v2_historical.json`.
