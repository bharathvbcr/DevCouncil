# Study: graph-guided context packing (`DEVMAP_EXP_CONTEXT_PACK`)

- **Study ID**: `context-pack`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CONTEXT_PACK` (environment variable; `1|true|yes|on` enables it)
- **Code references**: `rust/devmap-query/src/engine/context_pack.rs`, `rust/devmap-cli/src/cli.rs` (`devmap context-pack`), `rust/devmap-serve/src/mcp.rs` and `rust/devmap-serve/src/protocol.rs` (`devmap_context_pack`), `rust/rank-eval/src/runs.rs` (`context-pack` arm)
- **Status**: `iterate`
- **Owning loop**: `devmap-query`
- **Measurements**: [graph-guided-context-packing.md](graph-guided-context-packing.md), from pull request #567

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

Baseline: `devmap ask` (and `devmap ask --evidence`), with `dcgrep` BM25 as a
second comparison arm. All release measurements below use `devmap.sqlite`
schema v45 (`ask_body_fts` inside `devmap.sqlite`, zero `.body_fts.sqlite`
sidecar files on disk), 5,000 bootstrap resamples, seed `20261029`, sequential
release binaries (`--no-daemon --no-freshness-walk`):

- **DevCouncil HEAD (3,295 files, 63,212 symbols, 258,315 edges, n = 50):**
  - `W-stranger-nodocs`: `context-pack` MRR `0.214` [0.125, 0.310] vs
    `devmap-ask` `0.180` [0.094, 0.275] (**paired diff `+0.034`, 95% CI
    `[-0.095, +0.159]`**, includes zero); `devmap-ask-evidence` `0.270`
    (`+0.091 [+0.046, +0.144]`); `dcgrep` `0.217`.
  - `W-stranger-all`: `context-pack` MRR `0.190` [0.108, 0.279] vs
    `devmap-ask` `0.180` (**paired diff `+0.011`, 95% CI `[-0.115, +0.130]`**,
    includes zero); `devmap-ask-evidence` `0.270`; `dcgrep` `0.194`.
  - **Release latency:** `context-pack` mean **544.2 ms**, p50 **529.5 ms**,
    **p95 732.8 ms** (vs `devmap-ask` mean 1,022.0 ms / p95 1,065.6 ms,
    `devmap-ask-evidence` mean 1,449.7 ms / p95 1,502.2 ms). Down ~8.1× from
    4,433 ms debug, but **above the 250 ms p95 gate** at ~3k files.
- **DevCouncil pinned `dbd0193a` (1,894 files, n = 50):**
  - `W-stranger-nodocs`: `context-pack` `0.264` vs `devmap-ask` `0.173`
    (paired diff `+0.090 [-0.016, +0.196]`, includes zero);
    `devmap-ask-evidence` `0.287`.
  - `W-stranger-all`: `context-pack` `0.247` vs `devmap-ask` `0.173`
    (paired diff `+0.074 [-0.026, +0.172]`, includes zero);
    `devmap-ask-evidence` `0.277`.
  - **Release latency:** mean 354.7 ms, p50 327.4 ms, p95 604.8 ms.
- **Pinned third-party repos (`stranger-nodocs`, n = 15 each; `commit`, n = 41–232):**
  - `goreleaser` (Go): stranger-nodocs `+0.236 [+0.004, +0.478]` (clears zero,
    trails `dcgrep` 0.559); commit `+0.054 [-0.014, +0.124]` (includes zero,
    trails `devmap-ask-evidence` 0.517). Release p95: 133.8 ms.
  - `starship` (Rust): stranger-nodocs `-0.073 [-0.211, +0.044]` (negative);
    commit `+0.032 [-0.083, +0.147]` (includes zero). Release p95: 114.7 ms.
  - `hono` (TS): stranger-nodocs `+0.094 [-0.130, +0.311]` (includes zero);
    commit **`-0.098 [-0.155, -0.044]`** (significantly worse than `devmap-ask`).
    Release p95: 84.7 ms.
  - `pdm` (Python): stranger-nodocs `+0.168 [-0.005, +0.368]` (includes zero);
    commit `+0.045 [-0.013, +0.101]` (includes zero, trails
    `devmap-ask-evidence` 0.596). Release p95: 105.1 ms.
- Full tables (including `stranger-all` and `commit-subjects` across all four
  external repos) are in
  [graph-guided-context-packing.md](graph-guided-context-packing.md). The
  paired live agent arms (`agenttokens` arm G, `manvibench --retrieval-arm`)
  were not run because both offline refutation gates failed first.

## Decision

**Hypothesis refuted — recommended decision: `drop`** (ledger `status` remains
`iterate` until a dedicated cleanup PR deletes `DEVMAP_EXP_CONTEXT_PACK` and
the experimental surface in one atomic change, as required by
`scripts/check-research-ledger.mjs`).

Both pre-stated refutation rules triggered after replacing `<store>.body_fts.sqlite`
with `ask_body_fts`:
1. Release-build p95 latency on DevCouncil (3,295 files) is **732.8 ms**
   (p50 **529.5 ms**), exceeding the **250 ms p95** gate.
2. Paired MRR 95% bootstrap CIs against v45 `devmap-ask` include zero on both
   DevCouncil slices (`W-stranger-nodocs` `[-0.095, +0.159]`, `W-stranger-all`
   `[-0.115, +0.130]`) and on 3 of 4 external `stranger-nodocs` slices
   (`starship`, `hono`, `pdm`) plus all 4 external `commit` slices (with
   `hono-commit` significantly negative at `[-0.155, -0.044]`). Because schema
   v45 gave `devmap ask` and `devmap ask --evidence` direct `ask_body_fts`
   seeding, `devmap ask --evidence` now outperforms `context-pack` on 11 of 14
   measured slices.

Keep `DEVMAP_EXP_CONTEXT_PACK` off by default, omitted from `tools/list`,
`CORE_TOOL_NAMES`, and `protocols/devmap/tools.v1.json`.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (the packer), with `devmap-serve` and
  `devmap-cli` for the two surfaces.
- **Completed iteration**: replaced `<store>.body_fts.sqlite` with
  `Store::ask_body_fts_file_candidates` over `ask_body_fts` in `devmap.sqlite`
  (zero sidecar files on disk, preserving secret-path exclusion), removed
  unused sidecar build/query helpers, and ran the release-build DevCouncil and
  four-repo external benchmark.
- **Next action (drop cleanup)**: open a follow-up PR that sets `status` to
  `drop` in `docs/research/ledger.json` and deletes `DEVMAP_EXP_CONTEXT_PACK`,
  `devmap context-pack`, `devmap_context_pack`, and `context_pack.rs` in the
  same change. Do not spend paid LLM agent-benchmark dollars on `ArmG`.
- **Guardrails**: the default MCP tool list and the committed tool contract must
  not change while the flag exists.
