# Six-Tool SCIP-Verified Caller Accuracy Run (`20261221-sixtool-accuracy`)

- **Date:** 2026-12-21
- **Mode:** `benchmarks/competition_bench.py --mode accuracy --manifest benchmarks/results/scip-oracle/devcouncil-combined.json --cbm-persistence`
- **Host:** Linux 6.18.65 x86_64, 4 cores, 7.8 GiB RAM
- **Truth manifest:** [`benchmarks/results/scip-oracle/devcouncil-combined.json`](../../scip-oracle/devcouncil-combined.json) (`scip-caller-oracle/v1`, commit `358514d789faedd13f6ea7d72ad0cf983a9bea1c`, 44 definitions, 38 caller edges across Python, Go, Rust, and TypeScript)
- **Measured tools (all SHA-256 verified before and after run, zero paid API usage):** `devmap`, `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`
- **Skipped peers (not installed on host):** `serena`, `aider`, `scip`, `codeql`, `semgrep`

## Results (`devcouncil` corpus)

| Tool | Transport | Overall P / R / F1 | Direct P / R / F1 | Namesake P / R / F1 | Interface P / R / F1 | Unverified cells | Capped answers |
|---|---|---:|---:|---:|---:|---:|---:|
| `cbm` | CLI | — (27 unverified) | — (26 unverified) | — (1 unverified) | — (1 unverified) | 27 | 0 |
| `cbm` | MCP | — (27 unverified) | — (26 unverified) | — (1 unverified) | — (1 unverified) | 27 | 0 |
| `codegraph` | CLI | 0.049 / 0.895 / 0.092 | 0.046 / 0.914 / 0.088 | 0.000 / 0.000 / 0.000 | 1.000 / 1.000 / 1.000 | 0 | 0 |
| `codegraph` | MCP | — (27 unverified) | — (26 unverified) | — (1 unverified) | — (1 unverified) | 27 | 0 |
| `devmap` | CLI | 0.469 / 1.000 / 0.639 | 0.457 / 1.000 / 0.627 | — (1 unverified) | 0.667 / 1.000 / 0.800 | 9 | 0 |
| `devmap` | MCP | 0.469 / 1.000 / 0.639 | 0.457 / 1.000 / 0.627 | — (1 unverified) | 0.667 / 1.000 / 0.800 | 9 | 0 |
| `gitnexus` | CLI | — (27 unverified) | — (26 unverified) | — (1 unverified) | — (1 unverified) | 27 | 0 |
| `gitnexus` | MCP | not supported | not supported | not supported | not supported | 0 | 0 |
| `gortex` | CLI | — (27 unverified) | — (26 unverified) | — (1 unverified) | — (1 unverified) | 27 | 0 |
| `gortex` | MCP | not supported | not supported | not supported | not supported | 0 | 0 |
| `graphify` | CLI | 0.550 / 0.917 / 0.687 | 0.500 / 0.900 / 0.643 | — (1 unverified) | 1.000 / 1.000 / 1.000 | 16 | 0 |
| `graphify` | MCP | not supported | not supported | not supported | not supported | 0 | 0 |

## Artifacts

- `summary.json`, `accuracy.json`, `provenance.json`, `measurements.jsonl`, `binaries.json`, `binaries-after.json`, `config.json`
