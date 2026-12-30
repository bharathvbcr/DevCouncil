# Study: graph-guided context packing (`DEVMAP_EXP_CONTEXT_PACK`)

- **Study ID**: `context-pack`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CONTEXT_PACK` (environment variable; retired and removed from code)
- **Code references** (all removed; the last commit that has them is `8b4344ae`): `rust/devmap-query/src/engine/context_pack.rs`, `rust/devmap-cli/src/cli.rs` (`devmap context-pack`), `rust/devmap-serve/src/mcp.rs` and `rust/devmap-serve/src/protocol.rs` (`devmap_context_pack`), `rust/rank-eval/src/runs.rs` (`context-pack` arm), `benchmarks/agenttokens` (arm G)
- **Status**: `drop` (2026-12-30)
- **Owning loop**: `devmap-query`
- **Measurements**: [graph-guided-context-packing.md](graph-guided-context-packing.md), from pull request #567, and the Stage 1 release-build evaluation of 2026-12-18 reported in #740

This file binds the retired flag to the research ledger. The measurements, the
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
second comparison arm. On the `W-stranger-nodocs` slice (n = 50, 2,000
bootstrap resamples, seed 20261029, DevCouncil itself at 3,052 files),
#567 reports MRR 0.240 for `context-pack` against 0.142 for `devmap-ask`
(paired difference +0.097, 95% CI [+0.010, +0.194]) and 0.201 for `dcgrep`.
On `W-stranger-all` the paired difference is +0.087 with a 95% CI of
[-0.000, +0.183], which does not clear zero. Latency was measured on a debug
build only: mean 4,433 ms per query against about 607 ms for `devmap ask`.
The paired agent arms (`agenttokens` arm G, `manvibench --retrieval-arm`)
were not run.

### Stage 1 release-build evaluation (2026-12-18)

Reported in pull request #740 (closed without merging); the tables and
commands are in section 5 of the report. It wired the
`<store>.body_fts.sqlite` sidecar into `devmap build` on that branch. Main never
did, so this is not a measurement of what main built, and it was not repeated
here.

- **Latency gate (p95 under 250 ms at about 3,000 files): FAIL.** p95 772.7 ms
  (mean 557.8 ms) on DevCouncil at 3,295 files.
- **Paired MRR gate (interval above zero): FAIL.** Against a release
  `devmap-ask` that includes `ask_body_fts`, on DevCouncil `dbd0193a`:
  `W-stranger-nodocs` +0.053 [-0.063, +0.169], `W-stranger-all` +0.031
  [-0.081, +0.139] (5,000 resamples, seed 20261029). `devmap ask --evidence`
  scored MRR 0.272 on `W-stranger-nodocs`, against 0.227 for `context-pack`.
- **Four external repositories:** the interval cleared zero on 3 of 12 slices.
- The paired agent arms were not run.

## Decision

**Status: `drop` (study closed 2026-12-30, approved by the repository
owner).** The Stage 1 evaluation met the refuting result on both counts: p95
latency was 772.7 ms against a limit of 250 ms, and the paired MRR interval
includes zero on both slices.

Removed in the same change: `DEVMAP_EXP_CONTEXT_PACK`, the packer
(`rust/devmap-query/src/engine/context_pack.rs`), the `devmap context-pack`
command, the `devmap_context_pack` MCP tool and its daemon request, and the
`rank-eval context-pack` arm. Arm G of `benchmarks/agenttokens` went with them,
because without the packer it is arm F again. None of the DevMap parts was on
by default or in `protocols/devmap/tools.v1.json`. `devmap ask --evidence`,
which scored higher on `W-stranger-nodocs`, stays.

## Owning-loop handover spec

- **Owner**: none; the study is closed.
- **Next step**: none.
- **Reopening**: a new study needs a new flag and a hypothesis written down
  before the first measurement. It would first have to decide how the body index
  gets built (`devmap build` never built the sidecar), and must meet the gates
  this one failed: both slices clear zero on the paired MRR interval, and
  release-build p95 is under 250 ms at about 3,000 files. The code to start
  from is at commit `8b4344ae`.
