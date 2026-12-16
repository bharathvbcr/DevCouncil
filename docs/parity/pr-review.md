# PR Review Benchmark & Competitor Parity Matrix

This document tracks dated, source-backed feature and benchmark parity for **Manvi (`work.review.pr`)** (with 2x2 DevMap/DevCouncil ablations) and **DevCouncil (`pr-gate` + `dcverify`)** against five commercial automated PR reviewers: **CodeRabbit**, **Greptile**, **Cursor Bugbot**, **GitHub Copilot code review**, and **Graphite Reviewer**.

The benchmark corpus (`benchmarks/pr_review_corpus/manifest.json`, `v2.0.0`) packages **15 real public OSS pull requests** across **Go, Rust, TypeScript, Swift, and Python** as checksum-verified, size-bounded shallow git bundles that unpack 100% offline into isolated worktrees with zero regex fixture replay.

## Evidence & Non-Fabrication Policy

- Every non-`unverified` cell cites an explicit ISO date (`YYYY-MM-DD`) and a verifiable source (`[S1]`–`[S9]`, public product documentation, or a reproduced benchmark artifact in `benchmarks/results/pr-review-baseline/summary.json`).
- Every benchmark cell that has not been executed with live credentials, a live LLM provider, or public-fork GitHub App installations is explicitly marked **`unverified`**.
- Failed, rate-limited, missing-app, timed-out, or skipped reviewer invocations are classified under `infra_failures` or `skipped_runs` in `benchmarks/pr_review_bench.py` and **never** counted as passes or zero-FP runs.
- Proprietary repositories (`is_public_oss: false`) must **never** be sent to third-party reviewers unless both `dc-redact` (`dcredact`) scrubbing and explicit `--consent-third-party-redacted` approval are active; public fork replays use only pinned public OSS bundles from `benchmarks/pr_review_corpus/manifest.json`.
- Every reproduced competitor cell must carry provenance metadata (`captured_at`, `mirror_repo`, `pr_url`, `head_sha`, `bot_login`) emitted by `benchmarks/fork_replay.py`.

---

## Parity Matrix

| Reviewer | Precision | Recall | FP/PR | Severity Accuracy | Wall-Clock Latency | $/review | Local-Model Support | Egress Redaction | Seat Pricing |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Manvi (`work.review.pr`)** | `unverified` (live LLM credentials required; `n=3` harness ready, 2026-12-16, [S1]) | `unverified` (live LLM credentials required, 2026-12-16, [S1]) | `unverified` (live LLM credentials required, 2026-12-16, [S1]) | `unverified` (live LLM credentials required, 2026-12-16, [S1]) | `unverified` (live LLM credentials required, 2026-12-16, [S1]) | `$0.00` loopback local provider (2026-12-16, [S2]); Bedrock/Anthropic: `unverified` | Yes — loopback `local` provider (Ollama/vLLM/MLX/llama.cpp, 2026-12-16, [S2]) | Yes — `dcredact` (`dc-redact`) + built-in scrubber before egress (2026-12-16, [S2], [S3]) | Free & Open Source (`MIT OR Apache-2.0`), BYOK / local compute (2026-12-16, [S3]) |
| **DevCouncil (`pr-gate` + `dcverify`)** | `0.000` (`dcverify` `45/45` usable; `pr-gate` `18/45` usable, `27` degraded in `infra_failures`; deterministic rigor/gate baseline, `n=3`, 2026-12-16, [S1]) | `0.000` (`dcverify` & `pr-gate` deterministic rigor checks only; semantic bugs require LLM arm, `n=3`, 2026-12-16, [S1]) | `0.000` (`dcverify`) / `17.500` (`pr-gate` advisory/coverage notices) (`n=3`, 2026-12-16, [S1]) | `0.000` (no TP matches for deterministic-only checks, `n=3`, 2026-12-16, [S1]) | `p50 6.2ms` (`dcverify`) / `p50 3.42s` (`pr-gate` + DevMap build) (`n=3`, 2026-12-16, [S1]) | `$0.00` deterministic local binaries (2026-12-16, [S1], [S3]) | Yes — deterministic local Rust/Go binaries, no cloud LLM required (2026-12-16, [S3]) | Yes — `dcredact` (`dc-redact`) standalone binary & crate (2026-12-16, [S3]) | Free & Open Source (`MIT OR Apache-2.0`), $0/seat (2026-12-16, [S3]) |
| **CodeRabbit** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public tiered seat plans documented at `docs.coderabbit.ai/management/plans` (live USD tiers: `unverified`, checked 2026-12-16, [S4]) |
| **Greptile** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public seat pricing tiers documented at `www.greptile.com/pricing` (live USD tiers: `unverified`, checked 2026-12-16, [S5]) |
| **Cursor Bugbot** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Documented as Cursor Bugbot PR review add-on at `docs.cursor.com/bugbot` and `cursor.com/pricing` (live USD tiers: `unverified`, checked 2026-12-16, [S6]) |
| **GitHub Copilot code review** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Bundled in GitHub Copilot plans per `docs.github.com/copilot/concepts/agents/code-review` (live USD tiers: `unverified`, checked 2026-12-16, [S7]) |
| **Graphite Reviewer** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Documented in Graphite Reviewer plans at `graphite.dev/docs/graphite-reviewer` and `graphite.dev/pricing` (live USD tiers: `unverified`, checked 2026-12-16, [S8]) |

