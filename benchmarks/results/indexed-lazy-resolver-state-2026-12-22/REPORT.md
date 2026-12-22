# Benchmark Report: Indexed Lazy Resolver State and File-Scoped Seam State

- **Date**: 2026-12-22
- **Baseline**: `DevCouncil@64a29ad43` (`base`)
- **Patched**: `stitch/indexed-lazy-resolver-state-jm1-09f3a5d7-ffad-4467-8e80-5cb6b1d2955e` (`lazy`)
- **Corpus**: `GitPulse@1aec7e63d14f32bb162f6470d00f9c6b78eea86f` (`1aec7e63d`)
  - **Indexed files**: `5,216`
  - **Graph size**: `159,436` symbols, `605,169` resolved edges, `1,243,199` unresolved references
- **Harness**: `benchmarks/devmap_build_ab.sh` with `N = 3` interleaved repetitions (`base`, `lazy` rotated each rep)
- **Build flags**: Full-LTO release (`cargo build --release --locked -p devmap-cli --bin devmap`, identical for baseline and patched)

## Summary of `inc2` (Steady-State 1-File Incremental Build)

| Metric | `base` (min / med / max) | `lazy` (min / med / max) | Delta (median) |
| --- | --- | --- | --- |
| **Total wall time** | `8.811 / 8.894 / 8.895 s` (spread `0.084s`, `0.9%`) | **`4.687 / 4.758 / 4.867 s`** (spread `0.180s`, `3.8%`) | **`-4.135 s` (`-46.5%`, `1.87x`)** |
| **Stage 1 + Stage 2 combined** | `4,881.4 / 4,886.2 / 4,977.8 ms` | **`409.9 / 412.4 / 415.8 ms`** | **`-4,473.8 ms` (`-91.6%`, `11.85x`)** |
| **Stage 1 (`scan + extract + load`)** | `4,086.3 / 4,105.6 / 4,156.4 ms` | **`383.4 / 386.5 / 389.9 ms`** | **`-3,719.1 ms` (`-90.6%`, `10.62x`)** |
| **Stage 2 (`resolve`)** | `780.6 / 795.1 / 821.4 ms` | **`25.9 / 25.9 / 26.5 ms`** | **`-769.2 ms` (`-96.7%`, `30.69x`)** |
| **Stage 3 (`analyze`)** | `90.7 / 91.4 / 100.1 ms` | `132.2 / 134.5 / 134.5 ms` | `+43.1 ms` |
| **Stage 4 (`persist`)** | `3,814.6 / 3,833.0 / 3,921.2 ms` | `4,078.1 / 4,212.9 / 4,260.2 ms` | `+379.9 ms` |
| **Peak RSS** | `915.5 / 915.6 / 915.7 MiB` | **`197.3 / 197.4 / 197.5 MiB`** | **`-718.2 MiB` (`-78.4%`)** |
| **DB size (`db_bytes`)** | `1,290.3 MB` | **`1,288.3 MB`** | **`-2.0 MB`** |
| **Sidecar size (`sidecar_bytes`)** | `53.0 MB` (`resolver-snapshot.bin.zst`) | **`52.5 MB`** (`resolver-state.sqlite`) | **`-0.5 MB`** |
| **Total on-disk footprint** | `1,343.3 MB` | **`1,340.8 MB`** | **`-2.5 MB`** |

### Stage 1 Breakdown on `inc2` (min / med / max)

| Sub-stage | `base` | `lazy` |
| --- | --- | --- |
| `store:open` | `24.1 / 24.8 / 25.8 ms` | `25.0 / 25.4 / 25.4 ms` |
| `pending:reconcile` | `41.2 / 43.5 / 43.6 ms` | `44.2 / 46.3 / 46.4 ms` |
| `scan:read` | `138.3 / 139.4 / 148.7 ms` | `143.0 / 150.5 / 154.4 ms` |
| `delta:eligible` | *(uninstrumented in base; included full `edge_rows`/`unresolved_rows` `COUNT(*)` + snapshot check)* | `42.9 / 43.7 / 44.5 ms` |
| `resolver:load` | *(~3.8 s monolithic `resolver-snapshot.bin.zst` full-corpus decode)* | **`55.7 / 56.4 / 58.1 ms`** |
| `affected:changes` | `23.0 / 23.3 / 25.1 ms` | `8.1 / 8.1 / 8.3 ms` |
| `extract:files` | `1.6 / 1.6 / 1.7 ms` | `1.9 / 2.0 / 2.1 ms` |
| `resolver:index` | `3.5 / 3.6 / 4.3 ms` | `39.8 / 39.9 / 41.3 ms` |

## `cold` and `inc1` Summary

- **`cold` (min / med / max)**:
  - `base`: `162.195 / 167.099 / 176.264 s` (spread `14.068s`, `8.4%`), Peak RSS `3,088.4 / 3,103.1 / 3,118.9 MiB`, DB `1,162.1 MB`, Sidecar `53.0 MB` (Total `1,215.1 MB`)
  - `lazy`: `169.384 / 171.059 / 173.835 s` (spread `4.452s`, `2.6%`), Peak RSS **`3,084.4 / 3,090.0 / 3,092.4 MiB`** (`-13.1 MiB` med), DB `1,162.2 MB`, Sidecar **`51.8 MB`** (Total **`1,214.0 MB`**, `-1.1 MB`)
- **`inc1` (min / med / max)**:
  - `base`: `7.710 / 7.767 / 7.771 s` (Stage 1+2 `5,040.7 ms` med), Peak RSS `915.5 / 915.9 / 917.1 MiB`, DB `1,289.8 MB`, Sidecar `53.0 MB`
  - `lazy`: **`3.884 / 3.933 / 4.097 s`** (`-49.4%`, `1.98x`; Stage 1+2 **`849.4 ms`** med, `-83.1%`), Peak RSS **`218.5 / 218.8 / 219.6 MiB`** (`-76.1%`), DB `1,289.8 MB`, Sidecar **`52.5 MB`**

## Graph Parity

All 18 builds (`cold`, `inc1`, `inc2` across 3 reps x 2 arms) produced identical graph counts:
- **Symbols**: `159,436`
- **Resolved edges**: `605,169`
- **Unresolved references**: `1,243,199`

## Raw Data

- `runs.tsv`: per-rep raw measurements from `benchmarks/devmap_build_ab.sh`
- `summary.txt`: aggregated summary emitted by `benchmarks/devmap_build_ab.sh`
