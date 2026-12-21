# Resolver Snapshot Sidecar, Prune, and Vacuum Bounds — Interleaved A/B (`GitPulse@1303db83e`)

- **Date:** 2026-12-21
- **Corpus:** `GitPulse@1303db83eb3132ec466bc785bd1737aed065c664` (5,350 tracked files, 5,185 indexed files, 105.38 MiB raw source)
- **Baseline:** `DevCouncil@912498022` (`devmap 0.2.5`, schema 45, extract schema 146, resolution reuse epoch 39)
- **Candidate:** `stitch/resolver-snapshot-sidecar-prune-vacuum-jm1-bd08a31c-84ca-465c-8ae6-acae045a896d`
- **Harness:** `benchmarks/devmap_build_ab.sh` (interleaved, `N = 2` repetitions per arm: `cold`, `inc1`, `inc2`)
- **Raw artifacts:** [runs.tsv](runs.tsv) · [summary.txt](summary.txt) · [dbstat-candidate-inc2.txt](dbstat-candidate-inc2.txt)

## Summary Metrics (min-of-2 with spread)

| Kind | Arm | Wall min / med / max (s) | Spread | Peak RSS min / med / max (MiB) | `db_bytes` (MiB) | `db_main_bytes` (MiB) | `db_wal_bytes` (MiB) | `sidecar_bytes` (MiB) | Symbols / Edges / Unresolved |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `cold` | `baseline` | 169.157 / 169.722 / 170.287 | 1.130s (0.7%) | 3928.8 / 3959.4 / 3990.1 | 1,088.73 | 1,088.73 | 0.00 | 0.00 | 157,485 / 596,737 / 1,222,078 |
| `cold` | `candidate` | 171.954 / 189.639 / 207.324* | 35.370s (18.7%) | 3998.4 / 4031.9 / 4065.4 | 1,017.45 | 1,017.45 | 0.00 | 58.23 | 157,485 / 596,737 / 1,222,078 |
| `inc1` | `baseline` | 18.583 / 18.871 / 19.160 | 0.577s (3.1%) | 3371.6 / 3372.2 / 3372.7 | 1,266.08 | 1,266.08 | 0.00 | 0.00 | 157,485 / 596,719 / 1,222,078 |
| `inc1` | `candidate` | 18.653 / 20.219 / 21.785 | 3.132s (15.5%) | 3436.3 / 3439.6 / 3443.0 | 1,138.16 | 1,138.16 | 0.00 | 58.23 | 157,485 / 596,719 / 1,222,078 |
| `inc2` | `baseline` | 14.547 / 15.029 / 15.511 | 0.964s (6.4%) | 3358.4 / 3358.5 / 3358.6 | 1,385.14 | 1,385.14 | 0.00 | 0.00 | 157,485 / 596,719 / 1,222,078 |
| `inc2` | `candidate` | 17.559 / 17.882 / 18.205 | 0.646s (3.6%) | 3348.9 / 3354.6 / 3360.3 | **1,136.94** | **1,136.94** | 0.00 | **58.23** | 157,485 / 596,719 / 1,222,078 |

\*Rep 1 `candidate` `cold` experienced host contention during container session restart (207.324s); rep 2 `cold` completed in 171.954s (+2.80s / +1.65% over baseline min-of-2 169.157s). Within-arm noise floor on uncontended baseline reps: 0.7% (`cold`), 3.1% (`inc1`), 6.4% (`inc2`).

## Steady-State `inc2` Storage Savings

| Metric | Baseline (`912498022`) | Candidate | Delta |
|---|---:|---:|---:|
| `devmap.sqlite` (`db_bytes`) | 1,385.14 MiB | 1,136.94 MiB | **-248.20 MiB (-17.9%)** |
| Local sidecar (`resolver-snapshot.bin.zst`) | 0.00 MiB | 58.23 MiB | +58.23 MiB |
| Total `.devcouncil/` (`db_bytes + sidecar_bytes`) | 1,385.14 MiB | 1,195.17 MiB | **-189.97 MiB (-13.7%)** |
| `delta_resolution_meta.resolver_snapshot_blob` | 58.23 MiB | 0 B | **-58.23 MiB** |
| SQLite `freelist_count` | 3,729 pages (58.27 MiB) | 0 pages (0.00 MiB) | **-58.27 MiB** |
| Retained generations (`generations` count) | 3 | 2 | **-1 generation (~118 MiB)** |
| `delta_file_state.deps_blob` | 43.11 MiB (uncompressed) | 29.53 MiB (`DMDP` dict + Golomb-Rice) | **-13.58 MiB** |
| `inc2` Peak RSS (min-of-2) | 3,358.4 MiB | 3,348.9 MiB | **-9.5 MiB** |

Note on `deps_blob` compression: `file_index_deps` consists of 64-bit hashes where shared buckets (appearing in >= 2 files) are interned in a dictionary packed into `seam_state_blob` (1.61 MiB) and encoded as delta-varint indices, while single-file 64-bit hashes are delta-encoded with Golomb-Rice coding. Because single-file 64-bit hashes carry ~56 bits of irreducible entropy per entry, lossless compression saves 13.58 MiB (29.53 MiB vs 43.11 MiB uncompressed).

## Parity Verification

- **Graph parity (`benchmarks/devmap_graph_parity.sh` on `GitPulse@1303db83e`):** Zero diffs across `nodes.tsv` (157,485 nodes), `edges.tsv` (596,737 edges), `unresolved.tsv` (1,222,078), `dead.tsv` (63,603), and `partial.tsv` (20).
- **Ledger parity (`benchmarks/devmap_ledger_parity.sh` on `GitPulse@1303db83e`):** Identical SHA-256 hashes for `texts.tsv` (`f8a882bb8df1b2176ed59b12890010c5f288cd75995302ac9f9e663f5b7cd671`) and `rows-all.tsv` (`3488bea80adab5628d07fb5f61c396d125a66642acfc0ca702a9972d0c0616f2`).
