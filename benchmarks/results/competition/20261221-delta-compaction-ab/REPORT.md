# Reconstruct Delta Edges from Canonical Tables & Compact Delta State — Interleaved A/B Benchmark

- **Date**: 2026-12-21
- **Baseline**: `DevCouncil@912498022` (`main`)
- **Candidate**: `stitch/reconstruct-delta-edges-and-compact-state-jm0-8c1b0785-03d8-424e-b0b5-46ab635eb7b6`
- **Corpus**: `GitPulse@1303db83e` (5,350 tracked files, 5,185 indexed files, 157,485 symbols, 596,737 edges, 1,222,078 unresolved references)
- **Harness**: `benchmarks/devmap_build_ab.sh` (3 interleaved reps, arm order rotated each rep, cold + inc1 + inc2 per rep)
- **Schema**: `CURRENT_SCHEMA_VERSION = 45`, `MIN_READER_SCHEMA_VERSION = 30` (unchanged)

## Headline Results (Min / Median / Max of 3 Interleaved Reps)

| Stage | Metric | Baseline (`912498022`) | Candidate | Delta |
|---|---|---:|---:|---:|
| **cold** | Wall time (min / med / max) | 154.883 / 157.325 / 159.784 s (spread 3.1%) | 154.504 / 154.977 / 155.448 s (spread 0.6%) | **-2.348 s (-1.5%)** |
| **cold** | Peak RSS (med) | 3,990.8 MiB | 3,952.5 MiB | **-38.3 MiB** |
| **cold** | `db_bytes` (`db_main` + `db_wal`) | 1,141,620,736 B (1,088.73 MiB) | 1,068,548,096 B (1,019.05 MiB) | **-69.68 MiB (-6.4%)** |
| **inc1** | Wall time (min / med / max) | 13.799 / 13.895 / 14.074 s (spread 2.0%) | 13.078 / 13.163 / 13.315 s (spread 1.8%) | **-0.732 s (-5.3%)** |
| **inc1** | Peak RSS (med) | 3,370.2 MiB | 2,756.1 MiB | **-614.1 MiB** |
| **inc1** | `db_bytes` | 1,327,579,136 B (1,266.08 MiB) | 1,193,508,864 B (1,138.22 MiB) | **-127.86 MiB (-10.1%)** |
| **inc2** | Wall time (min / med / max) | 11.371 / 11.630 / 11.907 s (spread 4.6%) | 14.091 / 14.201 / 14.215 s (spread 0.9%) | +2.571 s (+22.1%; includes +0.821 s `prune_gen` + 0.727 s `vacuum` skipped on baseline) |
| **inc2** | Peak RSS (med) | 3,354.1 MiB | 2,729.5 MiB | **-624.6 MiB** |
| **inc2** | `db_bytes` (`db_main` / `db_wal` / `sidecar`) | 1,452,425,216 B (**1,385.14 MiB**) / 0 / 0 | 1,193,984,000 B (**1,138.67 MiB**) / 0 / 0 | **-246.47 MiB (-17.8%)** |

## Steady-State `inc2` `dbstat` Breakdown

Full table breakdown is in [`dbstat-tables.txt`](dbstat-tables.txt) and scalar invariants in [`dbstat-summary.txt`](dbstat-summary.txt):

| Component | Baseline (`912498022`) | Candidate (`inc2`) | Saved |
|---|---:|---:|---:|
| Retained generations | 3 | **2** | ~117 MiB |
| Freelist pages (`freelist_count * page_size`) | 58.27 MiB (3,729 pages) | **0.00 MiB (0 pages)** | 58.27 MiB |
| `delta_file_state.deps_blob` | 43.11 MiB | **14.81 MiB** | 28.30 MiB |
| `delta_file_state.edges_blob` | 12.52 MiB | **0.00 MiB** | 12.52 MiB |
| `delta_file_state.unresolved_blob` | 13.13 MiB | **0.00 MiB** | 13.13 MiB |
| `delta_resolution_meta.resolver_snapshot_blob` | 58.23 MiB (zstd lvl 1) | **47.79 MiB** (zstd lvl 3 + 28-bit buckets) | 10.44 MiB |
| **Total `devmap.sqlite` (`inc2`)** | **1,385.14 MiB** | **1,138.67 MiB** | **246.47 MiB** |
| **External sidecars (`sidecar_bytes`)** | **0 B** | **0 B** | 0 B |

## Parity Verification

- **`benchmarks/devmap_graph_parity.sh` (baseline vs candidate on `GitPulse@1303db83e`)**:
  - `nodes`: `c2831fb74fc6594e9e2694ffc58f4402511f367b0a31bf58b757237b7916fe9c` (exact match)
  - `edges`: `acc54f910155c62286627edef9fd57120abc1180719cf85f8487460168f4f007` (exact match)
  - `unresolved`: `8218d182ed0ea13abe64cb4e1d9343d079fa836af07fc8bc227ed9bd7ab06899` (exact match)
  - `dead`: `b668f75c0b4effa4328a00fed862318f6e01049287c19ad23089cd8b442a1f7b` (exact match)
- **`benchmarks/devmap_ledger_parity.sh` (baseline vs candidate on `GitPulse@1303db83e`)**:
  - `texts.tsv`: `f8a882bb8df1b2176ed59b12890010c5f288cd75995302ac9f9e663f5b7cd671` (exact match)
  - `rows-all.tsv`: `3488bea80adab5628d07fb5f61c396d125a66642acfc0ca702a9972d0c0616f2` (exact match)
- **`resolution_rate` parity across `cold`, `inc1`, and `inc2`**:
  - `resolved_sites = 383,271`, `unresolved_sites = 1,222,078`, `gross_permille = 242`, `net_permille = 476` (100% identical across all three builds).
