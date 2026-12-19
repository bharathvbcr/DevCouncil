# Study: graph-guided context packing (`DEVMAP_EXP_CONTEXT_PACK`)

- **Study ID**: `context-pack`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CONTEXT_PACK` (environment variable; `1|true|yes|on` enables it)
- **Code references**: `rust/devmap-query/src/engine/context_pack.rs`, `rust/devmap-cli/src/commands/build.rs` and `rust/devmap-cli/src/commands/context_pack.rs` (`devmap context-pack`), `rust/devmap-serve/src/mcp.rs` and `rust/devmap-serve/src/protocol.rs` (`devmap_context_pack`), `rust/rank-eval/src/runs.rs` (`context-pack` arm)
- **Status**: `iterate` (refuted on release offline eval; **recommend `drop`** in a dedicated cleanup PR that removes the flag from code)
- **Owning loop**: `devmap-query`
- **Measurements**: [graph-guided-context-packing.md](graph-guided-context-packing.md) (initial debug trial in PR #567; release-build post-FTS5 + external 4-repo offline evaluation on 2026-12-18)

This file binds the flag to the research ledger. The full per-repository
tables, reproduction commands, and failure analysis live in the report linked
above.

## Pre-stated hypothesis

Seeding retrieval from two channels (the existing FTS5 symbol and docstring
search, plus BM25 over indexed file bodies and paths, fused by reciprocal rank)
and then packing a token-budgeted ego graph over the call graph finds the files
a natural-language question is about more often than `devmap ask`, which seeds
from symbol names and docstrings only. The hypothesis was written down with the
first measurements in #567, not before them; the 2026-12-18 release-build run
with `<store>.body_fts.sqlite` wired and four pinned third-party repositories
is the confirmatory offline test.

## Refuting result

The hypothesis is refuted if, on `benchmarks/retrieval-eval/stranger-labeled.jsonl`
scored with `rank-eval score` against the `devmap-ask` baseline, the
`context-pack` arm's paired MRR difference has a 95% bootstrap interval that
includes or falls below zero, or if a release (not debug) build cannot bring
p95 latency per query under 250 ms on a repository of about 3,000 files.

**Outcome (2026-12-18): REFUTED on both gates.**

1. **Latency gate (`< 250 ms` p95 at ~3,000 files) — FAIL:** With
   `<store>.body_fts.sqlite` wired into `devmap build` / `devmap context-pack`
   behind `DEVMAP_EXP_CONTEXT_PACK=1`, a `--release` build on DevCouncil HEAD
   (3,296 indexed files, 3,285 FTS rows / 37.98 MiB) measured mean **500.2 ms**,
   p50 **485.2 ms**, **p95 687.3 ms** (cold CLI process spawn per query,
   `--no-daemon --no-freshness-walk`; CSR used 50/50; byte-identical
   determinism). Even on DevCouncil pinned `dbd0193a` (1,894 files), release
   p95 was **393.7 ms**. On smaller third-party repos (351–769 files), release
   p95 passed 250 ms (`goreleaser` 132.6–142.8 ms, `starship` 107.0–111.4 ms,
   `hono` 83.3–92.0 ms, `pdm` 101.6–164.3 ms).
2. **Paired MRR gate (95% bootstrap CI strictly `> 0` vs `devmap-ask`, seed `20261029`) — FAIL:**
   - **DevCouncil HEAD (3,296 files, n = 50, 2,000 resamples):**
     `W-stranger-nodocs` MRR `0.186` vs `devmap-ask` `0.180` (paired diff
     **+0.006 [-0.132, +0.150]**) and `W-stranger-all` MRR `0.158` vs
     `devmap-ask` `0.180` (paired diff **-0.022 [-0.150, +0.106]**). Native
     `devmap-ask --evidence` (now backed by `ask_body_fts` v45) scored `0.270`
     MRR on both slices, beating `context-pack` by +0.084 / +0.112.
   - **DevCouncil pinned `dbd0193a` (1,894 files, n = 50, 5,000 resamples):**
     `W-stranger-nodocs` **+0.053 [-0.063, +0.169]** (`0.227` vs `0.174`),
     `W-stranger-all` **+0.031 [-0.081, +0.139]** (`0.205` vs `0.174`).
   - **Pinned third-party repos (`goreleaser`, `starship`, `hono`, `pdm`, 5,000 resamples):**
     `context-pack` cleared zero vs `devmap-ask` on both stranger slices only on
     `hono` (+0.157 [+0.042, +0.295] nodocs; +0.158 [+0.044, +0.295] all),
     included zero on `goreleaser`, `pdm`, and `starship` stranger slices,
     regressed significantly vs `devmap-ask` on `starship-commit` (-0.099
     [-0.191, -0.015]), and regressed significantly vs `dcgrep` on
     `hono-commit` (-0.147 [-0.200, -0.094]), `pdm-commit` (-0.093
     [-0.146, -0.041]), and `starship-stranger-nodocs` (-0.209 [-0.365, -0.082]).

## Baseline comparison

Baseline: `devmap ask`, `devmap ask --evidence`, and `dcgrep rank` (BM25
`code-v1`). On DevCouncil HEAD (3,296 files, n = 50, seed `20261029`, 2,000
resamples), release `context-pack` scored MRR `0.186` (`W-stranger-nodocs`) and
`0.158` (`W-stranger-all`), compared to `0.180` for `devmap-ask`, `0.270` for
`devmap-ask --evidence`, and `0.215` / `0.188` for committed `dcgrep`. Release
latency was 500.2 ms mean / 687.3 ms p95 for `context-pack` vs 953.1 ms mean /
987.5 ms p95 for `devmap-ask` and 1,379.3 ms mean / 1,420.6 ms p95 for
`devmap-ask --evidence`. Full commit-subject and stranger-labeled tables for
DevCouncil, `goreleaser`, `starship`, `hono`, and `pdm` are recorded in
[graph-guided-context-packing.md](graph-guided-context-packing.md). The paired
live agent arms (`agenttokens` arm G, `manvibench --retrieval-arm`) have not
been run and should not be run given the offline refutation.

## Decision

**Refuted — recommend `drop`.** Keep `DEVMAP_EXP_CONTEXT_PACK` gated and off by
default in this study PR (retaining `status: "iterate"` in
`docs/research/ledger.json` until the cleanup PR removes the flag, as required
by `scripts/check-research-ledger.mjs`), and do **not** promote
`devmap_context_pack` into `CORE_TOOL_NAMES`, default MCP `tools/list`, or
`protocols/devmap/tools.v1.json`. Both pre-stated refutation thresholds fired on
the release offline evaluation (`p95 = 687.3 ms >= 250 ms` on DevCouncil HEAD;
paired MRR 95% CIs vs `devmap-ask` include zero on both DevCouncil stranger
slices and 3 of 4 external repos). Native `devmap ask --evidence` (with
`ask_body_fts` v45) already delivers higher MRR (`0.270` vs `0.186` on
DevCouncil HEAD) without maintaining a separate `<store>.body_fts.sqlite`
sidecar or experimental MCP surface.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (the packer), with `devmap-serve` and
  `devmap-cli` for the two surfaces.
- **Next action (recommended `drop`)**: Open a dedicated cleanup PR that sets
  `status` to `"drop"` in `docs/research/ledger.json` and removes
  `DEVMAP_EXP_CONTEXT_PACK`, `rust/devmap-query/src/engine/context_pack.rs`,
  `devmap context-pack`, `devmap_context_pack`, and the `<store>.body_fts.sqlite`
  sidecar in the same change.
- **If an owner chooses to iterate instead of dropping**: Do not run paid agent
  arms until a release build achieves `< 250 ms` p95 at ~3,000 files (e.g., via
  daemon/in-process reuse rather than cold CLI spawn) AND clears zero on paired
  MRR vs `devmap-ask --evidence` (not just plain `devmap-ask`) across DevCouncil
  and the four pinned third-party repositories.
- **Guardrails**: The default MCP tool list (`tools/list`, `CORE_TOOL_NAMES`)
  and `protocols/devmap/tools.v1.json` must remain unchanged while the flag
  exists.
