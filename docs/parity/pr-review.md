# PR Review Benchmark & Competitor Parity Matrix

This document tracks dated, source-backed feature and benchmark parity for **Manvi (`work.review.pr`)** and **DevCouncil (`prgate` + `dcverify`)** against five commercial automated PR reviewers: **CodeRabbit**, **Greptile**, **Cursor Bugbot**, **GitHub Copilot code review**, and **Graphite Reviewer**.

## Evidence & Non-Fabrication Policy

- Every non-`unverified` cell cites an explicit ISO date (`YYYY-MM-DD`) and a verifiable source (`[S1]`–`[S8]`, public product documentation, or a reproduced benchmark artifact).
- Every benchmark cell that has not been run on live binaries, loopback models, or public forks is explicitly marked **`unverified`**.
- Failed, timed-out, or skipped reviewer invocations (including missing binaries, missing bundles, checksum mismatches, and unavailable Lappi-PR sockets) are classified under `infra_failures` or `skipped_runs` in `benchmarks/pr_review_bench.py` and **never** counted as passes or zero-FP runs.
- Proprietary repositories must **never** be sent to third-party reviewers without `dc-redact` scrubbing and explicit user consent; public replays use only pinned public OSS fixtures (`benchmarks/pr_review_corpus/manifest.json`, frozen v1) and SHA-256 verified offline git bundles (`benchmarks/pr_review_corpus/v2/manifest.json`, v2).

---

## Parity Matrix

