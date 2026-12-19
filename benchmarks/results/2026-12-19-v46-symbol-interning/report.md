# DevMap Schema v46 Benchmark Report: Symbol Interning & Rowid `payload_literals`

## Summary of Results

| Acceptance Criterion | Target | Measured (v45 -> v46) | Status |
|---|---:|---:|---|
| GitPulse-cold total DB savings | >= 200 MiB | **225.23 MiB** (870.34 -> 645.11 MiB, -25.9%) | PASS |
| DevCouncil-cold total DB savings | >= 130 MiB | **155.11 MiB** (501.70 -> 346.59 MiB, -30.9%) | PASS |
| GitPulse-cold `idx_payload_literals_value` | < 16 MiB | **13.61 MiB** (was 42.88 MiB, -68.3%) | PASS |
| DevCouncil-cold `idx_payload_literals_value` | < 13 MiB | **10.09 MiB** (was 38.14 MiB, -73.5%) | PASS |
| Reader compatibility floor | `MIN_READER_SCHEMA_VERSION = 30` | `30` (verified with real v45 binary opening v46 stores read-only) | PASS |
| Graph, ledger, and literal parity | 100% identical | 100% byte-for-byte identical SHA-256 across all dumps | PASS |

## Environment & Methodology

- Baseline binary: `devmap` built from `main` (`358514d78`, schema v45) with `CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`.
- Candidate binary: `devmap` built from this branch (schema v46) with identical release flags.
- Interleaved A/B harness: `benchmarks/devmap_build_ab.sh` (rotating arm order each repetition: AB, BA, ...).
- Corpora:
  - **DevCouncil**: detached `main` worktree (`358514d78`, 63,212 symbols, 258,315 edges, 510,761 unresolved calls).
  - **GitPulse**: clean `main` checkout (145,691 symbols, 548,981 edges, 1,106,322 unresolved calls).

## 1. Per-Table & Per-Index `dbstat` Breakdown (Cold Build)

### GitPulse-cold (`870.34 MiB -> 645.11 MiB`, **-225.23 MiB / -25.9%**)

| SQLite Object | v45 (MiB) | v46 (MiB) | Delta (MiB) | Change |
|---|---:|---:|---:|---:|
| `unresolved_rows` / `unresolved_rows_v2` | 105.97 | 42.47 | -63.50 | -59.9% |
| `edge_rows` / `edge_rows_v2` | 84.73 | 27.80 | -56.93 | -67.2% |
| `idx_unresolved_rows_source_symbol` | 75.66 | 12.42 | -63.24 | -83.6% |
| `payload_literals` / `payload_literals_v2` | 65.17 | 21.12 | -44.05 | -67.6% |
| `idx_payload_literals_value` | 42.88 | 13.61 | -29.27 | -68.3% |
| `symbols` (new) | 0.00 | 11.27 | +11.27 | new |
| `sqlite_autoindex_symbols_1` (new) | 0.00 | 12.30 | +12.30 | new |
| **Total DB file size** | **870.34** | **645.11** | **-225.23** | **-25.9%** |

### DevCouncil-cold (`501.70 MiB -> 346.59 MiB`, **-155.11 MiB / -30.9%**)

| SQLite Object | v45 (MiB) | v46 (MiB) | Delta (MiB) | Change |
|---|---:|---:|---:|---:|
| `payload_literals` / `payload_literals_v2` | 58.20 | 15.11 | -43.09 | -74.0% |
| `unresolved_rows` / `unresolved_rows_v2` | 54.83 | 19.41 | -35.42 | -64.6% |
| `edge_rows` / `edge_rows_v2` | 44.03 | 13.03 | -31.00 | -70.4% |
| `idx_unresolved_rows_source_symbol` | 40.89 | 5.62 | -35.27 | -86.3% |
| `idx_payload_literals_value` | 38.14 | 10.09 | -28.05 | -73.5% |
| `symbols` (new) | 0.00 | 5.98 | +5.98 | new |
| `sqlite_autoindex_symbols_1` (new) | 0.00 | 6.59 | +6.59 | new |
| **Total DB file size** | **501.70** | **346.59** | **-155.11** | **-30.9%** |

## 2. Interleaved A/B Build Timings (`devmap_build_ab.sh`)

### DevCouncil (n = 3 interleaved reps; see `devcouncil-ab-runs.tsv`)

| Kind | Arm | Total min/med/max (s) | Persist min/med/max (s) | Write min/med/max (s) | Prune min/med/max (s) | DB Size (MB) |
|---|---|---:|---:|---:|---:|---:|
| `cold` | `v45` | 61.718 / 63.761 / 63.838 | 21.092 / 21.166 / 21.263 | 20.055 / 20.126 / 20.232 | 0.018 / 0.019 / 0.020 | 525.8 |
| `cold` | `v46` | 62.945 / 64.168 / 65.201 | **20.086** / 20.162 / 20.448 | **19.048** / 19.167 / 19.334 | 0.018 / 0.019 / 0.020 | **363.3** |
| `inc1` | `v45` | 12.876 / 12.924 / 13.009 | 3.267 / 3.282 / 3.307 | 3.218 / 3.227 / 3.258 | 0.016 / 0.017 / 0.017 | 577.9 |
| `inc1` | `v46` | 12.971 / 13.114 / 13.137 | 3.313 / 3.328 / 3.358 | 3.262 / 3.278 / 3.297 | 0.016 / 0.017 / 0.017 | **415.3** |
| `inc2` | `v45` | 13.365 / 14.489 / 15.013 | 3.762 / 3.810 / 3.847 | 3.177 / 3.227 / 3.244 | 0.349 / 0.352 / 0.365 | 577.9 |
| `inc2` | `v46` | 13.889 / 13.916 / 13.971 | 4.289 / 4.318 / 4.319 | 3.237 / 3.247 / 3.252 | 0.811 / 0.835 / 0.836 | **415.3** |