---

## 2x2 DevMap & DevCouncil Ablation Matrix

Manvi exposes `--no-devmap` (`disable_devmap`) and `--no-devcouncil` (`disable_devcouncil`) flags in `manvi review` and `work.review.pr` so `benchmarks/pr_review_bench.py` measures paired ablation lift (`devmap_lift`, `devcouncil_lift`, `combined_lift`) across `n >= 3` repeats:

| Ablation Arm | DevMap | DevCouncil (`pr-gate`/`dcverify`) | CLI Flags | Status (2026-12-16, [S1]) |
| --- | --- | --- | --- | --- |
| `manvi_full` | Enabled | Enabled | *(default)* | `unverified` (requires live LLM provider / loopback model server) |
| `manvi_no_devmap` | Disabled | Enabled | `--no-devmap` | `unverified` (requires live LLM provider / loopback model server) |
| `manvi_no_devcouncil` | Enabled | Disabled | `--no-devcouncil` | `unverified` (requires live LLM provider / loopback model server) |
| `manvi_no_devmap_no_devcouncil` | Disabled | Disabled | `--no-devmap --no-devcouncil` | `unverified` (requires live LLM provider / loopback model server) |

---

## Reproducing the Benchmark

Run the hermetic 5-language live benchmark (`Rust`, `Go`, `TypeScript`, `Swift`, `Python`; `n >= 3` repeats) against the checksum-verified shallow git bundles:

```bash
python3 benchmarks/pr_review_bench.py \
  --mode live \
  --repeats 3 \
  --manvi-bin /path/to/manvi \
  --devcouncil-bin /path/to/devcouncil \
  --dcverify-bin /path/to/dcverify \
  --devmap-bin /path/to/devmap \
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

### Automated Public-Fork Competitor Replay

To capture fresh reviews from installed commercial GitHub Apps on dedicated public OSS mirror forks and score them with provenance metadata:

```bash
python3 benchmarks/fork_replay.py \
  --mirror-repo your-org/pr-review-bench-mirror \
  --arms coderabbit,greptile,cursor_bugbot,github_copilot,graphite_reviewer \
  --repeats 3 \
  --out /tmp/competitor-results

python3 benchmarks/pr_review_bench.py \
  --mode live \
  --repeats 3 \
  --competitor-results /tmp/competitor-results \
  --out /tmp/pr-review-with-competitors
```

Validate the corpus bundles, checksums, offline worktree resolution, harness, fork-replay orchestrator, baseline, and parity matrix:

```bash
pytest benchmarks/test_pr_review_bench.py
```

---

## Dated Sources

- **[S1]** `benchmarks/pr_review_bench.py`, `benchmarks/pr_review_corpus/manifest.json`, and `benchmarks/results/pr-review-baseline/summary.json` (corpus `v2.0.0`, 15 hermetic shallow git bundles across Go, Rust, TypeScript, Swift, and Python; live `devcouncil_prgate` and `devcouncil_dcverify` baseline reproduced 2026-12-16).
- **[S2]** `Manvi/docs/CLI_AND_CONFIGURATION.md` and `Manvi/manvi/cmd/manvi/review.go` (`MANVI_PR_REVIEW_PROVIDER`, `MANVI_REDACT_BINARY`, `--no-devmap`, `--no-devcouncil`, loopback local model support and `dcredact` egress redaction for `work.review.pr`, verified 2026-12-16).
- **[S3]** `DevCouncil/docs/STACK.md` and `DevCouncil/docs/cli-reference.md` (MIT OR Apache-2.0 licensing, local deterministic binaries `devcouncil pr-gate`, `dcverify`, `devmap`, and `dcredact`, verified 2026-12-16).
- **[S4]** CodeRabbit Plans Documentation: https://docs.coderabbit.ai/management/plans (public tiered seat plan documentation, checked 2026-12-16).
- **[S5]** Greptile Pricing Page: https://www.greptile.com/pricing (public seat pricing and codebase-aware PR review tiers, checked 2026-12-16).
- **[S6]** Cursor Bugbot Documentation & Pricing: https://docs.cursor.com/bugbot and https://cursor.com/pricing (automated PR bug detection add-on documentation, checked 2026-12-16).
- **[S7]** GitHub Copilot Code Review Documentation: https://docs.github.com/copilot/concepts/agents/code-review (native GitHub Copilot PR review capabilities, checked 2026-12-16).
- **[S8]** Graphite Reviewer Documentation & Pricing: https://graphite.dev/docs/graphite-reviewer and https://graphite.dev/pricing (AI PR reviewer documentation and seat plans, checked 2026-12-16).
- **[S9]** Martian Code Review Benchmark Methodology: https://github.com/withmartian/code-review-benchmark (public multi-repository precision, recall, and false-positive evaluation methodology, checked 2026-12-16).
