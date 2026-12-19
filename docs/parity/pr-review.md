# PR Review Benchmark & Competitor Parity Matrix

This document tracks dated, source-backed feature and benchmark parity for **Manvi (`work.review.pr` / `manvi review`)**, **DevCouncil (`pr-gate` + `dcverify`)**, and **Lappi-PR** against five commercial automated PR reviewers: **CodeRabbit**, **Greptile**, **Cursor Bugbot**, **GitHub Copilot code review**, and **Graphite Reviewer**.

## Evidence & Non-Fabrication Policy

- Every non-`unverified` cell cites an explicit ISO date (`YYYY-MM-DD`) and a verifiable source (`[S1]`–`[S8]`, public product documentation, or a committed benchmark artifact).
- Every benchmark cell that has not been run on live binaries, local loopback models, or public forks is explicitly marked **`unverified`**.
- Failed, timed-out, or skipped reviewer invocations are classified under `infra_failures` or `skipped_runs` in `benchmarks/pr_review_bench.py` and **never** counted as passes or zero-FP runs.
- In `--mode live`, `benchmarks/pr_review_bench.py` invokes real binaries (`manvi review --json`, `devcouncil pr-gate --format json`, `dcverify check`) and the Lappi-PR Unix-socket contract on isolated temporary git worktrees with **zero regex fallback**.
- Proprietary repositories must **never** be sent to third-party reviewers without `dc-redact` scrubbing and explicit user consent; public fork replays use only pinned public OSS fixtures from `benchmarks/pr_review_corpus/v2/manifest.json` (or frozen v1 `benchmarks/pr_review_corpus/manifest.json`).

---

## Parity Matrix

| Reviewer | Precision | Recall | FP/PR | Severity Accuracy | Wall-Clock Latency | $/review | Local-Model Support | Egress Redaction | Seat Pricing |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Manvi (`work.review.pr` / `manvi review`)** | Live v2 (`manvi_full` + ablations): `unverified` (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]) | Live v2 (`manvi_full` + ablations): `unverified` (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]) | Live v2 (`manvi_full` + ablations): `unverified` (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]) | Live v2 (`manvi_full` + ablations): `unverified` (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]) | Live v2 (`manvi_full` + ablations): `unverified` (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]) | `$0.00` local loopback model (2026-12-18, [S2], [S8]); Bedrock/Anthropic: `unverified` | Yes — loopback `local` provider (Ollama/vLLM/MLX/llama.cpp, 2026-12-15, [S2]) | Yes — `dcredact` (`dc-redact`) + built-in scrubber before egress (2026-12-15, [S2], [S3]) | Free & Open Source (`MIT OR Apache-2.0`), BYOK / local compute (2026-12-15, [S3]) |
| **DevCouncil (`pr-gate` + `dcverify`)** | `0.000` (`dcverify` live v2, `n=3`, 45/45 usable runs, 0 findings on semantic-bug corpus, 2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]); `pr-gate` live v2: `unverified` | `0.000` (`dcverify` live v2, `n=3`, 2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]); `pr-gate` live v2: `unverified` | `0.000` (`dcverify` live v2, `n=3`, 2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]); `pr-gate` live v2: `unverified` | `0.000` (`dcverify` live v2, `n=3`, 2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]); `pr-gate` live v2: `unverified` | `p50 = 45.8ms`, `p95 = 289.5ms` (`dcverify` live v2, `n=3`, 2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S8]); `pr-gate` live v2: `unverified` | `$0.00` deterministic local binaries (2026-12-18, `benchmarks/results/pr-review-v2-latest/summary.json`, [S3], [S8]) | Yes — deterministic local Rust/Go binaries, no cloud LLM required (2026-12-15, [S3]) | Yes — `dcredact` (`dc-redact`) standalone binary & crate (2026-12-15, [S3]) | Free & Open Source (`MIT OR Apache-2.0`), $0/seat (2026-12-15, [S3]) |
| **CodeRabbit** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public tiered seat plans documented at `docs.coderabbit.ai/management/plans` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S4]) |
| **Greptile** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public seat pricing tiers documented at `www.greptile.com/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S5]) |
| **Cursor Bugbot** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |
| **GitHub Copilot code review** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Bundled in GitHub Copilot plans per native code review docs (`docs.github.com/copilot/concepts/agents/code-review`, exact plan pricing: `unverified`, checked 2026-12-15, [S6]) |
| **Graphite Reviewer** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |

---

## Ablation Suite (v2 Real-PR Corpus)

The v2 harness (`benchmarks/pr_review_bench.py`) evaluates six explicit ablation arms alongside `devcouncil_prgate` and `devcouncil_dcverify` over the 15-case real-PR v2 corpus (`Rust`, `Go`, `TypeScript`, `Swift`, `Python`):

- `manvi_full`: `manvi review --json` with DevMap and DevCouncil enabled
- `manvi_no_devmap`: `manvi review --no-devmap --json`
- `manvi_no_devcouncil`: `manvi review --no-devcouncil --json`
- `manvi_bare_llm`: `manvi review --no-devmap --no-devcouncil --json`
- `lappi_pr_first_pass`: Lappi-PR `code.defect_class` first-pass triage over Unix socket (`LAPPI_SOCKET`)
- `lappi_pr_plus_manvi_full`: Lappi-PR first-pass triage escalating non-clean/abstained PRs to `manvi_full`

Summary artifacts (`benchmarks/results/pr-review-v2-latest/summary.json`) report precision, recall, FP/PR, severity accuracy, wall-clock latency (`p50`, `p95`, `IQR`), USD cost per review, `first_pass_escalation_rate`, `first_pass_miss_rate`, and paired per-repeat `ablation_lifts` (`devmap`, `devcouncil`, `devmap_plus_devcouncil`, `lappi_pr`) with 95% percentile bootstrap confidence intervals.

---

## Reproducing the Benchmark

Run the live v2 real-PR benchmark (`n >= 3` repeats) on isolated git worktrees:

```bash
python3 benchmarks/pr_review_bench.py \
  --corpus benchmarks/pr_review_corpus/v2/manifest.json \
  --mode live \
  --repeats 3 \
  --dcverify-bin ./rust/target/debug/dcverify \
  --out benchmarks/results/pr-review-v2-latest
