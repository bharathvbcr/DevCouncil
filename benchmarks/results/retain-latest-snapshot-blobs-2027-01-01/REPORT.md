# Retain Only Latest Snapshot Blobs — A/B Benchmark Report

- **Baseline (`base`)**: `devmap` release binary built from Schema 49 baseline (`aa5cb13e4`)
- **Candidate (`cand`)**: `devmap` release binary with:
  1. Commit-time deletion of superseded rows (`WHERE generation_id <> ?1`) in `generation_edge_snapshots` and `generation_summary_snapshots` inside `save_generation_tx`.
  2. Carry-forward header-patch recompression (`patch_snapshot_header_generation`) lowered from `SNAPSHOT_ZSTD_LEVEL` (3) to `ZSTD_LEVEL` (1), keeping level 3 for cold builds.
- **Corpora**:
  - `DevCouncil@aa5cb13e4` — 3,868 indexed files, 78,051 symbols, 339,232 edges, 656,849 unresolved calls
  - `WayLode@af9ce086a` — 6,379 indexed files, 205,018 symbols, 811,716 edges, 1,572,598 unresolved calls
- **Schema**: Schema 49 unchanged; baseline reader compatibility verified with `parity=identical` on all cold queries.

## 1. Steady-State (`inc2`) Snapshot Storage (`sqlite3` `dbstat`)

Both stores retain `GENERATION_RETENTION = 2` generations in `generations`, `file_rows`, and `edge_rows`.

