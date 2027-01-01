# DevMap Parity Refresh Benchmark Run (`20270101-parity-refresh`)

- **Date:** 2027-01-01
- **Title:** DevMap 0.2.5 (schema 49) vs pinned local_graph peers
- **Host:** Linux x64 (4 cores, 16 GB RAM)
- **Repeats:** 2 (interleaved, primary statistic: `min`)
- **Load gate:** max 1m load `6` (passed: `true`, observed range: `[1.31, 3.59]`)

## Tool Versions & Binary Digests (SHA-256)

| Tool | Label | Version | Interface | SHA-256 |
|---|---|---|---|---|
| `devmap` | DevMap 0.2.5 (schema 49) | `devmap 0.2.5 (store schema 49, code graph schema 2, extract schema 161, stack lease format 3, resolution reuse epoch 53, build 06bfae238919)` | CLI | `5551033354cb85f854a793c6683b1a4495c20e854607df0540360cd1059f202f` |
| `codegraph` | CodeGraph | `1.6.0` | CLI | `3184bbf582b5db7cffd07373017631fdc4392842860c2e3991be3f23b6fb3559` |
| `cbm` | codebase-memory-mcp | `codebase-memory-mcp 0.10.8` | CLI (--persistence true) | `1175645cb30560e7e47d78611cd1bcb509478eaf6d4e51f72fe18327ee9c1351` |
| `graphify` | Graphify | `graphify 0.9.59` | CLI (AST-only, --no-cluster) | `e92c2d7d14a5bba2c0c90b2e10be6d4dcb95528eafad755b95ff623cc96f9f48` |
| `gitnexus` | GitNexus | `1.6.9` | CLI | `56ee48adfcf1da2bc9c6a3f26301ebc6bbc9a2dab97c2f6d47cbb9476dc3bd72` |
| `gortex` | Gortex | `gortex v0.64.3+56a1c29d` | CLI/daemon | `e4a9faa95cfa5f8a925cbfcdfa9fd386541837c0d1d1699f9d3019adb183289d` |

## Corpora

| Repository | Commit | Files |
|---|---|---:|
| DevCouncil | `06bfae23` | 5264 |

## Timing, Query Latency, Store Size & Peak RSS

| Corpus | Tool | Cold Build | Undo of an Edit | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |
|---|---|---|---|---|---|---:|---:|
| DevCouncil | DevMap 0.2.5 (schema 49) | 34.38 s (med 36.04, max 37.68) | 5.05 s (med 5.21, max 5.86) | 4.93 s (med 5.23, max 5.89) | 48.6 ms (med 52.1, max 80.7) | 453 | 1109 |
| DevCouncil | CodeGraph | 43.50 s (med 43.50, max 43.50) | 0.84 s (med 0.85, max 0.86) | 0.86 s (med 0.86, max 0.87) | 159.8 ms (med 191.6, max 228.8) | 359 | 3942 |
| DevCouncil | codebase-memory-mcp | 55.32 s (med 55.32, max 55.32) | 22.38 s (med 22.38, max 22.39) | 52.26 s (med 53.32, max 54.38) | 3114.6 ms (med 3141.2, max 3185.3) | 489 | — |
| DevCouncil | Graphify | 44.83 s (med 44.83, max 44.83) | 23.36 s (med 23.37, max 23.38) | 23.18 s (med 23.51, max 23.84) | 3391.8 ms (med 3411.9, max 3454.0) | 237 | 671 |
| DevCouncil | GitNexus | — | — | — | — | — | — |
| DevCouncil | Gortex | — | — | — | — | — | — |

GitNexus and Gortex have no values: their cold build did not finish within the 180 s limit.

## Fixture Symbol & Edit Visibility Checks

| Tool | Definitions | Edit Visibility | Languages Benchmarked |
|---|---:|---:|---|
| DevMap 0.2.5 (schema 49) | 10/20 | 10/10 | Rust, Go, TypeScript, Python |
| CodeGraph | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| codebase-memory-mcp | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| Graphify | 2/4 | 2/2 | Rust, Go, TypeScript, Python |
| GitNexus | 0/0 | 0/0 | Rust, Go, TypeScript, Python |
| Gortex | 0/0 | 0/0 | Rust, Go, TypeScript, Python |

"Definitions" counts the search after an edit and the one after its undo. DevMap found every added symbol. After an undo the check did not accept its answer. Repeated on another machine with the same commit, the search returned no hit after an undo, and said that three files over the size limit were never indexed and may declare the name; the check accepts only an answer without that reservation.

## Artifacts

- `summary.json`
- `provenance.json`
- `binaries.json`
- `binaries-after.json`
- `measurements.jsonl`
