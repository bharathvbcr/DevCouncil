# Extraction Payload Zstd-Dictionary Sidecar — Size & Parity Benchmark

- **Date:** 2026-12-29
- **Candidate branch:** `stitch/offload-extraction-payloads-zstd-sidecar-jm1-5a3b2a6f-7aea-4fcf-9882-66fc4536ce73`
- **Schema floor:** `CURRENT_SCHEMA_VERSION = 48`, `MIN_READER_SCHEMA_VERSION = 48` (unchanged)
- **Sidecar format:** `DMEXT001` (`extraction-payloads.zst`) — trained zstd dictionary over stripped `Extraction` payloads (`symbols`, `clone_blocks`, `literals` stripped; `symbol_extras` and `cfg_test_literal_offsets` retained), sorted `(payload_id, payload_digest)` index, 32-byte SHA-256 footer, atomic temp-file + `sync_data` + rename write.
- **SQLite sentinel:** 34-byte dictionary-less zstd-1 frame (`{"_devmap_sidecar":1}`) stored in `file_payloads.extraction_json` so existing schema-48 readers inflate valid JSON without a dictionary.

## DevCouncil Corpus (`464a545aa`, 3,796 indexed files)

Baseline reference: `DevCouncil@b568b74c6` (`devmap.sqlite` 385.88 MiB, `file_payloads` 67.89 MiB).

| Metric | Baseline (`b568b74c6`) | Candidate (`464a545aa`) | Delta |
|---|---:|---:|---:|
| `devmap.sqlite` | 385.88 MiB | **304.56 MiB** (319,356,928 B) | **-81.32 MiB (-21.1%)** |
| `file_payloads` (`dbstat`) | 67.89 MiB | **3.62 MiB** (3,801,088 B) | **-64.27 MiB (-94.7%)** |
| `extraction-payloads.zst` | 0.00 MiB | **36.70 MiB** (38,485,149 B) | +36.70 MiB |
| `devmap.sqlite + extraction-payloads.zst` | 385.88 MiB | **341.26 MiB** | **-44.62 MiB (-11.6%)** |
| `resolver-snapshot.bin.zst` | — | 31.72 MiB (33,255,697 B) | — |
| Total store directory | — | 373.01 MiB (391,130,601 B) | — |
| Avg `length(extraction_json)` | ~18.7 KiB | **34.0 B** | **-99.8%** |

### Top 10 `dbstat` tables/indexes on DevCouncil (candidate)

| Object | Size (MiB) | Bytes |
|---|---:|---:|
| `ask_body_fts_content` | 33.08 | 34,684,928 |
| `delta_file_state` | 29.81 | 31,260,672 |
| `clone_block_rows` | 23.36 | 24,494,080 |
| `ledger_rows` | 18.84 | 19,759,104 |
| `edge_facts` | 16.61 | 17,416,192 |
| `payload_nodes` | 16.44 | 17,235,968 |
| `nodes_fts_content` | 10.86 | 11,386,880 |
| `ask_body_fts_data` | 10.86 | 11,386,880 |
| `literal_rows` | 10.52 | 11,026,432 |
| `symbol_texts` | 9.05 | 9,486,336 |

`file_payloads` dropped completely out of the top 10 (now 3.62 MiB across 3,796 rows).

## GitPulse Corpus (`ec93dbb73`, 6,317 indexed files, 196,314 symbols, 785,825 edges)

Baseline reference: `GitPulse@ff8eefbd2` (`devmap.sqlite` 758.86 MiB, `file_payloads` 127.16 MiB). Note that `GitPulse@ec93dbb73` is 724 commits ahead of `ff8eefbd2`.

| Metric | Baseline (`ff8eefbd2`) | Candidate (`ec93dbb73`) | Delta |
|---|---:|---:|---:|
| `devmap.sqlite` | 758.86 MiB | **632.67 MiB** (663,404,544 B) | **-126.19 MiB (-16.6%)** |
| `file_payloads` (`dbstat`) | 127.16 MiB | **5.91 MiB** (6,193,152 B) | **-121.25 MiB (-95.4%)** |
| `extraction-payloads.zst` | 0.00 MiB | **77.19 MiB** (80,940,422 B) | +77.19 MiB |
| `devmap.sqlite + extraction-payloads.zst` | 758.86 MiB | **709.86 MiB** | **-49.00 MiB (-6.5%)**\* |
| `resolver-snapshot.bin.zst` | — | 69.83 MiB (73,220,561 B) | — |
| Total store directory | — | 779.72 MiB (817,598,354 B) | — |
| Avg `length(extraction_json)` | ~21.1 KiB | **34.0 B** | **-99.8%** |

\*Measured with the initial zstd level 3 / 64 KiB trained dictionary configuration (881.06 MiB stripped JSON compressed **11.46x** into 76.89 MiB of frames + 0.30 MiB dict/index/footer) against a 724-commit-older GitPulse baseline. The final committed implementation further tunes `extraction_sidecar.rs` to zstd level 6 with a 112 KiB trained dictionary while keeping decompression speed unchanged and preserving raw-frame copying for unchanged files on incremental builds.

### Top 10 `dbstat` tables/indexes on GitPulse (candidate)

| Object | Size (MiB) | Bytes |
|---|---:|---:|
| `delta_file_state` | 62.53 | 65,568,768 |
| `ask_body_fts_content` | 62.06 | 65,077,248 |
| `ledger_rows` | 46.11 | 48,349,184 |
| `edge_facts` | 39.98 | 41,926,656 |
| `clone_block_rows` | 38.09 | 39,944,192 |
| `payload_nodes` | 35.38 | 37,093,376 |
| `nodes_fts_content` | 24.19 | 25,362,432 |
| `ask_fts_content` | 19.83 | 20,791,296 |
| `symbol_texts` | 19.78 | 20,742,144 |
| `idx_symbol_texts_text` | 19.78 | 20,742,144 |

`file_payloads` dropped completely out of the top 10 (now 5.91 MiB across 6,317 rows).

## Parity & Resilience Verification

- **CLI query parity with vs. without `extraction-payloads.zst`:** Zero diff (`diff -u` exit 0) on both `DevCouncil` and `GitPulse` for `devmap status --json` and `devmap search --json` before and after removing `extraction-payloads.zst`.
- **Store integration test (`devmap-store --test extraction_payload_sidecar_parity`):** Verified compact sentinel storage, `DMEXT001` dictionary-compressed sidecar, lossless rehydration of `symbols` (including `symbol_extras`), `clone_blocks`, and `literals` (including `in_cfg_test`) against an in-memory inline store oracle, identical read-only queries with vs. without sidecar, clean cache miss on missing/truncated/bit-flipped/digest-mismatched sidecar, transparent legacy inline fallback, and stale-entry GC during `prune_generations_except_latest`.
- **Regression & compat suites:** `reader_floor`, `schema_versions_manifest`, `v29_compressed_extractions`, `v29_size_and_hot_path`, `delta_reuse_sqlite`, `v47_interned_rows`, `v48_shared_copies`, `streaming_sidecar_parity`, `dc-compat --test contract`, and all 27 `devmap-cli` `commands::cache` tests pass.