| Reviewer | Precision | Recall | FP/PR | Severity Accuracy | Wall-Clock Latency | $/review | Local-Model Support | Egress Redaction | Seat Pricing |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Manvi (`work.review.pr`)** | `1.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live loopback & ablations (`manvi_full`, `manvi_no_devmap`, `manvi_no_devcouncil`, `manvi_bare_llm`, `lappi_pr_plus_manvi_full`): `unverified` (2026-12-18, [S8]) | `1.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live loopback & ablations: `unverified` (2026-12-18, [S8]) | `0.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live loopback & ablations: `unverified` (2026-12-18, [S8]) | `1.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live loopback & ablations: `unverified` (2026-12-18, [S8]) | `p50 < 1ms` (v1 fixture replay, 2026-12-15, [S1]); v2 live loopback: `unverified` (2026-12-18, [S8]) | `$0.00` local loopback / fixture replay (2026-12-15, [S1], [S2]); Bedrock/Anthropic: `unverified` | Yes — loopback `local` provider (Ollama/vLLM/MLX/llama.cpp, 2026-12-15, [S2]) | Yes — `dcredact` (`dc-redact`) + built-in scrubber before egress (2026-12-15, [S2], [S3]) | Free & Open Source (`MIT OR Apache-2.0`), BYOK / local compute (2026-12-15, [S3]) |
| **DevCouncil (`prgate` + `dcverify`)** | `1.000` (`prgate` & `dcverify` v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live binaries: `unverified` (2026-12-18, [S8]) | `0.900` (`prgate`) / `0.400` (`dcverify`) (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live binaries: `unverified` (2026-12-18, [S8]) | `0.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live binaries: `unverified` (2026-12-18, [S8]) | `1.000` (v1 fixture replay, `n=3`, 2026-12-15, [S1]); v2 live binaries: `unverified` (2026-12-18, [S8]) | `p50 < 1ms` (v1 fixture replay, 2026-12-15, [S1]); v2 live binaries: `unverified` (2026-12-18, [S8]) | `$0.00` deterministic local binaries (2026-12-15, [S1], [S3]) | Yes — deterministic local Rust/Go binaries, no cloud LLM required (2026-12-15, [S3]) | Yes — `dcredact` (`dc-redact`) standalone binary & crate (2026-12-15, [S3]) | Free & Open Source (`MIT OR Apache-2.0`), $0/seat (2026-12-15, [S3]) |
| **CodeRabbit** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public tiered seat plans documented at `docs.coderabbit.ai/management/plans` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S4]) |
| **Greptile** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Public seat pricing tiers documented at `www.greptile.com/pricing` (exact live USD tier figures: `unverified`, checked 2026-12-15, [S5]) |
| **Cursor Bugbot** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |
| **GitHub Copilot code review** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | Bundled in GitHub Copilot plans per native code review docs (`docs.github.com/copilot/concepts/agents/code-review`, exact plan pricing: `unverified`, checked 2026-12-15, [S6]) |
| **Graphite Reviewer** | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` | `unverified` |

---

## Reproducing the Benchmark

Run the offline hermetic v2 live benchmark (`Rust`, `Go`, `TypeScript`, `Swift`, `Python` SHA-256 verified git bundles, `n >= 3` repeats, zero regex fallback):

```bash
python3 benchmarks/pr_review_bench.py \
  --corpus benchmarks/pr_review_corpus/v2/manifest.json \
  --mode live \
  --repeats 3 \
  --manvi-bin /path/to/manvi \
  --devcouncil-bin /path/to/devcouncil \
  --dcverify-bin /path/to/dcverify \
  --lappi-socket /path/to/qd.sock \
  --out /tmp/pr-review-live-run
```

Committed dated v2 hermetic run artifact (2026-12-18):
- Summary: `benchmarks/results/pr-review-2026-12-18/summary.json`
- Records: `benchmarks/results/pr-review-2026-12-18/records.json`

To gate a pipeline change inline against a provenance-attested baseline with paired deltas, integration lifts (`devmap`, `devcouncil`, `lappi_pr`), and percentile bootstrap 95% CIs (both `--baseline` and the standalone comparator fail closed on mismatched `schema_version`, `corpus_version`, `execution_mode`, provider, model, endpoint, or missing legacy provenance):

```bash
python3 benchmarks/pr_review_bench.py \
  --corpus benchmarks/pr_review_corpus/v2/manifest.json \
  --mode live \
  --repeats 3 \
  --baseline /path/to/attested-baseline/summary.json \
  --out /tmp/pr-review-candidate
```

To compare any two previously saved `summary.json` files offline without re-running the live benchmark suite:

```bash
python3 benchmarks/compare_pr_review_runs.py \
  --baseline /path/to/old/summary.json \
  --candidate /path/to/new/summary.json
```

Historical pre-provenance summaries (such as `benchmarks/results/pr-review-2026-12-18/summary.json` and `benchmarks/results/pr-review-2026-12-21-v3/summary.json`) are rejected by default because they lack signed model, endpoint, and binary commit provenance. Pass `--allow-legacy-baseline` explicitly if you intentionally want to compute unattested deltas against a legacy artifact (for example, `python3 benchmarks/compare_pr_review_runs.py --baseline benchmarks/results/pr-review-2026-12-18/summary.json --candidate /tmp/pr-review-candidate/summary.json --allow-legacy-baseline`).

To package a new pinned public OSS pull request into a SHA-256 verified standalone git bundle without modifying frozen v1 or v2 manifests:

```bash
python3 benchmarks/package_pr_corpus.py bundle \
  --source-repo /path/to/public-oss-repo \
  --base <base_sha> \
  --head <head_sha> \
  --out benchmarks/pr_review_corpus/v2/bundles/<case-id>.gitbundle
```

To score recorded public-fork competitor runs (must satisfy `file:line` citation and `evidence_snippet` checks):

```bash
python3 benchmarks/pr_review_bench.py \
  --repeats 3 \
  --competitor-results /path/to/public-fork-captures \
  --out /tmp/pr-review-with-competitors
```

Validate the v1 and v2 corpora, harness, severity adapter, live-mode non-fallback, statistical invariants, and this parity matrix:

```bash
pytest benchmarks/test_pr_review_bench.py
```

---

## Dated Sources

- **[S1]** `benchmarks/pr_review_bench.py` and `benchmarks/pr_review_corpus/manifest.json` (frozen corpus `v1.0.0`, 15 pinned public OSS PRs across Go, Rust, TypeScript, Python, and Java; fixture-replay baseline reproduced 2026-12-15).
- **[S2]** `Manvi/docs/CLI_AND_CONFIGURATION.md` (`MANVI_PR_REVIEW_PROVIDER`, `MANVI_REDACT_BINARY`, loopback local model support and `dcredact` egress redaction for `work.review.pr`, verified 2026-12-15).
- **[S3]** `DevCouncil/docs/STACK.md` and `DevCouncil/docs/cli-reference.md` (MIT OR Apache-2.0 licensing, local deterministic binaries `devcouncil pr-gate`, `dcverify`, and `dcredact`, verified 2026-12-15).
- **[S4]** CodeRabbit Plans Documentation: https://docs.coderabbit.ai/management/plans (public tiered seat plan documentation, referenced 2026-12-15).
- **[S5]** Greptile Pricing Page: https://www.greptile.com/pricing (public seat pricing and codebase-aware PR review tiers, referenced 2026-12-15).
- **[S6]** GitHub Copilot Code Review Documentation: https://docs.github.com/copilot/concepts/agents/code-review (native GitHub Copilot PR review capabilities, referenced 2026-12-15).
- **[S7]** Martian Code Review Benchmark Methodology: https://github.com/withmartian/code-review-benchmark (public multi-repository precision, recall, and false-positive evaluation methodology, referenced 2026-12-15).
- **[S8]** `benchmarks/pr_review_corpus/v2/manifest.json` (`v2.0.0`, 15 SHA-256 verified standalone git bundles across Rust, Go, TypeScript, Swift, and Python) and committed offline live run `benchmarks/results/pr-review-2026-12-18/summary.json` (generated 2026-12-18; unrun host binaries, loopback LLM server, and Lappi-PR socket recorded explicitly as `infra_failures` / `unverified` with zero regex fallback).
