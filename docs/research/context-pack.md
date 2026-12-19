# Study: graph-guided context packing (`DEVMAP_EXP_CONTEXT_PACK`)

- **Study ID**: `context-pack`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CONTEXT_PACK` (environment variable; `1|true|yes|on` enables it)
- **Code references**: removed on drop (previously `rust/devmap-query/src/engine/context_pack.rs`, `rust/devmap-cli/src/commands/context_pack.rs`, `rust/devmap-serve/src/mcp.rs` and `rust/devmap-serve/src/protocol.rs`, `rust/rank-eval/src/runs.rs`)
- **Status**: `drop`
- **Owning loop**: `devmap-query`
- **Measurements**: [graph-guided-context-packing.md](graph-guided-context-packing.md), from pull request #567 and the Stage 1 release-build five-repo evaluation (2026-12-18)

This file binds the flag to the research ledger. The measurements, the
reproduction commands and the failure analysis live in the report linked
above and are not repeated here.

## Pre-stated hypothesis

Seeding retrieval from two channels (the existing FTS5 symbol and docstring
search, plus BM25 over indexed file bodies and paths, fused by reciprocal rank)
and then packing a token-budgeted ego graph over the call graph finds the files
a natural-language question is about more often than `devmap ask`, which seeds
from symbol names and docstrings only. The hypothesis was written down with the
first measurements in #567, not before them; treat the numbers below as the
first trial, not a confirmation.

## Refuting result

The hypothesis is refuted if, on `benchmarks/retrieval-eval/stranger-labeled.jsonl`
scored with `rank-eval score` against the `devmap-ask` baseline, the
`context-pack` arm's paired MRR difference has a 95% bootstrap interval that
includes or falls below zero, or if a release (not debug) build cannot bring
p95 latency per query under 250 ms on a repository of about 3,000 files.

## Baseline comparison

Baseline: `devmap ask` (and `devmap ask --evidence`), with `dcgrep` BM25 (`A`)
as a second comparison arm.

- **Initial debug trial (#567, pre-v45 `ask_body_fts`):** On `W-stranger-nodocs`
  (n = 50, 2,000 resamples, seed 20261029, DevCouncil at 3,052 files),
  `context-pack` scored MRR 0.240 vs 0.142 for `devmap-ask` (+0.097, 95% CI
  [+0.010, +0.194]) and 0.201 for `dcgrep`; on `W-stranger-all` +0.087
  [-0.000, +0.183]; debug mean latency 4,433 ms.
- **Stage 1 release evaluation (2026-12-18, `opt-level=3`, `<store>.body_fts.sqlite`
  wired into `devmap build`, 5,000 bootstrap resamples, seed 20261029, $0 API spend):**
  - **Latency gate (< 250 ms p95 at ~3,000 files): FAIL.** DevCouncil HEAD
    (3,295 indexed files, 63,212 symbols, 258,315 edges, 39.8 MB body FTS
    sidecar, `csr_used=50/50`) measured mean **557.8 ms**, p50 **549.9 ms**,
    p95 **772.7 ms** (3.09x over budget). DevCouncil pinned `dbd0193a` (1,894
    files) measured p95 **456.6 ms** (cold) / **421.4 ms** (warm) on stranger
    queries and **491.5 ms** on commit subjects. Only smaller third-party repos
    (< 800 files) cleared 250 ms (`goreleaser` 147.8 ms, `starship` 125.0 ms,
    `hono` 103.6 ms, `pdm` 121.7 ms).
  - **Paired MRR CI gate (clearing zero on DevCouncil and external repos): FAIL.**
    With schema v45 `ask_body_fts` now built into `devmap ask` itself, release
    `devmap-ask` on DevCouncil `dbd0193a` rose to MRR 0.174 (plain) and 0.272
    (`--evidence`), outperforming `context-pack` (0.227 nodocs, 0.205 all).
    Paired MRR diffs against release `devmap-ask`:
    - DevCouncil `dbd0193a` `W-stranger-nodocs`: +0.053 [-0.063, +0.169] (**FAIL**)
    - DevCouncil `dbd0193a` `W-stranger-all`: +0.031 [-0.081, +0.139] (**FAIL**)
    - DevCouncil HEAD `W-stranger-nodocs` / `all`: +0.012 [-0.124, +0.143] / -0.016 [-0.142, +0.105] (**FAIL**)
    - DevCouncil `dbd0193a` `commit` (n=337 vs committed `ask`): +0.017 [-0.034, +0.070] (**FAIL**)
    - `goreleaser` (Go): `stranger-nodocs` +0.236 [-0.043, +0.501] (**FAIL**), `stranger-all` +0.022 [-0.171, +0.191] (**FAIL**), `commit` +0.057 [-0.010, +0.124] (**FAIL**)
    - `starship` (Rust): `stranger-nodocs` +0.017 [-0.222, +0.256] (**FAIL**), `stranger-all` +0.017 [-0.222, +0.256] (**FAIL**), `commit` +0.301 [+0.157, +0.441] (PASS, trails `dcgrep` 0.747)
    - `hono` (TS): `stranger-nodocs` +0.148 [+0.001, +0.322] (PASS), `stranger-all` +0.145 [-0.003, +0.321] (**FAIL**), `commit` +0.113 [+0.060, +0.167] (PASS, trails `dcgrep` 0.691)
    - `pdm` (Python): `stranger-nodocs` -0.066 [-0.249, +0.137] (**FAIL**), `stranger-all` -0.081 [-0.266, +0.126] (**FAIL**), `commit` -0.039 [-0.097, +0.018] (**FAIL**)
- **Stage 2 paired agent A/B (`agenttokens` Arm G, `manvibench --retrieval-arm`):**
  Skipped per the preregistered Stage 1 refutation gate ($0 paid API spend incurred).

## Decision

**Status: `drop`.** Both Stage 1 refutation conditions triggered: release-build
p95 latency at ~3,000 files is 772.7 ms (more than 3x the 250 ms budget) even
with `<store>.body_fts.sqlite` wired into `devmap build`, and paired MRR 95%
bootstrap intervals fail to clear zero on DevCouncil (`W-stranger-nodocs`,
`W-stranger-all`, `commit`) as well as `goreleaser`, `starship`, `hono`
(`stranger-all`), and `pdm` (negative across all three slices). Meanwhile,
`devmap ask --evidence` with v45 `ask_body_fts` already reaches MRR 0.272 on
DevCouncil `W-stranger-nodocs` without a separate sidecar or experimental tool.
Stage 2 live agent runs are therefore skipped at $0 API spend and the
experimental surface (`DEVMAP_EXP_CONTEXT_PACK`, `devmap context-pack`,
`devmap_context_pack`, `IpcCommand::ContextPack`, `engine/context_pack.rs`, and
`rank-eval context-pack`) is deleted in this change.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers, with `devmap-serve` and `devmap-cli`.
- **Disposition**: Dropped on 2026-12-18 after Stage 1 refutation. No handover
  to production is required.
- **Removal completed in this change**:
  - Deleted `rust/devmap-query/src/engine/context_pack.rs` and removed its
    re-exports and `StoreVerdict` impl (retaining `parse_exp_flag` in
    `change_risk.rs` for `DEVMAP_EXP_CHANGE_RISK`).
  - Deleted `rust/devmap-cli/src/commands/context_pack.rs` and removed
    `Commands::ContextPack` from `cli.rs`, `commands/mod.rs`, `presentation.rs`,
    and the presentation-stress exemption.
  - Removed `EXP_CONTEXT_PACK_TOOL` / `devmap_context_pack` from
    `rust/devmap-serve/src/mcp.rs` and `IpcCommand::ContextPack` from
    `rust/devmap-serve/src/protocol.rs`.
  - Removed the `context-pack` subcommand from `rust/rank-eval`.
  - Updated `docs/research/ledger.json` (`status: "drop"`).
- **Guardrails verified**: `CORE_TOOL_NAMES` and `protocols/devmap/tools.v1.json`
  were never modified; frozen benchmark records (`benchmarks/agenttokens/PREREG-DISCOVERY.md`
  and committed `benchmarks/retrieval-eval/**/runs/*.jsonl`) remain untouched;
  `scripts/check-research-ledger.mjs` passes with zero dangling
  `DEVMAP_EXP_CONTEXT_PACK` references.