```

To gate a pipeline change against the committed v2 summary with paired deltas and percentile bootstrap 95% CIs:

```bash
python3 benchmarks/pr_review_bench.py \
  --corpus benchmarks/pr_review_corpus/v2/manifest.json \
  --mode live \
  --repeats 3 \
  --baseline benchmarks/results/pr-review-v2-latest/summary.json \
  --out /tmp/pr-review-v2-candidate
```

To score recorded public-fork competitor runs (must satisfy `file:line` citation and `evidence_snippet` checks):

```bash
python3 benchmarks/pr_review_bench.py \
  --corpus benchmarks/pr_review_corpus/v2/manifest.json \
  --mode live \
  --repeats 3 \
  --competitor-results /path/to/public-fork-captures \
  --out /tmp/pr-review-with-competitors
```

Validate the v1 and v2 corpora, harness, statistical invariants, and this parity matrix:

```bash
pytest benchmarks/test_pr_review_bench.py
```

---

## Dated Sources

- **[S1]** `benchmarks/pr_review_bench.py` and frozen `benchmarks/pr_review_corpus/manifest.json` (corpus `v1.0.0`, 15 synthetic diffs across Go, Rust, TypeScript, Python, and Java; frozen 2026-12-15).
- **[S2]** `Manvi/docs/CLI_AND_CONFIGURATION.md` (`MANVI_PR_REVIEW_PROVIDER`, `MANVI_REDACT_BINARY`, loopback local model support and `dcredact` egress redaction for `work.review.pr`, verified 2026-12-15).
- **[S3]** `DevCouncil/docs/STACK.md` and `DevCouncil/docs/cli-reference.md` (MIT OR Apache-2.0 licensing, local deterministic binaries `devcouncil pr-gate`, `dcverify`, and `dcredact`, verified 2026-12-15).
- **[S4]** CodeRabbit Plans Documentation: https://docs.coderabbit.ai/management/plans (public tiered seat plan documentation, referenced 2026-12-15).
- **[S5]** Greptile Pricing Page: https://www.greptile.com/pricing (public seat pricing and codebase-aware PR review tiers, referenced 2026-12-15).
- **[S6]** GitHub Copilot Code Review Documentation: https://docs.github.com/copilot/concepts/agents/code-review (native GitHub Copilot PR review capabilities, referenced 2026-12-15).
- **[S7]** Martian Code Review Benchmark Methodology: https://github.com/withmartian/code-review-benchmark (public multi-repository precision, recall, and false-positive evaluation methodology, referenced 2026-12-15).
- **[S8]** `benchmarks/results/pr-review-v2-latest/summary.json` and `benchmarks/pr_review_corpus/v2/manifest.json` (corpus `v2.0.0`, 15 real public OSS PRs across Rust, Go, TypeScript, Swift, and Python; live worktree run `n=3` reproduced 2026-12-18).