| Corpus | Arm | `generations` | Edge Snapshot Rows | `generation_edge_snapshots` (`dbstat`) | Summary Snapshot Rows | `generation_summary_snapshots` (`dbstat`) | Total Snapshot `dbstat` | Snapshot Bytes Saved | Steady-State DB Size (`inc2`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `DevCouncil` | `base` | 2 | 2 | 9.80 MiB (10,272,768 B) | 2 | 2.48 MiB (2,605,056 B) | **12.28 MiB** | — | 420.12 MiB (440,532,992 B) |
| `DevCouncil` | `cand` | 2 | **1** | 5.53 MiB (5,799,936 B) | **1** | 1.38 MiB (1,441,792 B) | **6.91 MiB** | **-5.37 MiB (-43.7%)** | **413.94 MiB** (-6.19 MiB / -6,488,064 B) |
| `WayLode` | `base` | 2 | 2 | 25.80 MiB (27,049,984 B) | 2 | 5.39 MiB (5,652,480 B) | **31.19 MiB** | — | 847.08 MiB (888,225,792 B) |
| `WayLode` | `cand` | 2 | **1** | 13.16 MiB (13,795,328 B) | **1** | 2.88 MiB (3,014,656 B) | **16.03 MiB** | **-15.16 MiB (-48.6%)** | 847.75 MiB (freelist pages awaiting incremental vacuum) |

Note: Cold builds (`cold`) produce identical on-disk DB sizes (`423,870,464 B` on `DevCouncil`; `868,630,528 B` on `WayLode`) because cold builds continue to compress snapshots at `SNAPSHOT_ZSTD_LEVEL` (3). On `inc2`, `patch_snapshot_header_generation` uses `ZSTD_LEVEL` (1), trading a small per-row compression delta for faster incremental write latency while cutting retained snapshot rows in half.

## 2. Build Time & Peak RSS (`benchmarks/devmap_build_ab.sh`)

### DevCouncil (`n = 3` interleaved reps)

| Build Kind | Arm | Total Median | Persist Median | Write Median | Vacuum Median | Peak RSS Median | DB Bytes |
|---|---|---:|---:|---:|---:|---:|---:|
| `cold` | `base` | 66.901 s | 22.156 s | 22.078 s | 0.000 s | 1109.5 MiB | 423,870,464 B |
| `cold` | `cand` | 65.604 s (-1.9%) | 22.255 s | 22.176 s | 0.000 s | 1119.6 MiB | 423,870,464 B |
| `inc1` | `base` | 3.333 s | 0.941 s | 0.520 s | — | 309.3 MiB | 433,455,104 B |
| `inc1` | `cand` | **3.263 s (-2.1%)** | **0.879 s (-6.6%)** | **0.472 s (-9.2%)** | — | 310.8 MiB | **431,472,640 B** (-1.89 MiB) |
| `inc2` | `base` | 3.378 s | 1.065 s | 0.511 s | 0.043 s | 301.4 MiB | 440,532,992 B |
| `inc2` | `cand` | **3.303 s (-2.2%)** | **0.981 s (-7.9%)** | **0.447 s (-12.5%)** | **0.040 s** | 304.0 MiB | **434,044,928 B** (-6.19 MiB) |

### WayLode (`n = 2` interleaved reps)

| Build Kind | Arm | Total Median | Persist Median | Write Median | Vacuum Median | Peak RSS Median | DB Bytes |
|---|---|---:|---:|---:|---:|---:|---:|
| `cold` | `base` | 156.097 s | 55.408 s | 55.303 s | 0.001 s | 1905.6 MiB | 868,630,528 B |
| `cold` | `cand` | 158.045 s (+1.2%) | 55.600 s | 55.492 s | 0.001 s | 1891.9 MiB | 868,630,528 B |
| `inc1` | `base` | 9.906 s | 2.017 s | 1.022 s | — | 517.7 MiB | 890,912,768 B |
| `inc1` | `cand` | 10.677 s (+7.8%) | 2.184 s | 1.201 s | — | 519.6 MiB | **885,309,440 B** (-5.34 MiB) |
| `inc2` | `base` | 10.170 s | 2.323 s | 1.041 s | 0.126 s | 512.2 MiB | 888,225,792 B |
| `inc2` | `cand` | **9.954 s (-2.1%)** | **2.118 s (-8.8%)** | **0.946 s (-9.1%)** | **0.037 s (-70.6%)** | 514.2 MiB | 888,930,304 B |

## 3. Cold Query Latency, Peak RSS & Reader Parity (`benchmarks/cold_query_latency_rss.py`, `rounds = 6`)

Run against the candidate steady-state (`inc2`) stores with `--a /tmp/devmap-base --b /tmp/devmap-cand`, confirming both zero query regression and 100% Schema 49 baseline reader compatibility.

| Corpus | Query | `base` Median (ms) | `cand` Median (ms) | Delta (ms) | `base` Peak RSS (MiB) | `cand` Peak RSS (MiB) | Parity |
|---|---|---:|---:|---:|---:|---:|---|
| `DevCouncil` | `snapshots_all` | 20.63 | 20.94 | -0.31 | 18.29 | 20.07 | `identical` |
| `DevCouncil` | `snapshots_file` | 17.61 | 17.67 | -0.06 | 17.84 | 19.21 | `identical` |
| `DevCouncil` | `explore` | 82.24 | 81.74 | +0.50 | 41.44 | 43.55 | `identical` |
| `DevCouncil` | `impact` | 73.53 | 73.76 | -0.23 | 39.17 | 41.49 | `identical` |
| `WayLode` | `snapshots_all` | 22.72 | 22.87 | -0.15 | 18.57 | 20.49 | `identical` |
| `WayLode` | `snapshots_file` | 17.54 | 17.71 | -0.17 | 17.84 | 19.61 | `identical` |
| `WayLode` | `explore` | 132.51 | 133.76 | -1.25 | 58.03 | 60.06 | `identical` |
| `WayLode` | `impact` | 130.30 | 131.47 | -1.17 | 56.28 | 58.89 | `identical` |

All deltas are well within the measured host noise floor (`8.18 ms` on `DevCouncil`, `7.75 ms` on `WayLode`).

## Raw Artifacts
- `devcouncil-build-runs.tsv`, `devcouncil-build-summary.txt`
- `waylode-build-runs.tsv`, `waylode-build-summary.txt`
- `cold-query-ab.json`
