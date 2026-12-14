# PR Gate Evaluation Report (`20261214-baseline`)

- **Falsification verdict:** **`REFUTED`**
- **Generated at:** `2026-12-14T19:51:30Z`
- **Corpus:** `2026.12.14` (`devcouncil.prgate_corpus/v1`) — **108** labeled real pull requests across **3** public repositories (66 clean, 42 defective, **33 CI-missed defects**)
- **Vanilla LLM baseline mode:** offline-stochastic (no live API key; seeded diff-feature reviewer across 3 repeats)

## Falsification rules

| Rule | Condition | Observed | Threshold | Verdict |
| --- | --- | ---: | ---: | --- |
| `false_block_and_degraded_ceiling` | `false_block_plus_degraded_rate <= 10.0%` | 100.0% | 10.0% | **REFUTED** |
| `ci_missed_defect_recall_floor` | `ci_missed_recall >= 30.0%` | 60.6% | 30.0% | PASS |
| `f1_beats_vanilla_llm_baseline` | `pr_gate_f1 >= vanilla_llm_median_f1` | 38.8% | 36.6% | PASS |

## Arm comparison

Fail-closed accounting: for `devcouncil pr-gate --mode enforce`, every `OutcomeError` or degraded verdict counts in the false-positive block rate (on clean PRs) and degraded rate denominator, and is **never** credited as a true-positive defect catch.

| Arm | Precision | Recall (all) | Recall (CI-missed) | F1 | False-block rate (clean) | Degraded rate | False-block + degraded | Median latency | Total cost |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `devcouncil pr-gate --mode enforce` | 28.3% | 61.9% | 60.6% | 0.388 | 100.0% (66/66) | 100.0% (108/108) | 100.0% (108/108) | 76.350s | $0.0000 |
| Standard CI static linters | 100.0% | 2.4% | 3.0% | 0.047 | 0.0% (0/66) | 0.0% (0/108) | 0.0% (0/108) | 0.003s | $0.0000 |
| Vanilla LLM reviewer (3x median) | 37.5% | 35.7% | 30.3% | 0.366 | 37.9% (25/66) | 0.0% (0/108) | 23.1% (25/108) | 0.005s | $0.0821 |

## Vanilla LLM stochastic variance

Repeated **3** times per corpus item under matched latency and cost budgets.

| Metric | Median | Min | Max | Spread | Noise floor (±) | StdDev |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Precision | 37.5% | 34.2% | 44.4% | 10.2% | 5.1% | 4.27% |
| Recall (all) | 35.7% | 31.0% | 38.1% | 7.1% | 3.6% | 2.97% |
| Recall (CI-missed) | 30.3% | 21.2% | 42.4% | 21.2% | 10.6% | 8.69% |
| F1 | 0.366 | 0.325 | 0.410 | 0.085 | 0.043 | 0.0348 |
| False-block rate (clean) | 37.9% | 30.3% | 37.9% | 7.6% | 3.8% | 3.57% |
| Median latency (s) | 0.005 | 0.004 | 0.005 | 0.000 | 0.000 | 0.0001 |

## Degraded verdict breakdown (`devcouncil pr-gate`)

Total degraded PRs: **108 / 108** (100.0%); `OutcomeError` (exit 2) PRs: **46 / 108** (42.6%).

### By `DegradedItem.Code`

| Code | Count | Share of corpus |
| --- | ---: | ---: |
| `diagnostics_dead_incomplete` | 103 | 95.4% |
| `diagnostics_graph_intel_incomplete` | 103 | 95.4% |
| `blast_affected_tests_incomplete` | 97 | 89.8% |
| `blast_impact_incomplete` | 97 | 89.8% |
| `diff_check_route_scan_incomplete` | 67 | 62.0% |
| `shape_check_incomplete` | 67 | 62.0% |
| `diagnostics_clones_incomplete` | 58 | 53.7% |
| `blast_file_not_indexed` | 37 | 34.3% |
| `diagnostics_dead_truncated` | 35 | 32.4% |
| `sensitive_path_changed` | 8 | 7.4% |
| `invalid_prgate_json` | 5 | 4.6% |
| `stub_ast_degraded` | 5 | 4.6% |
| `blast_unknown_unavailable` | 1 | 0.9% |

### By repository

| Repository | Count | Share of corpus |
| --- | ---: | ---: |
| `DevCouncil` | 36 | 33.3% |
| `GitPulse` | 36 | 33.3% |
| `Portfolio-VBCR` | 36 | 33.3% |

### By primary language

| Language | Count | Share of corpus |
| --- | ---: | ---: |
| `rust` | 53 | 49.1% |
| `javascript` | 36 | 33.3% |
| `typescript` | 12 | 11.1% |
| `go` | 7 | 6.5% |

## Corpus composition

| Repository | PRs |
| --- | ---: |
| `DevCouncil` | 36 |
| `GitPulse` | 36 |
| `Portfolio-VBCR` | 36 |

## Provenance & caveats

- **build_index:** true
- **fail_closed_policy:** OutcomeError and DegradedItem verdicts are counted in false-block and degraded rates and never credited as defect detections.
- **llm_baseline_mode:** offline-stochastic (no live API key; seeded diff-feature reviewer across 3 repeats)
- **llm_repeats:** 3
- **per_pr_timeout:** 3m0s
- **pr_gate_mode:** enforce (unmodified evaluate.go and stub_ast.rs)

