# Reconstruct Delta Edges and Unresolved Rows from Canonical SQLite Tables — Interleaved A/B Benchmark

- **Date**: 2026-12-29
- **Baseline**: `DevCouncil@464a545aa` (`main`)
- **Candidate**: `stitch/reconstruct-delta-edges-unresolved-jm0-abb7d848-9152-4655-9208-ca22598484f0`
- **Corpus**: `GitPulse@84b418c0c` (5,772 tracked files, 5,600 indexed files, 170,958 symbols, 677,274 edges, 1,366,494 unresolved references)
- **Harness**: `benchmarks/devmap_build_ab.sh` (3 interleaved reps, arm order rotated each rep, cold + inc1 + inc2 per rep)
- **Schema**: `CURRENT_SCHEMA_VERSION = 48`, `MIN_READER_SCHEMA_VERSION = 48` (unchanged; `edges_blob` and `unresolved_blob` columns retained as empty `x''`)

## Headline Results (Min / Median / Max of 3 Interleaved Reps)

| Stage | Metric | Baseline (`464a545aa`) | Candidate | Delta |
|---|---|---:|---:|---:|
| **cold** | Wall time (min / med / max) | 146.283 / 147.946 / 164.984 s (spread 12.6%, mean 153.071 s) | 146.251 / 148.929 / 151.131 s (spread 3.3%, mean 148.770 s) | +0.983 s med / **-4.301 s mean** |
| **cold** | Peak RSS (min / med / max) | 2,185.6 / 2,200.7 / 2,231.3 MiB | 2,200.8 / 2,207.1 / 2,220.7 MiB | +6.4 MiB med (-10.6 MiB max) |
| **cold** | `db_bytes` (`db_main` + `db_wal`) | 697,581,568 B (665.27 MiB) | 663,715,840 B (632.97 MiB) | **-32.30 MiB (-4.9%)** |
| **inc1** | Wall time (min / med / max) | 8.082 / 8.097 / 9.694 s (spread 19.9%) | 8.131 / 8.149 / 8.152 s (spread 0.3%) | +0.052 s (+0.6%) |
| **inc1** | Peak RSS (med) | 973.7 MiB | 974.2 MiB | +0.5 MiB |
| **inc1** | `db_bytes` | 723,664,896 B (690.14 MiB) | 689,782,784 B (657.83 MiB) | **-32.31 MiB (-4.7%)** |
| **inc2** | Wall time (min / med / max) | 8.478 / 8.546 / 8.557 s (spread 0.9%) | 8.450 / 8.480 / 8.508 s (spread 0.7%) | **-0.065 s (-0.8%)** |
| **inc2** | Peak RSS (med) | 974.1 MiB | 974.6 MiB | +0.5 MiB |
| **inc2** | `db_bytes` (`db_main` / `db_wal` / `sidecar`) | 721,764,352 B (**688.33 MiB**) / 0 / 61.16 MiB | 687,882,240 B (**656.02 MiB**) / 0 / 61.16 MiB | **-32.31 MiB (-4.7%)** |

## Steady-State `inc2` `dbstat` Breakdown

Full table breakdown is in [`dbstat-tables.txt`](dbstat-tables.txt) and scalar invariants in [`dbstat-summary.txt`](dbstat-summary.txt):

| Component | Baseline (`464a545aa`) | Candidate (`inc2`) | Saved |
|---|---:|---:|---:|
| `delta_file_state` (total B-tree) | 54.64 MiB (3,497 pages; 47.82 MiB payload, 6.75 MiB unused) | **22.34 MiB** (1,430 pages; 19.00 MiB payload, 3.29 MiB unused) | **32.30 MiB (-59.1%)** |
| `delta_file_state.deps_blob` | 18.97 MiB (19,888,482 B) | **18.97 MiB** (19,888,480 B) | 0.00 MiB (unchanged) |
| `delta_file_state.edges_blob` | 14.13 MiB (14,812,077 B) | **0.00 MiB (0 B)** | **14.13 MiB** |
| `delta_file_state.unresolved_blob` | 14.68 MiB (15,392,888 B) | **0.00 MiB (0 B)** | **14.68 MiB** |
| `delta_file_state` B-tree unused space | 6.75 MiB | **3.29 MiB** | **3.46 MiB** |
| Freelist pages (`freelist_count * page_size`) | 0.00 MiB (0 pages) | **0.00 MiB (0 pages)** | 0.00 MiB |
| **Total `devmap.sqlite` (`inc2`)** | **688.33 MiB** (44,053 pages) | **656.02 MiB** (41,985 pages) | **32.31 MiB** |

## Parity Verification

- **`benchmarks/devmap_graph_parity.sh` (baseline vs candidate on `GitPulse@84b418c0c`, cold)**:
  - `nodes`: `a3df874df3d07c5ba095255b2c56e950c7a365b87510a933f40cf4c403151bc3` (exact match)
  - `edges`: `ea214171df65e928b2bed4ca4e3635fd288fe7a9a461e41f828d1511766a706c` (exact match)
  - `unresolved`: `657f8025c374561770ce8a2f97b62b8c055ababa99d523d2b10e712f3f62bf55` (exact match)
  - `dead`: `e208daf2098b7e6d188a80c68940073e44d54e4a108cfae9a3169e31daa4ef8a` (exact match)
- **Incremental `inc1` graph parity (`apps/mobile/__tests__/approval-presentation.test.ts` edited)**:
  - `nodes`: `aee4ee5264a9ebec480248d8aa36f0e1907c4dc959fed1e6b01f897b92f5d5de` (exact match)
  - `edges`: `ea214171df65e928b2bed4ca4e3635fd288fe7a9a461e41f828d1511766a706c` (exact match)
  - `unresolved`: `657f8025c374561770ce8a2f97b62b8c055ababa99d523d2b10e712f3f62bf55` (exact match)
  - `dead`: `e208daf2098b7e6d188a80c68940073e44d54e4a108cfae9a3169e31daa4ef8a` (exact match)
- **Incremental `inc2` graph parity (`crates/waylode-cred-broker/src/lib.rs` edited)**:
  - `nodes`: `1c8c5f4754983bee382d554d4fffe741e45a3a967c5733c0dc139cd0223175cf` (exact match)
  - `edges`: `ea214171df65e928b2bed4ca4e3635fd288fe7a9a461e41f828d1511766a706c` (exact match)
  - `unresolved`: `657f8025c374561770ce8a2f97b62b8c055ababa99d523d2b10e712f3f62bf55` (exact match)
  - `dead`: `e208daf2098b7e6d188a80c68940073e44d54e4a108cfae9a3169e31daa4ef8a` (exact match)
- **`benchmarks/devmap_ledger_parity.sh` (baseline vs candidate on `GitPulse@84b418c0c`, cold + inc1 with row closes/opens)**:
  - `texts.tsv`: `b0bd1a5d1dd7ac68f33eb31cd4c043d0680f297739b331edf7878b3dcf18cadc` (exact match)
  - `rows-all.tsv`: `326d5f40627d0879f796bdc85d04024df4795d4b2370307b304d38e856d5a022` (exact match)
