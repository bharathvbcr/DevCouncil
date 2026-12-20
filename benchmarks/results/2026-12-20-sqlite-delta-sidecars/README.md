# SQLite-Backed Delta Sidecar Benchmark (`GitPulse@fbfaa116e`)

## Summary

Retiring `resolution-reuse-39-zst2` (~84.0 MiB), `analysis-extractions.bin.zst` (~64.3 MiB), and `resolution-state.bin.zst` (~22.4 MiB) in favor of reading `file_payloads`, `edge_rows`, `unresolved_rows`, `unresolved_texts`, and `paths` directly from SQLite saves **170.69 MiB** (**-62.5%**) of sidecar disk space on `bharathvbcr/GitPulse@fbfaa116e` while **improving** both incremental latency and peak RSS, with zero SQLite schema changes (`MIN_READER_SCHEMA_VERSION = 30`) and byte-for-byte identical SQLite table sizes.

## Methodology

- **Corpus**: `bharathvbcr/GitPulse@fbfaa116e` (5,110 indexed files, 153,828 symbols, 581,097 resolved edges, 1,183,489 unresolved sites)
- **Baseline**: `DevCouncil@06a94bd2c` (`devmap-base`)
- **Candidate**: Branch `stitch/replace-delta-sidecars-with-sqlite-jm1-c9125013-88a0-4cc3-9a7c-ba2e9dcb4ab9` (`devmap-new`)
- **Build Parity**: Both binaries compiled identically with `CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --bin devmap`
- **Protocol**: 3 interleaved A/B pairs (`base 0`, `new 0`, `base 1`, `new 1`, `base 2`, `new 2`). Each run resets `.devcouncil/` (preserving tracked `config.yaml`), executes `devmap --json build .` (cold), edits `src/status.ts` and rebuilds (`inc1`), then edits `src/lib/views/commitFilter.ts` and rebuilds (`inc2`).
- **Metrics**: Wall-clock latency via `time.perf_counter()`, exact per-process peak RSS via `os.wait4` (`ru_maxrss`), disk sizes via directory walk, SQLite per-table sizes via `dbstat`. Summary reports **min-of-3**, **median**, **spread (`max - min`)**, and **noise floor (`spread / min * 100%`)**.

## Latency & Peak RSS (Min-of-3 Interleaved Pairs)

| Phase | Metric | Baseline (`06a94bd2c`) | New Branch | Delta | Baseline Spread (Noise) | New Spread (Noise) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| **Cold** | Latency (ms) | 159,848.4 | **154,509.0** | **-3.3% (-5.34 s)** | 5,398.2 ms (3.38%) | 3,480.8 ms (2.25%) |
| **Cold** | Peak RSS (MiB) | 5,469.8 | **5,449.5** | **-0.4% (-20.3 MiB)** | 3.0 MiB (0.05%) | 26.5 MiB (0.49%) |
| **inc1** (`src/status.ts`) | Latency (ms) | 26,773.1 | **25,340.4** | **-5.4% (-1.43 s)** | 4,674.8 ms (17.46%) | 5,674.9 ms (22.39%) |
| **inc1** (`src/status.ts`) | Peak RSS (MiB) | 2,474.0 | **2,265.1** | **-8.4% (-208.9 MiB)** | 3.1 MiB (0.13%) | 15.0 MiB (0.66%) |
| **inc2** (`commitFilter.ts`) | Latency (ms) | 27,165.8 | **21,896.8** | **-19.4% (-5.27 s)** | 1,427.6 ms (5.25%) | 660.9 ms (3.02%) |
| **inc2** (`commitFilter.ts`) | Peak RSS (MiB) | 2,474.6 | **2,183.6** | **-11.8% (-291.0 MiB)** | 6.0 MiB (0.24%) | 13.1 MiB (0.60%) |

- `delta_index_used: true` on all 3 runs of both `inc1` and `inc2` for both baseline and new branch.
- `parity_exact_match: true` across baseline and new branch.

## Disk Breakdown (`.devcouncil/`, excluding tracked `config.yaml`)

| Artifact | Baseline (`06a94bd2c`) | New Branch | Savings |
| --- | ---: | ---: | ---: |
| `codeintel/devmap.sqlite` | 970,620,928 B (925.66 MiB) | 970,620,928 B (925.66 MiB) | 0 B |
| `resolution-reuse-39-zst2/` (5,112 files) | 88,086,191 B (84.01 MiB) | **0 B (retired)** | **-84.01 MiB** |
| `resolution-delta-39-ext146-zst1/analysis-extractions.bin.zst` | 67,429,455 B (64.31 MiB) | **0 B (retired)** | **-64.31 MiB** |
| `resolution-delta-39-ext146-zst1/resolution-state.bin.zst` | 23,471,320 B (22.38 MiB) | **0 B (retired)** | **-22.38 MiB** |
| `resolution-delta-39-ext146-zst1/resolver-index.bin.zst` | 62,154,758 B (59.28 MiB) | 62,154,803 B (59.28 MiB) | +45 B |
| `resolution-delta-39-ext146-zst1/resolution-meta.bin.zst` | 45,423,954 B (43.32 MiB) | 45,427,211 B (43.32 MiB) | +3,257 B |
| Metadata (`budget.json`, `generation.json`, `sidecar-stamp.json`, `blobs-fingerprint.json`) | 331 B | 607 B | +276 B |
| **Total Sidecars** | **286,566,009 B (273.29 MiB)** | **107,582,621 B (102.60 MiB)** | **-170.69 MiB (-62.5%)** |
| **Total State Dir** | **1,257,186,942 B (1,198.95 MiB)** | **1,078,203,554 B (1,028.26 MiB)** | **-170.69 MiB (-14.2%)** |

## SQLite Table Breakdown (`dbstat`, Top 15 Objects)

All 84 SQLite tables and indexes are byte-for-byte identical between baseline and new branch (full table breakdown in `results.json`):

| SQLite Table / Index | Baseline Bytes | New Branch Bytes | MiB |
| --- | ---: | ---: | ---: |
| `unresolved_rows` | 119,193,600 | 119,193,600 | 113.67 |
| `file_payloads` | 104,988,672 | 104,988,672 | 100.12 |
| `edge_rows` | 94,257,152 | 94,257,152 | 89.89 |
| `idx_unresolved_rows_source_symbol` | 85,114,880 | 85,114,880 | 81.17 |
| `generation_scoped_attribution_buckets` | 74,612,736 | 74,612,736 | 71.16 |
| `payload_literals` | 72,433,664 | 72,433,664 | 69.08 |
| `ask_body_fts_content` | 50,397,184 | 50,397,184 | 48.06 |
| `idx_payload_literals_value` | 47,595,520 | 47,595,520 | 45.39 |
| `payload_clone_blocks` | 44,613,632 | 44,613,632 | 42.55 |
| `sqlite_autoindex_unresolved_texts_1` | 37,486,592 | 37,486,592 | 35.75 |
| `unresolved_texts` | 33,095,680 | 33,095,680 | 31.56 |
| `payload_nodes` | 29,032,448 | 29,032,448 | 27.69 |
| `nodes_fts_content` | 19,906,560 | 19,906,560 | 18.98 |
| `idx_unresolved_rows_callee` | 18,202,624 | 18,202,624 | 17.36 |
| `ask_fts_content` | 16,384,000 | 16,384,000 | 15.62 |
