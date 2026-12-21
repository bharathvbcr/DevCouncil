# Indexed SQLite Delta Tables (`delta_bucket_deps` + `delta_resolver_patches`) A/B Benchmark

- **Date**: 2026-12-21
- **Corpus**: `bharathvbcr/GitPulse` @ `1303db83eb3132ec466bc785bd1737aed065c664` (5,350 tracked files / 5,185 indexed files; 157,485 symbols; 596,719 edges; 1,222,078 unresolved references)
- **Harness**: `benchmarks/devmap_build_ab.sh` (3 interleaved reps, ABAB order rotated per rep; cold CLI mode)
- **Baseline (`base`)**: `main` (`9124980221b4`), store schema 45 (`MIN_READER_SCHEMA_VERSION = 30`), extract schema 146, resolution reuse epoch 39
- **Optimized (`opt`)**: branch `stitch/indexed-sqlite-delta-tables-jm0-90defd3b-85f5-465a-bf3d-13a02f25ccd7`, store schema 45 (`MIN_READER_SCHEMA_VERSION = 30`), extract schema 146, resolution reuse epoch 39

## Results Summary (3-rep interleaved min / median / max)

| Kind | Metric | `base` (`main`) | `opt` (branch) | Delta (median) | Delta (min) | Speedup |
|---|---|---:|---:|---:|---:|---:|
| **`inc1`** | **Total wall** | 16.211 / **18.588** / 20.003 s (spread 20.4%) | 14.974 / **15.652** / 17.833 s (spread 18.3%) | **-2.937 s (-15.8%)** | **-1.237 s (-7.6%)** | **1.19x** |
| `inc1` | Stage 2 (`resolving`) | 6.687 / **7.601** / 7.773 s | 5.300 / **5.403** / 6.040 s | **-2.198 s (-28.9%)** | **-1.387 s (-20.7%)** | **1.41x** |
| `inc1` | Stage 4 (`persisting`) | 5.264 / **5.583** / 6.053 s | 4.603 / **4.853** / 5.069 s | **-0.730 s (-13.1%)** | **-0.661 s (-12.6%)** | **1.15x** |
| `inc1` | Peak RSS | **3,372.8 MiB** | **3,258.0 MiB** | **-114.8 MiB (-3.4%)** | — | — |
| **`inc2`** | **Total wall** | 12.166 / **12.465** / 12.536 s (spread 3.0%) | 10.846 / **10.907** / 11.406 s (spread 5.1%) | **-1.558 s (-12.5%)** | **-1.320 s (-10.8%)** | **1.14x** |
| `inc2` | Stage 1 (`scan+extract+delta load`) | 3.605 / **3.609** / 3.683 s | 3.465 / **3.506** / 3.591 s | **-0.103 s (-2.9%)** | **-0.140 s (-3.9%)** | **1.03x** |
| `inc2` | Stage 2 (`resolving`) | 5.459 / **5.639** / 5.734 s | 4.351 / **4.394** / 4.460 s | **-1.245 s (-22.1%)** | **-1.108 s (-20.3%)** | **1.28x** |
| `inc2` | Stage 4 (`persisting`) | 2.551 / **2.613** / 2.808 s | 2.469 / **2.514** / 2.911 s | **-0.099 s (-3.8%)** | **-0.082 s (-3.2%)** | **1.04x** |
| `inc2` | Stage 4 `persist:write:other` (rep 2) | 0.463 s | 0.327 s | **-0.136 s (-29.3%)** | — | **1.41x** |
| `inc2` | Stage 4 `persist:write:commit` (rep 2) | 0.510 s | 0.405 s | **-0.105 s (-20.6%)** | — | **1.26x** |
| `inc2` | Peak RSS | **3,356.7 MiB** | **3,327.0 MiB** | **-29.7 MiB (-0.9%)** | — | — |
| **`cold`** | **Total wall** | 147.913 / **151.997** / 153.004 s (spread 3.3%) | 153.864 / **154.984** / 157.405 s (spread 2.3%) | +2.988 s (+2.0%) | +5.951 s (+4.0%) | 0.98x |

- **Noise floor**: `inc2` within-arm spread is `0.370 s` (3.0%) on `base` and `0.561 s` (5.1%) on `opt`; the `-1.558 s` (`-12.5%`) `inc2` improvement is **2.8x–4.2x** the within-arm spread.

## SQLite Storage, Freelist, WAL, and `dbstat` Breakdown (after `inc2` on `GitPulse@1303db83e`)

| Metric / Table | `base` (`main`) | `opt` (branch) | Delta |
|---|---:|---:|---:|
| **`freelist_bytes` after `inc2`** | **58.27 MiB** (3,729 pages) | **0.00 MiB** (0 pages) | **-58.27 MiB (-100.0%)** |
| Per-edit DB growth (`cold` -> `inc1`) | +186.0 MB (1,141.6 -> 1,327.6 MB) | +124.8 MB (1,245.1 -> 1,369.9 MB) | **-61.2 MB (-32.9% WAL/write growth)** |
| `delta_resolution_meta` (`dbstat`) | 58.28 MiB (rewritten every edit) | 58.28 MiB (untouched until compaction at 16 edits) | 0.00 MiB |
| `delta_file_state` (`dbstat`) | 76.86 MiB | 76.86 MiB | 0.00 MiB |
| `delta_bucket_deps` (`dbstat`, `WITHOUT ROWID`) | — | 98.58 MiB | +98.58 MiB (bounded, PK-sorted) |
| `delta_patch_meta` (`dbstat`) | — | 0.05 MiB | +0.05 MiB |
| `delta_resolver_patches` (`dbstat`) | — | 0.02 MiB | +0.02 MiB |
| `delta_patch_prior_payloads` (`dbstat`) | — | 0.02 MiB | +0.02 MiB |

## Query Latency & Output Parity (min of 3 runs on `inc2` DB)

| Query | `base` min | `opt` min | Delta | Semantic Parity |
|---|---:|---:|---:|---|
| `devmap status --json` | 1,234.20 ms | 1,212.48 ms | -21.72 ms (-1.8%) | Identical counts & schema |
| `devmap search resolve --json` | 293.41 ms | 293.81 ms | +0.40 ms (+0.1%) | **100% identical** |
| `devmap dead --json` | 474.92 ms | 468.89 ms | -6.03 ms (-1.3%) | **100% identical** |

## Parity & Guardrails

- **Graph counts**: `157,485 symbols / 596,719 edges / 1,222,078 unresolved` across all 12 incremental builds and `157,485 / 596,737 / 1,222,078` across all 6 cold builds.
- **Schema versions**: `MIN_READER_SCHEMA_VERSION = 30`, `CURRENT_SCHEMA_VERSION = 45` (unchanged; additive tables only).
- **Stage 2 edge/extraction loading**: Left unchanged in this PR as scoped.
