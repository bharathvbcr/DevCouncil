# Schema 46: Drop `idx_unresolved_rows_source_symbol` and Compact Unresolved Reasons

- **Date**: 2026-12-18
- **Baseline (`v45`)**: `main` at `358514d78` (`devmap 0.2.5`, store schema 45, extract schema 143, resolution reuse epoch 32)
- **Candidate (`v46`)**: branch `stitch/drop-source-symbol-index-compact-reasons-jm1-d62659ed-ffc0-4cfd-830d-ce192ab3a1e3` (`devmap 0.2.5`, store schema 46, `MIN_READER_SCHEMA_VERSION = 30`)
- **Harness**: `benchmarks/devmap_build_ab.sh` (interleaved ABBA repeated runs), `benchmarks/devmap_graph_parity.sh`, `benchmarks/devmap_ledger_parity.sh`, plus `sqlite3` `dbstat`, `resource.getrusage(RUSAGE_CHILDREN)` peak RSS, and 3-run min query latency.
- **Raw artifacts**: `devcouncil-runs.tsv`, `gitpulse-runs.tsv`, `devcouncil-noise-runs.tsv`, `dbstat-rss-queries.json`.

## 1. Corpora

| Corpus | Tracked files | Source size | Symbols | Edges | Unresolved calls |
|---|---:|---:|---:|---:|---:|
| **GitPulse** | 5,031 | 100.46 MB | 145,691 | 548,981 | 1,106,322 |
| **DevCouncil** | 4,576 | 114.80 MB | 63,212 | 258,315 | 510,761 |

Every arm produced identical `(symbols, edges, unresolved_calls)` counts and identical `nodes.tsv`, `edges.tsv`, and `dead.tsv` SHA-256 hashes under `benchmarks/devmap_graph_parity.sh`.

## 2. Store Footprint & Per-Table `dbstat` Breakdown (Cold Build)

| Relation / Metric | GitPulse v45 (MiB) | GitPulse v46 (MiB) | GitPulse Delta | DevCouncil v45 (MiB) | DevCouncil v46 (MiB) | DevCouncil Delta |
|---|---:|---:|---:|---:|---:|---:|
| **Total DB (`cold`)** | **870.34** | **728.30** | **-142.04 MiB (-16.32%)** | **501.45** | **428.53** | **-72.92 MiB (-14.54%)** |
| **Total DB (`inc2`, decimal MB from AB)** | **1029.2 MB** | **880.2 MB** | **-149.0 MB (-14.48%)** | **577.9 MB** | **501.5 MB** | **-76.4 MB (-13.22%)** |
| `idx_unresolved_rows_source_symbol` | 75.66 | 0.00 | -75.66 MiB (-100.0%) | 40.84 | 0.00 | -40.84 MiB (-100.0%) |
| `unresolved_texts` | 29.89 | 0.20 | -29.69 MiB (-99.3%) | 14.48 | 0.08 | -14.40 MiB (-99.4%) |
| `sqlite_autoindex_unresolved_texts_1` | 33.86 | 0.22 | -33.64 MiB (-99.4%) | 16.42 | 0.09 | -16.33 MiB (-99.5%) |
| *`unresolved_texts` + autoindex combined* | *63.75* | *0.42* | *-63.33 MiB (-99.3%)* | *30.90* | *0.17* | *-30.73 MiB (-99.4%)* |
| `unresolved_rows` (smaller `reason_id` varints) | 105.97 | 102.94 | -3.03 MiB (-2.9%) | 54.78 | 53.45 | -1.33 MiB (-2.4%) |
| `idx_unresolved_rows_live_source` (kept) | 11.59 | 11.59 | 0.00 MiB | 5.34 | 5.34 | 0.00 MiB |
| `idx_unresolved_rows_callee` (kept) | 16.22 | 16.22 | 0.00 MiB | 7.39 | 7.39 | 0.00 MiB |

### Why `unresolved_texts` shrank by >99%
Empirical inspection of `unresolved_texts` on v45 showed two sources of cardinality explosion:
1. `Resolution::AmbiguousGlobal` and `Resolution::CappedGlobal` formatted verbatim candidate arrays.
2. Boilerplate `Resolution::Unresolved { reason }` messages (`no resolution ladder rung matched "<callee>" in <path> family <Family>` and `no resolution rung matched <Kind> reference "<callee>" in <path> family <Family>...`) repeated `callee_name` and `source_file` (already stored on `unresolved_rows`), generating 104,706 unique strings on DevCouncil and ~223k on GitPulse.

Compacting both in `devmap-store/src/db/write.rs` (`format_ledger_reason`, shared with `fold_unresolved_digests`) collapsed DevCouncil `unresolved_texts` from **105,309 rows (14.70 MB raw text)** to **600 rows (62 KB raw text)** while keeping all non-boilerplate diagnostic reasons verbatim.

## 3. Interleaved A/B Build Timings (Min-of-2 with Spread)

### GitPulse (ABBA: `v45, v46, v46, v45`)

