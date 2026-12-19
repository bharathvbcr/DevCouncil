# Study: static semantic-conflict prediction (`DEVMAP_EXP_SEMANTIC_CONFLICT`)

- **Study ID**: `semantic-conflict-prediction`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_SEMANTIC_CONFLICT` (environment variable; `1|true|yes|on|hybrid` enables hybrid mode, `callgraph|2310` enables unaliased call-graph ablation, `alias|2507` enables scoped alias-filtered override ablation; off by default)
- **Code references**: `rust/devmap-query/src/semantic_conflict.rs`, `rust/devmap-query/src/merge_queue.rs`, `benchmarks/semantic-conflict/{corpus.json,run_benchmark.py,test_semantic_conflict.py,README.md}`
- **Status**: `active` (first-trial decision: `iterate` toward historical open-source validation)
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

## Decision

**Decision: `iterate` (keep `status: "active"` in `docs/research/ledger.json` behind `DEVMAP_EXP_SEMANTIC_CONFLICT`, off by default; do not graduate to default-on until validated on historical open-source merge commits).**

First-trial offline results clear every quantitative gate on the 30-case multi-language corpus (`+0.2969` F1 gain over `merge_queue.rs` baseline, `+6.67 pp` FPR delta `< 15 pp`, `0.0%` timeout rate `< 5%`, `304.94 ms` median latency `<< 5 s` with `1.94 ms` MAD noise floor, `$0.00` spend). Retaining the prototype behind `DEVMAP_EXP_SEMANTIC_CONFLICT` (`active`) rather than immediately graduating to `adopt` ensures default production merge-queue behavior remains untouched while the owning loop validates false-positive rates on larger historical open-source merge commits and filters comment-only hunks from 2-hop dirty-node propagation.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (`rust/devmap-query/src/semantic_conflict.rs`, `rust/devmap-query/src/merge_queue.rs`).
- **Production contract & guardrails**:
  - `DEVMAP_EXP_SEMANTIC_CONFLICT` is **off by default**. When unset or falsy, `plan_merge_queue` performs zero additional git I/O or source scanning and emits byte-identical JSON (`semantic_conflict_off_is_byte_identical_to_default_planner`).
  - All existing fail-closed degradation paths in `merge_queue.rs` (missing CSR sidecar, unresolved base revision, base SHA mismatch, wall-clock budget expiration/truncation) remain intact. If the static interference pass hits the merge-queue wall-clock deadline, it sets `truncated = true`, `status = "degraded"`, `verified = false`, `has_conflicts = None`, and `experimental_semantic_conflict_status = Some("degraded_timeout")`.
  - No `exp-*` Cargo features are enabled in `default` features, and `npm run check:research-ledger` validates the single registered env flag `DEVMAP_EXP_SEMANTIC_CONFLICT`.
- **Next iteration & graduation criteria**:
  1. Filter comment-only and whitespace-only hunks before 2-hop CSR dirty-node propagation to eliminate the `rust-neg-05-benign-2hop-logging` false-positive class.
  2. Expand `benchmarks/semantic-conflict/` with historical merge commits mined from pinned non-owner Rust, Go, and TypeScript repositories where `git merge-tree` succeeds cleanly and CI/test execution provides ground-truth labels.
  3. **Graduation to `adopt`**: Sustain F1 gain `>= +0.10` over the `merge_queue.rs` baseline, FPR delta `<= +10 pp`, timeout rate `< 2%`, and release-build median latency `< 2 s` on the expanded historical corpus. If the expanded corpus violates the refutation criteria (F1 gain `< 0.05`, FPR delta `> +15 pp`, or timeout rate `> 5%`), update `status` to `"drop"` in `docs/research/ledger.json` and remove `DEVMAP_EXP_SEMANTIC_CONFLICT` and `semantic_conflict.rs` in the same PR.
