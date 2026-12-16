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
second comparison arm. On the `W-stranger-nodocs` slice (n = 50, 2,000
bootstrap resamples, seed 20261029, DevCouncil itself at 3,052 files),
#567 reports MRR 0.240 for `context-pack` against 0.142 for `devmap-ask`
(paired difference +0.097, 95% CI [+0.010, +0.194]) and 0.201 for `dcgrep`.
On `W-stranger-all` the paired difference is +0.087 with a 95% CI of
[-0.000, +0.183], which does not clear zero. Latency was measured on a debug
build only: mean 4,433 ms per query against about 607 ms for `devmap ask`.
The paired agent arms (`agenttokens` arm G, `manvibench --retrieval-arm`)
have not been run.

## Decision

**Status: `iterate`.** Keep the tool behind `DEVMAP_EXP_CONTEXT_PACK`: off by
default, omitted from `tools/list`, `CORE_TOOL_NAMES` and
`protocols/devmap/tools.v1.json`, and refused by `devmap context-pack` when
the variable is unset. Do not promote it on the present evidence: one slice's
interval reaches zero, the latency is far over budget, and no agent-level
study has run.

## Owning-loop handover spec

- **Owner**: `devmap-query` maintainers (the packer), with `devmap-serve` and
  `devmap-cli` for the two surfaces.
- **Next iteration**: replace the per-query working-tree body scan with an
  indexed lexical source, then re-measure latency on a release build and rerun
  both retrieval slices.
- **Graduation criteria**: both slices clear zero on the paired MRR interval,
  release-build p95 is under 250 ms at about 3,000 files, and the paired agent
  arms show no regression in task pass rate. Then set `status` to `adopt` and
  remove the flag from code in the same change, or set `drop` and delete the
  experimental surface.
- **Guardrails**: the default MCP tool list and the committed tool contract must
  not change while the flag exists.
