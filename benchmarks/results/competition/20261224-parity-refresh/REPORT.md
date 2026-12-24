# DevMap Parity Refresh Benchmark Run (`20261224-parity-refresh`)

- **Date:** 2026-12-24
- **Title:** DevMap 0.2.5 (schema 47) vs pinned local_graph peers
- **Host:** Linux x64 (4 cores, 16 GB RAM)
- **Repeats:** 2 (interleaved, primary statistic: `min`)
- **Load gate:** max 1m load `6` (passed: `true`, observed range: `[1.36, 3.84]`)

## Tool Versions & Binary Digests (SHA-256)

| Tool | Label | Version | Interface | SHA-256 |
|---|---|---|---|---|
| `devmap` | DevMap 0.2.5 (schema 47) | `devmap 0.2.5 (store schema 47, code graph schema 2, extract schema 148, stack lease format 3, resolution reuse epoch 44, build 267984998e74)` | CLI | `9e29ce5489162030acd7e1ce0409289a1591592d32a704590b62033a246df400` |
| `codegraph` | CodeGraph | `1.6.0` | CLI | `3184bbf582b5db7cffd07373017631fdc4392842860c2e3991be3f23b6fb3559` |
| `cbm` | codebase-memory-mcp | `codebase-memory-mcp 0.10.8` | CLI (--persistence true) | `1175645cb30560e7e47d78611cd1bcb509478eaf6d4e51f72fe18327ee9c1351` |
| `graphify` | Graphify | `graphify 0.9.59` | CLI (AST-only, --no-cluster) | `e92c2d7d14a5bba2c0c90b2e10be6d4dcb95528eafad755b95ff623cc96f9f48` |
| `gitnexus` | GitNexus | `1.6.9` | CLI | `56ee48adfcf1da2bc9c6a3f26301ebc6bbc9a2dab97c2f6d47cbb9476dc3bd72` |
| `gortex` | Gortex | `gortex v0.64.3+56a1c29d` | CLI/daemon | `e4a9faa95cfa5f8a925cbfcdfa9fd386541837c0d1d1699f9d3019adb183289d` |

## Corpora

| Repository | Commit | Files |
|---|---|---:|
| DevCouncil | `26798499` | 4955 |

## Timing, Query Latency, Store Size & Peak RSS

| Corpus | Tool | Cold Build | Undo of a 1-File Edit | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |
|---|---|---|---|---|---|---:|---:|
| DevCouncil | DevMap 0.2.5 (schema 47) | 24.64 s (med 24.81, max 25.52) | 5.30 s (med 5.37, max 6.24) | 5.41 s (med 5.50, max 6.13) | 60.9 ms (med 65.1, max 68.0) | 444 | 1754 |
| DevCouncil | CodeGraph | 35.92 s (med 35.92, max 35.92) | 0.74 s (med 0.74, max 0.74) | 0.74 s (med 0.74, max 0.74) | 132.8 ms (med 162.9, max 197.9) | 324 | 3699 |
| DevCouncil | codebase-memory-mcp | 45.13 s (med 45.13, max 45.13) | 19.47 s (med 19.55, max 19.62) | 43.38 s (med 43.72, max 44.05) | 2875.4 ms (med 2894.1, max 2903.9) | 436 | — |
| DevCouncil | Graphify | 37.45 s (med 37.45, max 37.45) | 19.79 s (med 19.80, max 19.80) | 19.70 s (med 19.84, max 19.99) | 2617.7 ms (med 2660.2, max 2688.4) | 213 | 614 |
| DevCouncil | GitNexus | — | — | — | — | — | — |
| DevCouncil | Gortex | — | — | — | — | — | — |

GitNexus and Gortex have no values: their cold build did not finish within the 180 s limit.

## Fixture Symbol & Edit Visibility Checks

| Tool | Definitions | Edit Visibility | Languages Benchmarked |
|---|---:|---:|---|
| DevMap 0.2.5 (schema 47) | 10/20 | 10/10 | Rust, Go, TypeScript, Python |
| CodeGraph | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| codebase-memory-mcp | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| Graphify | 2/4 | 2/2 | Rust, Go, TypeScript, Python |
| GitNexus | 0/0 | 0/0 | Rust, Go, TypeScript, Python |
| Gortex | 0/0 | 0/0 | Rust, Go, TypeScript, Python |

"Definitions" counts the search after an edit and the one after its undo. DevMap found every added symbol. After an undo the check did not accept its answer. Repeated on another machine with the same repository, the search returned no hit after an undo, and said that three files over the size limit were never indexed and may declare the name; the check accepts only an answer without that reservation.

## Artifacts

- `summary.json`
- `provenance.json`
- `binaries.json`
- `binaries-after.json`
- `measurements.jsonl`
