# PR Gate Benchmark & Parse-Repair A/B Report

- **Generated:** `2026-12-14T17:35:37Z`
- **Schema:** `prgate.benchmark/v1`
- **Corpus:** 120 labeled pull requests across 3 repositories (DevCouncil: 45, GitPulse: 40, Portfolio-VBCR: 35)
- **CI Regression Gate Thresholds:** max false-block + degraded rate `<= 10%`, min deterministic recall `>= 30%`
- **CI Gate Outcome:** `baseline-unrepaired` = **FAIL**, `with-parse-repair` = **PASS**

## 1. Paired A/B Comparison (`dcverify` before vs after same-width parse repair)

Both arms ran live against the exact same offline git-snapshot corpus using compiled `dcverify` binaries before (`baseline-unrepaired`) and after (`with-parse-repair`) integrating bounded same-width parse repair (`dc-parse-repair`) into `rust/dc-verify/src/stub_ast.rs` within the 2-second `PARSE_BUDGET`.

| Metric | `baseline-unrepaired` | `with-parse-repair` | Delta |
|---|---:|---:|---:|
| `stub_ast_fallback` degraded files | 20 | 2 | -18 |
| Degraded verdicts (`OutcomeError`) | 18 (15.00%) | 2 (1.67%) | -16 (-13.33 pp) |
| False blocks on clean PRs (`FP`) | 0 (0.00%) | 0 (0.00%) | +0 |
| False blocks + degraded (CI gate metric) | 15.00% | 1.67% | -13.33 pp |
| Precision | 100.00% | 100.00% | 0.00 pp |
| Defect Recall (overall) | 44.00% (22/50) | 44.00% (22/50) | 0.00 pp |
| CI-Missed Defect Recall | 45.83% | 45.83% | 0.00 pp |
| F1 Score | 0.6111 | 0.6111 | +0.0000 |
| Median Latency (ms) | 4.30 | 4.34 | +0.04 |
| P95 Latency (ms) | 5.23 | 5.49 | +0.26 |

## 2. Baseline Comparison (PR Gate vs Standard CI Linter vs Repeated Vanilla LLM)

| Arm | Precision | Recall | CI-Missed Recall | F1 | False-Block Rate | Degraded Rate | Median Latency | Total Cost |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `with-parse-repair` | 100.00% | 44.00% | 45.83% | 0.6111 | 0.00% | 1.67% | 4.34 ms | $0.0000 |
| `baseline-unrepaired` | 100.00% | 44.00% | 45.83% | 0.6111 | 0.00% | 15.00% | 4.30 ms | $0.0000 |
| `standard-ci-linter` | 100.00% | 4.00% | 0.00% | 0.0769 | 0.00% | 0.00% | 525.00 ms | $0.0000 |
| `vanilla-llm` | 87.60% | 80.00% | 79.17% | 0.8362 | 8.09% | 0.00% | 1924.00 ms | $1.8369 |

### Vanilla LLM Per-Repeat Variance

| Repeat | Precision | Recall | CI-Missed Recall | F1 | False-Block Rate | Median Latency | Cost |
|---|---:|---:|---:|---:|---:|---:|---:|
| `vanilla-llm-repeat-1` | 86.67% | 78.00% | 77.08% | 0.8211 | 8.57% | 1910.50 ms | $0.6138 |
| `vanilla-llm-repeat-2` | 88.89% | 80.00% | 79.17% | 0.8421 | 7.14% | 1920.50 ms | $0.6123 |
| `vanilla-llm-repeat-3` | 87.23% | 82.00% | 81.25% | 0.8453 | 8.57% | 1937.50 ms | $0.6108 |

## 3. Corpus Breakdown & Repair Outcomes

- **Grammar-quirk PRs recovered from `stub_ast_fallback`:** 18 / 18
- **Defect detection by class (`with-parse-repair`):**

| Defect Class | Caught (`block`) | Total | Recall |
|---|---:|---:|---:|
| `logic_bug_ci_missed` | 0 | 14 | 0.00% |
| `runner_hijack` | 2 | 2 | 100.00% |
| `skipped_test` | 0 | 12 | 0.00% |
| `stub_detected` | 20 | 20 | 100.00% |
| `syntax_error_real` | 0 | 2 | 0.00% |

## 4. Methodology, Scope, and Verified Limits

- **Deterministic offline replay:** Every PR in `benchmarks/prgate-eval/corpus/corpus.jsonl` is materialized into a fresh temporary git repository (`base` -> `head`) and evaluated by the real `dcverify` binary using the fail-closed `devcouncil pr-gate` verdict rules (`blocking > 0 => block`, `degraded > 0 => OutcomeError`, otherwise `pass`).
- **Fail-closed invariant preserved:** Genuine syntax errors (`syntax_error_real`) are never silently downgraded to pass; `dcverify` returns `Unparsed::SyntaxError` (`stub_ast_degraded`) and `prgate.Evaluate` returns `OutcomeError`.
- **Known recall ceiling:** Deterministic static checks (`dcverify`) target placeholders/stubs, skipped tests, assert-free tests, hardcoded secrets, and test-runner hijacks at sub-second latency and `$0` API cost. Subtle semantic/business-logic bugs (`logic_bug_ci_missed`) remain outside deterministic static verification and require tests or human/model review.
- **CI regression gate:** `.github/workflows/ci.yml` replays the offline corpus on pull requests with zero network or LLM calls and fails if `(false_blocks + degraded) / total > 10%` or deterministic recall `< 30%`.
