# PR Review Benchmark & Competitor Parity Matrix

This document tracks dated, source-backed feature and benchmark parity for **Manvi (`work.review.pr` across 4 DevMap/DevCouncil ablation arms)** and **DevCouncil (`pr-gate` + `dcverify`)** against five commercial automated PR reviewers: **CodeRabbit**, **Greptile**, **Cursor Bugbot**, **GitHub Copilot code review**, and **Graphite Reviewer**.

## Evidence & Non-Fabrication Policy

- Every non-`unverified` cell cites an explicit ISO date (`YYYY-MM-DD`) and a verifiable source (`[S1]`–`[S9]`, public product documentation, or a reproduced benchmark artifact).
- Every benchmark cell that has not been run on live credentials or public forks is explicitly marked **`unverified`**.
- Failed, timed-out, or skipped reviewer invocations are classified under `infra_failures` or `skipped_runs` in `benchmarks/pr_review_bench.py` and **never** counted as passes or zero-FP runs.
- Proprietary repositories must **never** be sent to third-party reviewers without `dc-redact` scrubbing and explicit user consent (`--consent-third-party-redacted`); public fork replays use only pinned public OSS commits from `benchmarks/pr_review_corpus/manifest.json`.

---

## Parity Matrix

| Reviewer | Precision | Recall | FP/PR | Severity Accuracy | Wall-Clock Latency | $/review | Local-Model Support | Egress Redaction | Seat Pricing |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Manvi (`work.review.pr`)** | `unverified` (live LLM requires configured provider; 4 ablation arms wired in `benchmarks/results/pr-review-baseline/summary.json`, 2026-12-16, [S1]) | `unverified` (live LLM requires configured provider; 2026-12-16, [S1]) | `unverified` (live LLM requires configured provider; 2026-12-16, [S1]) | `unverified` (live LLM requires configured provider; 2026-12-16, [S1]) | `unverified` (live LLM requires configured provider; 2026-12-16, [S1]) | `$0.00` local loopback provider (2026-12-16, [S2]); Bedrock/Anthropic: `unverified` | Yes — loopback `local` provider (Ollama/vLLM/MLX/llama.cpp, 2026-12-16, [S2]) | Yes — `dcredact` (`dc-redact`) + built-in scrubber before egress (2026-12-16, [S2], [S3]) | Free & Open Source (`MIT OR Apache-2.0`), BYOK / local compute (2026-12-16, [S3]) |
| **DevCouncil (`pr-gate` + `dcverify`)** | `0.000` (`pr-gate`, 30 usable / 15 infra degraded; `dcverify`, 45 usable; live `n=3`, 2026-12-16, [S1]) | `0.000` (`pr-gate` & `dcverify` deterministic gates do not detect semantic logic bugs; live `n=3`, 2026-12-16, [S1]) | `2.700` (`pr-gate`) / `0.000` (`dcverify`) (live `n=3`, 2026-12-16, [S1]) | `0.000` (no semantic TP matches; live `n=3`, 2026-12-16, [S1]) | `p50 3.61s / p95 8.63s` (`pr-gate`); `p50 56.8ms / p95 373.4ms` (`dcverify`) (live `n=3`, 2026-12-16, [S1]) | `$0.00` deterministic local binaries (2026-12-16, [S1], [S3]) | Yes — deterministic local Rust/Go binaries, no cloud LLM required (2026-12-16, [S3]) | Yes — `dcredact` (`dc-redact`) standalone binary & crate (2026-12-16, [S3]) | Free & Open Source (`MIT OR Apache-2.0`), $0/seat (2026-12-16, [S3]) |
| **CodeRabbit** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Cloud-hosted SaaS (self-hosted enterprise deployment available; no local loopback model documented, checked 2026-12-16, [S4]) | Ephemeral zero-data-retention processing documented; no client-side `dc-redact` pre-egress scrubber (checked 2026-12-16, [S4]) | Public tiered seat plans (Free OSS, Lite, Pro, Enterprise) documented at `docs.coderabbit.ai/management/plans` (exact live USD tier figures: `unverified`, checked 2026-12-16, [S4]) |
| **Greptile** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Cloud-hosted SaaS (self-hosted enterprise option documented; no local loopback model documented, checked 2026-12-16, [S5]) | Server-side SOC2/encryption controls documented; no client-side pre-egress redaction binary (checked 2026-12-16, [S5]) | Public seat pricing tiers documented at `www.greptile.com/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-16, [S5]) |
| **Cursor Bugbot** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Cloud-hosted GitHub App review service (no local loopback model support documented, checked 2026-12-16, [S6]) | Subject to Cursor privacy mode / cloud processing policies; no client-side pre-egress scrubber documented (checked 2026-12-16, [S6]) | Commercial Cursor add-on / tiered seat billing documented at `docs.cursor.com/bugbot` and `cursor.com/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-16, [S6]) |
| **GitHub Copilot code review** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Cloud-hosted GitHub service (no local loopback model support documented, checked 2026-12-16, [S7]) | Processed within GitHub Copilot cloud boundary under GitHub privacy terms; no client-side pre-egress scrubber documented (checked 2026-12-16, [S7]) | Bundled in GitHub Copilot plans per native code review docs (`docs.github.com/copilot/concepts/agents/code-review`, exact plan pricing: `unverified`, checked 2026-12-16, [S7]) |
| **Graphite Reviewer** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Cloud-hosted Graphite SaaS / GitHub integration (no local loopback model support documented, checked 2026-12-16, [S8]) | Cloud processing under Graphite security controls; no client-side pre-egress redaction binary documented (checked 2026-12-16, [S8]) | Commercial seat/team plans documented at `graphite.dev/docs/graphite-reviewer` and `graphite.dev/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-16, [S8]) |

---

## Ablation Arms & Lift Measurement

`benchmarks/pr_review_bench.py` evaluates four explicit Manvi ablation arms on isolated per-case git worktrees (`--no-devmap` and `--no-devcouncil` in `manvi review`):

1. `manvi_work_review_pr`: `+DevMap / +DevCouncil` (full stack)
2. `manvi_no_devmap`: `-DevMap / +DevCouncil` (`--no-devmap`)
3. `manvi_no_devcouncil`: `+DevMap / -DevCouncil` (`--no-devcouncil`)
4. `manvi_no_devmap_no_devcouncil`: `-DevMap / -DevCouncil` (`--no-devmap --no-devcouncil`)

Paired per-repeat deltas (`devmap_lift`, `devcouncil_lift`, `combined_lift`) with percentile bootstrap 95% CIs are emitted in `summary.json` under `ablation_deltas`.

---

## Reproducing the Benchmark

Run the live 5-language benchmark (`n >= 3` repeats across Rust, Go, TypeScript, Swift, and Python):

```bash
python3 benchmarks/pr_review_bench.py \
  --mode live \
  --repeats 3 \
  --out benchmarks/results/pr-review-latest
