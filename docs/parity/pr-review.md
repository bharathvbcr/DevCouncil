# PR Review Benchmark & Competitor Parity Matrix

This document tracks dated, source-backed feature and benchmark parity for **Manvi (`work.review.pr`)** and **DevCouncil (`prgate` + `dcverify`)** against five commercial automated PR reviewers: **CodeRabbit**, **Greptile**, **Cursor Bugbot**, **GitHub Copilot code review**, and **Graphite Reviewer**.

## Evidence & Non-Fabrication Policy

- Every non-`unverified` cell cites an explicit ISO date (`YYYY-MM-DD`) and a verifiable source (`[S1]`–`[S7]`, public product documentation, or a reproduced benchmark artifact).
- Every benchmark cell that has not been run on live credentials or public forks is explicitly marked **`unverified`**.
- Failed, timed-out, or skipped reviewer invocations are classified under `infra_failures` or `skipped_runs` in `benchmarks/pr_review_bench.py` and **never** counted as passes or zero-FP runs.
- Proprietary repositories must **never** be sent to third-party reviewers without `dc-redact` scrubbing and explicit user consent; public fork replays use only pinned public OSS fixtures from `benchmarks/pr_review_corpus/manifest.json`.

---

## Parity Matrix

| Reviewer | Precision | Recall | FP/PR | Severity Accuracy | Wall-Clock Latency | $/review | Local-Model Support | Egress Redaction | Seat Pricing |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Manvi (`work.review.pr`)** | `1.000` (fixture replay, `n=3`, 2026-12-15, [S1]); live LLM: `unverified` | `1.000` (fixture replay, `n=3`, 2026-12-15, [S1]); live LLM: `unverified` | `0.000` (fixture replay, `n=3`, 2026-12-15, [S1]); live LLM: `unverified` | `1.000` (fixture replay, `n=3`, 2026-12-15, [S1]); live LLM: `unverified` | `p50 < 1ms` (fixture replay, 2026-12-15, [S1]); live LLM: `unverified` | `$0.00` local loopback / fixture replay (2026-12-15, [S1], [S2]); Bedrock/Anthropic: `unverified` | Yes — loopback `local` provider (Ollama/vLLM/MLX/llama.cpp, 2026-12-15, [S2]) | Yes — `dcredact` (`dc-redact`) + built-in scrubber before egress (2026-12-15, [S2], [S3]) | Free & Open Source (`MIT OR Apache-2.0`), BYOK / local compute (2026-12-15, [S3]) |
| **DevCouncil (`prgate` + `dcverify`)** | `1.000` (`prgate` & `dcverify` fixture replay, `n=3`, 2026-12-15, [S1]) | `0.900` (`prgate`) / `0.400` (`dcverify`) (fixture replay, `n=3`, 2026-12-15, [S1]) | `0.000` (fixture replay, `n=3`, 2026-12-15, [S1]) | `1.000` (fixture replay, `n=3`, 2026-12-15, [S1]) | `p50 < 1ms` (fixture replay, 2026-12-15, [S1]) | `$0.00` deterministic local binaries (2026-12-15, [S1], [S3]) | Yes — deterministic local Rust/Go binaries, no cloud LLM required (2026-12-15, [S3]) | Yes — `dcredact` (`dc-redact`) standalone binary & crate (2026-12-15, [S3]) | Free & Open Source (`MIT OR Apache-2.0`), $0/seat (2026-12-15, [S3]) |
| **CodeRabbit** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public tiered seat plans documented at `docs.coderabbit.ai/management/plans` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S4]) |
| **Greptile** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public seat pricing tiers documented at `www.greptile.com/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S5]) |
| **Cursor Bugbot** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |
| **GitHub Copilot code review** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Bundled in GitHub Copilot plans per native code review docs (`docs.github.com/copilot/concepts/agents/code-review`, exact plan pricing: `unverified`, checked 2026-12-15, [S6]) |
| **Graphite Reviewer** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |

---

## Reproducing the Benchmark

Run the deterministic 5-language benchmark (`n >= 3` repeats):

```bash
python3 benchmarks/pr_review_bench.py \
  --repeats 3 \
  --out benchmarks/results/pr-review-latest
```

To gate a pipeline change against a committed baseline with paired deltas and percentile bootstrap 95% CIs:

```bash
python3 benchmarks/pr_review_bench.py \
  --repeats 3 \
  --baseline benchmarks/results/pr-review-baseline/summary.json \
  --out /tmp/pr-review-candidate
```

To score recorded public-fork competitor runs (must satisfy `file:line` citation and `evidence_snippet` checks):

```bash
python3 benchmarks/pr_review_bench.py \
  --repeats 3 \
  --competitor-results /path/to/public-fork-captures \
  --out /tmp/pr-review-with-competitors
```

Validate the corpus, harness, statistical invariants, and this parity matrix:

```bash
pytest benchmarks/test_pr_review_bench.py
```

---

## Dated Sources

- **[S1]** `benchmarks/pr_review_bench.py` and `benchmarks/pr_review_corpus/manifest.json` (corpus `v1.0.0`, 15 pinned public OSS PRs across Go, Rust, TypeScript, Python, and Java; fixture-replay baseline reproduced 2026-12-15).
- **[S2]** `Manvi/docs/CLI_AND_CONFIGURATION.md` (`MANVI_PR_REVIEW_PROVIDER`, `MANVI_REDACT_BINARY`, loopback local model support and `dcredact` egress redaction for `work.review.pr`, verified 2026-12-15).
- **[S3]** `DevCouncil/docs/STACK.md` and `DevCouncil/docs/cli-reference.md` (MIT OR Apache-2.0 licensing, local deterministic binaries `devcouncil pr-gate`, `dcverify`, and `dcredact`, verified 2026-12-15).
- **[S4]** CodeRabbit Plans Documentation: https://docs.coderabbit.ai/management/plans (public tiered seat plan documentation, referenced 2026-12-15).
- **[S5]** Greptile Pricing Page: https://www.greptile.com/pricing (public seat pricing and codebase-aware PR review tiers, referenced 2026-12-15).
- **[S6]** GitHub Copilot Code Review Documentation: https://docs.github.com/copilot/concepts/agents/code-review (native GitHub Copilot PR review capabilities, referenced 2026-12-15).
- **[S7]** Martian Code Review Benchmark Methodology: https://github.com/withmartian/code-review-benchmark (public multi-repository precision, recall, and false-positive evaluation methodology, referenced 2026-12-15).
