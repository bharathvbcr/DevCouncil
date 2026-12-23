# DevMap Parity Refresh Benchmark Run (`20261223-devmap-schema47`)

- **Date:** 2026-12-23
- **Title:** DevMap 0.2.5 (schema 47) on the DevCouncil scripts tree, no peers
- **Host:** Linux x64 (4 cores, 16 GB RAM)
- **Repeats:** 6 (interleaved, primary statistic: `min`)
- **Load gate:** max 1m load `8` (passed: `true`, observed range: `[1.65, 1.65]`)

## Tool Versions & Binary Digests (SHA-256)

| Tool | Label | Version | Interface | SHA-256 |
|---|---|---|---|---|
| `devmap` | DevMap 0.2.5 (schema 47) | `devmap 0.2.5 (store schema 47, code graph schema 2, extract schema 150, stack lease format 3, resolution reuse epoch 41, build e45f68a19289)` | CLI | `74de21405d3e65ba209d2e2cab9b87a107053f73da860a21558d8d6705ffdc70` |

## Corpora

| Repository | Commit | Files |
|---|---|---:|
| devcouncil_scripts | `0f47187b` | 66 |

## Timing, Query Latency, Store Size & Peak RSS

| Corpus | Tool | Cold Build | Unchanged Refresh | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |
|---|---|---|---|---|---|---:|---:|
| devcouncil_scripts | DevMap 0.2.5 (schema 47) | 0.61 s (med 0.61, max 0.61) | 0.12 s (med 0.12, max 0.13) | 0.13 s (med 0.14, max 0.14) | 24.8 ms (med 25.5, max 27.4) | 8 | 111 |

## Fixture Symbol & Edit Visibility Checks

| Tool | Definitions | Edit Visibility | Languages Benchmarked |
|---|---:|---:|---|
| DevMap 0.2.5 (schema 47) | 12/12 | 6/6 | Rust, Go, TypeScript, Python |

## Scope

- DevMap only. No peer was run, so this run says nothing about the peers; their cells keep the runs they cite.
- The corpus is the `scripts/` tree of DevCouncil `0f47187b` (`git archive 0f47187b scripts`), committed as a one-commit repository. It has 66 files; the `devcouncil_scripts` corpus of `20261221-sixtool` had 73, so the two runs are not a before and after.
- Same session, same corpus, the schema 45 binary of `0f47187b` (SHA-256 `2c6f4c95d8dec5c3db362bc4d2720ab49c72838c14b1fe4769cc4b87a70077d3`): 0.63 s cold, 0.12 s unchanged refresh, 0.13 s 1-file edit, 23.7 ms search (med 24.9), 12 MiB store, 109 MiB peak RSS.
- The host was shared with other builds during the run.

## Artifacts

- `summary.json`
- `provenance.json`
- `binaries.json`
- `binaries-after.json`
- `measurements.jsonl`
