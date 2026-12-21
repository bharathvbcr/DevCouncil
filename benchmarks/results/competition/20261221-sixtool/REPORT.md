# Noise-Gated & SCIP-Verified Six-Tool Benchmark (`20261221-sixtool`)

- **Date:** 2026-12-21
- **Host:** Linux 6.18.65 x86_64, 4 cores, 7.8 GiB RAM
- **Paid API / model spend:** Zero (100% local, free binaries with SHA-256 verification before and after each run)
- **Gated latency report:** [`20261221-sixtool-latency/REPORT.md`](../20261221-sixtool-latency/REPORT.md)
- **SCIP caller accuracy report:** [`20261221-sixtool-accuracy/REPORT.md`](../20261221-sixtool-accuracy/REPORT.md)

## Summary (`devcouncil_scripts` latency & footprint; `devcouncil` SCIP caller accuracy)

| Tool | Version | Cold index (s) | One-file edit median (ms) | Edit verdict vs DevMap | CLI search median (ms) | Store size (MiB) | SCIP Caller P / R / F1 (CLI) |
|---|---|---:|---:|---|---:|---:|---|
| **DevMap** | `0.2.5` | 1.96 | **405.9** | baseline | **56.8** | 18.0 | 0.469 / 1.000 / 0.639 (9 unv) |
| CodeGraph | `1.6.7` | 5.57 | 880.3 | `slower` (+474.4 ms) | 181.6 | 10.2 | 0.049 / 0.895 / 0.092 (0 unv) |
| Graphify | `0.9.132` | 5.88 | 2262.0 | `slower` (+1856.1 ms) | 552.5 | **3.3** | 0.550 / 0.917 / 0.688 (16 unv) |
| codebase-memory-mcp | `0.13.0` | 9.63 | 9636.7 | `slower` (+9230.8 ms) | 4354.0 | 14.0 | — (27 unv) |
| GitNexus | `1.6.12` | 54.18 | 14952.8 | `slower` (+14546.9 ms) | 930.6 | 55.4 | — (27 unv; cold timeout) |
| Gortex | `v0.64.14` | — | — | `unverified` (daemon not started) | — | — | — (27 unv; daemon not started) |