*Same-binary noise floor on DevCouncil (`v46_a` vs `v46_b`, n = 2; see `devcouncil-noise-runs.tsv`):*
- `cold total`: 60.766s vs 63.230s (min delta 2.46s / 4.0%); `cold persist`: 20.229s vs 20.628s (min delta 0.40s / 1.9%); `db_bytes`: 0.0 MB delta.
- Cold `persist` speedup (**-1.006s / -4.8%**) is 2.5x above the `persist` noise floor. Steady-state `inc2` `prune_gen` adds ~0.46s for unreferenced `symbols` retirement.

### GitPulse (n = 2 interleaved reps; see `gitpulse-ab-runs.tsv`)

| Kind | Arm | Total min/med/max (s) | Persist min/med/max (s) | Write min/med/max (s) | Prune min/med/max (s) | DB Size (MB) |
|---|---|---:|---:|---:|---:|---:|
| `cold` | `v45` | 133.525 / 134.426 / 135.326 | 39.912 / 40.523 / 41.134 | 37.743 / 38.427 / 39.112 | 0.016 / 0.017 / 0.018 | 912.6 |
| `cold` | `v46` | 139.389 / 139.553 / 139.716 | **39.389** / 40.934 / 42.478 | **37.336** / 38.865 / 40.394 | 0.017 / 0.017 / 0.017 | **676.4** |
| `inc1` | `v45` | 28.604 / 28.955 / 29.305 | 7.590 / 7.694 / 7.799 | 7.519 / 7.624 / 7.730 | 0.016 / 0.016 / 0.016 | 1028.6 |
| `inc1` | `v46` | **28.033** / 28.070 / 28.108 | 7.851 / 7.880 / 7.909 | 7.781 / 7.809 / 7.837 | 0.016 / 0.016 / 0.017 | **792.4** |
| `inc2` | `v45` | 28.538 / 28.777 / 29.016 | 8.835 / 8.905 / 8.976 | 7.564 / 7.636 / 7.708 | 0.750 / 0.754 / 0.759 | 1029.2 |
| `inc2` | `v46` | 30.105 / 30.352 / 30.599 | 10.387 / 10.454 / 10.521 | 8.155 / 8.255 / 8.356 | 1.663 / 1.701 / 1.739 | **793.0** |

## 3. Peak RSS Delta (`ru_maxrss` via `os.wait4`)

| Corpus | v45 Peak RSS (MiB) | v46 Peak RSS (MiB) | Delta |
|---|---:|---:|---:|
| DevCouncil-cold | 2642.94 | 2649.95 | +7.01 MiB (+0.26%) |
| GitPulse-cold | 5067.98 | 5063.98 | -4.00 MiB (-0.08%) |

## 4. Interleaved Query Latency Delta (n = 5 reps, min / med / max ms)

| Corpus | Query | v45 (ms) | v46 (ms) | Delta (min) |
|---|---|---:|---:|---:|
| DevCouncil | `literals --exact` | 72.50 / 73.18 / 89.15 | 76.77 / 78.45 / 80.11 | +4.27 ms |
| DevCouncil | `literals` (substring) | 251.92 / 255.80 / 262.52 | **208.70** / 213.55 / 219.51 | **-43.22 ms (-17.2%)** |
| DevCouncil | `status` | 902.95 / 919.49 / 1718.82 | 915.73 / 937.52 / 2115.71 | +12.78 ms (+1.4%) |
| GitPulse | `literals --exact` | 77.95 / 79.93 / 82.81 | 81.79 / 82.44 / 87.53 | +3.84 ms |
| GitPulse | `literals` (substring) | 328.57 / 331.85 / 381.15 | **286.34** / 292.05 / 301.91 | **-42.23 ms (-12.9%)** |
| GitPulse | `status` | 1694.09 / 1703.80 / 3437.84 | 1700.84 / 1723.92 / 1746.77 | +6.75 ms (+0.4%) |

## 5. Parity & Legacy Reader Verification

- `benchmarks/devmap_graph_parity.sh` on GitPulse (v45 vs v46):
  - `nodes.tsv` (145,691 rows): `2df5381983a9924c48dba4d779ad5b36dc0fab3d43f05c3ca491a5d2e760fbef` — **IDENTICAL**
  - `edges.tsv` (548,981 rows): `3a535f08bd7bd0641fc73e39ac6407aa9fae69de4069513e0cc330c1124e05b1` — **IDENTICAL**
  - `unresolved.tsv` (1,106,322 rows): `dd2e07102d678554320d63e5cbb42a85f13a13b3c9e1d26386b8673eb51c1c51` — **IDENTICAL**
  - `dead.tsv` (59,346 rows): `79551890ace93c31588df2459f6d41c816149941941f2755a24b59f219e13f32` — **IDENTICAL**
  - `partial.tsv` (20 rows): **IDENTICAL**
- `benchmarks/devmap_ledger_parity.sh` on GitPulse (v45 vs v46):
  - `texts.tsv` (223,112 rows): `9113785aef0837831780124cd76bca39b91ade9773fcc6422b32be0513ba4e1a` — **IDENTICAL**
  - `rows-all.tsv` (1,106,324 rows, live + closed + opened): `b7cafed3029d8660407537942848c3ca84b4f22ff0b90ab5dd87c3ba5acb5fe4` — **IDENTICAL**
- `literals` exact and substring JSON parity: **100% IDENTICAL** across v45-on-v45, v46-on-v46, and **v45-binary-on-v46-store** (proving `MIN_READER_SCHEMA_VERSION = 30` compatibility with real compiled v45 readers).