```

To gate a pipeline change against the committed live baseline with paired deltas and percentile bootstrap 95% CIs:

```bash
python3 benchmarks/pr_review_bench.py \
  --mode live \
  --repeats 3 \
  --baseline benchmarks/results/pr-review-baseline/summary.json \
  --out /tmp/pr-review-candidate
```

To score recorded public-fork competitor runs (must satisfy `file:line` citation and `evidence_snippet` checks):

```bash
python3 benchmarks/pr_review_bench.py \
  --mode live \
  --repeats 3 \
  --competitor-results /path/to/public-fork-captures \
  --out /tmp/pr-review-with-competitors
```

Validate the corpus, harness, synthetic-SHA rejection, ablation arms, committed baseline, and this parity matrix:

```bash
pytest benchmarks/test_pr_review_bench.py
```

---

## Dated Sources

- **[S1]** `benchmarks/pr_review_bench.py`, `benchmarks/pr_review_corpus/manifest.json` (`v2.0.0`, 15 pinned real public OSS PRs across Rust, Go, TypeScript, Swift, and Python), and committed live baseline `benchmarks/results/pr-review-baseline/summary.json` (reproduced 2026-12-16).
- **[S2]** `Manvi/docs/CLI_AND_CONFIGURATION.md` and `Manvi/manvi/cmd/manvi/review.go` (`MANVI_PR_REVIEW_PROVIDER`, `MANVI_REDACT_BINARY`, `--no-devmap`, `--no-devcouncil`, loopback local model support and `dcredact` egress redaction for `work.review.pr`, verified 2026-12-16).
- **[S3]** `DevCouncil/docs/STACK.md` and `DevCouncil/docs/cli-reference.md` (MIT OR Apache-2.0 licensing, local deterministic binaries `devcouncil pr-gate`, `dcverify`, `devmap`, and `dcredact`, verified 2026-12-16).
- **[S4]** CodeRabbit Plans & Security Documentation: https://docs.coderabbit.ai/management/plans and https://docs.coderabbit.ai/overview/introduction (public tiered seat plans, cloud/self-hosted model, and data handling documentation, referenced 2026-12-16).
- **[S5]** Greptile Pricing & Documentation: https://www.greptile.com/pricing and https://docs.greptile.com/ (public seat pricing, codebase-aware PR review tiers, and deployment documentation, referenced 2026-12-16).
- **[S6]** Cursor Bugbot & Pricing Documentation: https://docs.cursor.com/bugbot and https://cursor.com/pricing (Cursor Bugbot GitHub PR review capabilities, privacy mode, and commercial add-on/seat pricing documentation, referenced 2026-12-16).
- **[S7]** GitHub Copilot Code Review Documentation: https://docs.github.com/copilot/concepts/agents/code-review and https://github.com/features/copilot/plans (native GitHub Copilot PR review capabilities and plan bundling, referenced 2026-12-16).
- **[S8]** Graphite Reviewer & Pricing Documentation: https://graphite.dev/docs/graphite-reviewer and https://graphite.dev/pricing (Graphite Reviewer PR review capabilities, SaaS/GitHub integration, and commercial seat plans, referenced 2026-12-16).
- **[S9]** Martian Code Review Benchmark Methodology: https://github.com/withmartian/code-review-benchmark (public multi-repository precision, recall, and false-positive evaluation methodology, referenced 2026-12-16).