| Kind | Metric | v45 min (spread) | v46 min (spread) | Delta (min) |
|---|---|---:|---:|---:|
| `cold` | `total` | 129.437s (129.437..130.612s) | 125.234s (125.234..125.531s) | **-4.203s (-3.25%)** |
| `cold` | `persist` | 38.183s (38.183..38.412s) | 34.164s (34.164..34.414s) | **-4.019s (-10.53%)** |
| `cold` | `write` | 36.164s (36.164..36.478s) | 32.312s (32.312..32.475s) | **-3.852s (-10.65%)** |
| `inc1` | `total` | 27.961s (27.961..30.271s) | 27.679s (27.679..27.834s) | -0.282s (-1.01%) |
| `inc2` | `total` | 28.232s (28.232..28.696s) | 28.233s (28.233..28.470s) | +0.001s (0.00%) |

### DevCouncil (ABBA: `v45, v46, v46, v45`)

| Kind | Metric | v45 min (spread) | v46 min (spread) | Delta (min) |
|---|---|---:|---:|---:|
| `cold` | `total` | 59.667s (59.667..61.547s) | 57.423s (57.423..61.091s) | **-2.244s (-3.76%)** |
| `cold` | `persist` | 17.791s (17.791..17.854s) | 16.142s (16.142..16.393s) | **-1.649s (-9.27%)** |
| `cold` | `write` | 16.792s (16.792..16.861s) | 15.151s (15.151..15.443s) | **-1.641s (-9.77%)** |
| `inc1` | `total` | 12.757s (12.757..14.525s) | 12.815s (12.815..13.071s) | +0.058s (+0.45%) |
| `inc2` | `total` | 13.367s (13.367..13.530s) | 13.364s (13.364..13.655s) | -0.003s (-0.02%) |

### Noise Floor (DevCouncil same-binary `a=v46` vs `b=v46`)

| Kind | Metric | Arm `a` | Arm `b` | Noise floor |
|---|---|---:|---:|---:|
| `cold` | `total` | 58.984s | 59.941s | 0.957s (1.62%) |
| `cold` | `persist` | 17.350s | 16.145s | 1.205s (7.46%) |
| `cold` | `db_bytes` | 449.3 MB | 449.3 MB | 0.0 MB (0.00%) |
| `inc2` | `total` | 13.259s | 13.335s | 0.076s (0.57%) |

Cold `total` (-3.25% on GitPulse, -3.76% on DevCouncil) and `persist` (-10.53% on GitPulse, -9.27% on DevCouncil) improvements both exceed the measured noise floor.

## 4. Peak RSS & Query Latency (3-run min)

| Corpus | Metric | v45 | v46 | Delta |
|---|---|---:|---:|---:|
| **DevCouncil** | Cold build peak RSS | 2649.25 MiB | 2644.07 MiB | -5.18 MiB (-0.20%) |
| **DevCouncil** | `status` min latency | 918.11 ms | 911.65 ms | -6.46 ms (-0.70%) |
| **DevCouncil** | `dead` min latency | 245.26 ms | 245.04 ms | -0.22 ms (-0.09%) |
| **DevCouncil** | `impact unattributed_sites_within` min latency | 608.03 ms | 608.09 ms | +0.06 ms (+0.01%) |
| **DevCouncil** | `neighbors unattributed_sites_within` min latency | 654.65 ms | 652.63 ms | -2.02 ms (-0.31%) |
| **DevCouncil** | `search unattributed_sites_within` min latency | 102.91 ms | 102.75 ms | -0.16 ms (-0.16%) |
| **GitPulse** | Cold build peak RSS | 5056.72 MiB | 5065.69 MiB | +8.97 MiB (+0.18%, within allocator noise; peak occurs during resolve/extract before persist) |
| **GitPulse** | `status` min latency | 1716.02 ms | 1733.42 ms | +17.40 ms (+1.01%) |
| **GitPulse** | `dead` min latency | 386.10 ms | 391.42 ms | +5.32 ms (+1.38%) |
| **GitPulse** | `search open_read_only` min latency | 152.52 ms | 154.01 ms | +1.49 ms (+0.98%) |

## 5. Parity & Regression Verification

- `benchmarks/devmap_ledger_parity.sh`:
  - **Baseline (`v45`)**: exits 1 (`idx_unresolved_rows_source_symbol=1`, `verbatim_candidate_reasons=41` + 104,706 uncompacted boilerplate reasons).
  - **Candidate (`v46`)**: exits 0 (`idx_unresolved_rows_source_symbol=0`, `verbatim_candidate_reasons=0`, `total=510774 live=510762 closed=12 opened=13`, `texts.tsv` = 600 rows / 62 KB).
- `benchmarks/devmap_graph_parity.sh` (DevCouncil):
  - `nodes.tsv` SHA-256: `b0b19eaf94ecec68884efbe4d04ecf5533a4aedba8ebe48bc2f615faaf8d7833` (identical)
  - `edges.tsv` SHA-256: `faede9c763be9dbec1f60b528509363069c871510e75f3b5d08d68f5cd795d85` (identical)
  - `dead.tsv` SHA-256: `9acb9918f0c986e1d45fb076a37e57f27fdaf5eacfd742e59cdb3ea64d06f709` (identical)
