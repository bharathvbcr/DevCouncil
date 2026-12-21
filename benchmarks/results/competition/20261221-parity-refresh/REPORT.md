# DevMap Parity Refresh Benchmark Run (`20261221-parity-refresh`)

- **Date:** 2026-12-21
- **Title:** DevMap 0.2.5 (schema 45) vs pinned local_graph peers
- **Host:** Linux x64 (4 cores, 8 GB RAM)
- **Repeats:** 2 (interleaved, primary statistic: `min`)
- **Load gate:** max 1m load `8` (passed: `true`, observed range: `[0.75, 2.23]`)

## Tool Versions & Binary Digests (SHA-256)

| Tool | Label | Version | Interface | SHA-256 |
|---|---|---|---|---|
| `devmap` | DevMap 0.2.5 (schema 45) | `devmap 0.2.5 (store schema 45, code graph schema 2, extract schema 146, stack lease format 3, resolution reuse epoch 39, build 2be542037f2a-dirty)` | CLI | `89dca8ca1578b7f3e6a07305d0d3b155fc3459b76e05987bf8abbf5150b26d78` |
| `codegraph` | CodeGraph | `1.6.0` | CLI | `3184bbf582b5db7cffd07373017631fdc4392842860c2e3991be3f23b6fb3559` |
| `cbm` | codebase-memory-mcp | `codebase-memory-mcp 0.10.8` | CLI (--persistence true) | `1175645cb30560e7e47d78611cd1bcb509478eaf6d4e51f72fe18327ee9c1351` |
| `graphify` | Graphify | `graphify 0.9.59` | CLI (AST-only, --no-cluster) | `828f6ffe5cb4576c8d09c61309bf372cb7bd320f96fe05149dd055c2f3f5089b` |
| `gitnexus` | GitNexus | `1.6.9` | CLI | `d381630935dd883c007e504f1354f7f74e12e85cb3d99844738c2d9f9f14356a` |
| `gortex` | Gortex | `gortex v0.64.3+56a1c29d` | CLI/daemon | `f58e4f0e77e26e778652d8c91c77fd25af94db2bd6d5e7810c656e9d0a4a6522` |

## Corpora

| Repository | Commit | Files |
|---|---|---:|
| DevCouncil-fixture | `2be54203` | 846 |

## Timing, Query Latency, Store Size & Peak RSS

| Corpus | Tool | Cold Build | Unchanged Refresh | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |
|---|---|---|---|---|---|---:|---:|
| DevCouncil-fixture | DevMap 0.2.5 (schema 45) | 0.42 s (med 0.44, max 0.49) | 0.16 s (med 0.18, max 0.20) | 0.25 s (med 0.26, max 0.29) | 63.7 ms (med 68.4, max 87.4) | 3 | 52 |
| DevCouncil-fixture | CodeGraph | 3.31 s (med 3.31, max 3.31) | 0.83 s (med 0.84, max 0.85) | 0.83 s (med 0.86, max 0.89) | 293.6 ms (med 306.8, max 343.9) | 6 | 836 |
| DevCouncil-fixture | codebase-memory-mcp | 15.69 s (med 15.69, max 15.69) | 13.29 s (med 13.51, max 13.72) | 17.71 s (med 18.31, max 18.90) | 8362.8 ms (med 8428.0, max 8491.4) | 19 | — |
| DevCouncil-fixture | Graphify | 6.12 s (med 6.12, max 6.12) | 4.63 s (med 4.68, max 4.73) | 4.67 s (med 4.94, max 5.21) | 704.6 ms (med 718.6, max 752.1) | 5 | 55 |
| DevCouncil-fixture | GitNexus | 24.96 s (med 24.96, max 24.96) | 20.27 s (med 20.48, max 20.68) | 20.17 s (med 20.77, max 21.36) | 2840.6 ms (med 2906.7, max 3026.6) | 51 | 633 |
| DevCouncil-fixture | Gortex | 21.95 s (med 21.95, max 21.95) | 2.29 s (med 10.92, max 19.56) | 2.27 s (med 9.10, max 15.93) | 109.5 ms (med 820.4, max 5930.0) | 0 | — |

## Fixture Symbol & Edit Visibility Checks

| Tool | Definitions | Edit Visibility | Languages Benchmarked |
|---|---:|---:|---|
| DevMap 0.2.5 (schema 45) | 20/20 | 10/10 | Rust, Go, TypeScript, Python |
| CodeGraph | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| codebase-memory-mcp | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| Graphify | 2/4 | 2/2 | Rust, Go, TypeScript, Python |
| GitNexus | 4/4 | 2/2 | Rust, Go, TypeScript, Python |
| Gortex | 2/4 | 2/2 | Rust, Go, TypeScript, Python |

## Artifacts

- `summary.json`
- `provenance.json`
- `binaries.json`
- `binaries-after.json`
- `measurements.jsonl`
