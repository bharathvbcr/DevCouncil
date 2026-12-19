# SCIP-Verified Caller Accuracy Run (`20261218-scip-accuracy`)

- **Date:** 2026-12-18
- **Mode:** `benchmarks/competition_bench.py --mode accuracy`
- **Truth manifest:** [`benchmarks/results/scip-oracle/devcouncil-combined.json`](../../scip-oracle/devcouncil-combined.json) (`scip-caller-oracle/v1`, commit `358514d789faedd13f6ea7d72ad0cf983a9bea1c`, 44 definitions, 38 caller edges across Python, Go, Rust, and TypeScript)
- **Measured tools:** `devmap` (`0.2.5`, build `358514d789fa`, SHA-256 `4eccc551cdaf13e3078ed571a79e3415a3bec8eb0d4f058ac1a7511f47406e7e`, verified before and after run)
- **Skipped peers (not installed on host):** `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`, `serena`, `aider`, `scip`, `codeql`, `semgrep`

## Results (`devcouncil` corpus)

| Tool | Transport | Overall P / R / F1 | Direct P / R / F1 | Namesake P / R / F1 | Interface P / R / F1 | Unverified cells | Capped answers |
|---|---|---:|---:|---:|---:|---:|---:|
| **DevMap** | CLI | 0.469 / 1.000 / 0.639 | 0.457 / 1.000 / 0.627 | — (1 unverified) | 0.667 / 1.000 / 0.800 | 9 | 0 |
| **DevMap** | MCP | 0.469 / 1.000 / 0.639 | 0.457 / 1.000 / 0.627 | — (1 unverified) | 0.667 / 1.000 / 0.800 | 9 | 0 |

## Artifacts

- `summary.json` — aggregated precision, recall, F1, stratum breakdown, and unverified cell counts
- `accuracy.json` — per-symbol scoring records
- `measurements.jsonl` — invocation timings and status log
- `binaries.json`, `binaries-after.json` — before/after executable SHA-256 verification
- `config.json` — exact run configuration
