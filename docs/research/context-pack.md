# Study: graph-guided context packing (`DEVMAP_EXP_CONTEXT_PACK`)

- **Study ID**: `context-pack`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_CONTEXT_PACK` (environment variable; `1|true|yes|on` enables it)
- **Code references**: `rust/devmap-query/src/engine/context_pack.rs`, `rust/devmap-cli/src/cli.rs` (`devmap context-pack`), `rust/devmap-serve/src/mcp.rs` and `rust/devmap-serve/src/protocol.rs` (`devmap_context_pack`), `rust/rank-eval/src/runs.rs` (`context-pack` arm)
- **Status**: `iterate`
- **Owning loop**: `devmap-query`
- **Measurements**: [graph-guided-context-packing.md](graph-guided-context-packing.md), from pull request #567, and the Stage 1 release-build evaluation of 2026-12-18 reported in #740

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
second comparison arm. On the `W-stranger-nodocs` slice (n = 50, 2,000
bootstrap resamples, seed 20261029, DevCouncil itself at 3,052 files),
#567 reports MRR 0.240 for `context-pack` against 0.142 for `devmap-ask`
(paired difference +0.097, 95% CI [+0.010, +0.194]) and 0.201 for `dcgrep`.
On `W-stranger-all` the paired difference is +0.087 with a 95% CI of
[-0.000, +0.183], which does not clear zero. Latency was measured on a debug
build only: mean 4,433 ms per query against about 607 ms for `devmap ask`.
The paired agent arms (`agenttokens` arm G, `manvibench --retrieval-arm`)
have not been run.

### Stage 1 release-build evaluation (2026-12-18)

Reported in pull request #740 (closed without merging); the tables and
commands are in section 5 of the report. It wired the
`<store>.body_fts.sqlite` sidecar into `devmap build` on that branch. Main does
not, so this is not a measurement of what main builds today, and it has not
been repeated here.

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

**Status: `iterate`, with drop recommended pending an owner decision.** The
Stage 1 evaluation met the refuting result on both counts. Whether to drop the
experiment is the owner's call and has not been made, so the ledger status and
all code are unchanged: the tool stays behind `DEVMAP_EXP_CONTEXT_PACK`, off
by default, omitted from `tools/list`, `CORE_TOOL_NAMES` and
`protocols/devmap/tools.v1.json`, and refused by `devmap context-pack` when
the variable is unset. Do not promote it.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (the packer), with `devmap-serve` and
  `devmap-cli` for the two surfaces.
- **Next step**: the owner decides whether to drop. A further iteration would
  first have to decide how the body index gets built (`devmap build` does not
  build the sidecar), then re-measure latency and both retrieval slices on a
  release build.
- **Graduation criteria**: both slices clear zero on the paired MRR interval,
  release-build p95 is under 250 ms at about 3,000 files, and the paired agent
  arms show no regression in task pass rate. Then set `status` to `adopt` and
  remove the flag from code in the same change, or set `drop` and delete the
  experimental surface.
- **Guardrails**: the default MCP tool list and the committed tool contract must
  not change while the flag exists.
