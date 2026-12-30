# 64-Bit Hash Dictionary Indexes (`symbol_texts` + `literal_values`, Schema 49) A/B Benchmark

- **Date**: 2026-12-30
- **Harness**: `benchmarks/devmap_build_ab.sh` (3 interleaved reps per corpus, ABAB order rotated each rep; cold CLI mode, release profile `lto = "thin"`, `codegen-units = 1`)
- **Baseline (`base`)**: `main` @ `8b4344aea` (`CURRENT_SCHEMA_VERSION = 48`, `MIN_READER_SCHEMA_VERSION = 48`, full-text unique B-tree indexes `idx_symbol_texts_text` and `idx_literal_values_text`)
- **Candidate (`opt`)**: branch `stitch/replace-dict-text-indexes-with-hash-jm0-2b3c60d3-ed40-4b87-9a10-727c3a48ed88` (`CURRENT_SCHEMA_VERSION = 49`, `MIN_READER_SCHEMA_VERSION = 49`, non-unique 64-bit `text_hash` indexes `idx_symbol_texts_hash` and `idx_literal_values_hash` with collision-safe `(text_hash, text)` predicates)

## Corpora

| Corpus | Commit | Tracked Files | Tracked Size | Symbols | Edges | Unresolved |
|---|---|---:|---:|---:|---:|---:|
| `bharathvbcr/GitPulse` | `8c00a17e5` | 6,501 | 129.94 MiB (136,249,690 B) | 196,350 | 786,019 | 1,545,967 |
| `bharathvbcr/DevCouncil` | `8b4344aea` | 5,213 | 152.75 MiB (160,171,867 B) | 76,009 | 330,623 | 638,589 |

Graph counts (`symbols / edges / unresolved`) were identical across all 36 builds (18 on GitPulse, 18 on DevCouncil).

## 1. GitPulse (`8c00a17e5`) — 3-Rep Interleaved Build Timing & Peak RSS

| Kind | Metric | `base` (min / med / max, spread) | `opt` (min / med / max, spread) | Delta (median) | Delta (min) |
|---|---|---:|---:|---:|---:|
| **`cold`** | **Total wall** | 164.864 / **165.814** / 166.070 s (0.7%) | 164.934 / **166.355** / 166.369 s (0.9%) | +0.540 s (+0.3%) | +0.070 s (+0.0%) |
| `cold` | Stage 4 (`persist`) | 49.522 / **49.526** / 50.645 s | 49.249 / **49.391** / 49.508 s | -0.135 s (-0.3%) | -0.273 s (-0.6%) |
| `cold` | Peak RSS | 2,425.5 / **2,426.2** / 2,426.9 MiB | 2,421.0 / **2,424.8** / 2,425.9 MiB | -1.4 MiB (-0.1%) | -4.5 MiB (-0.2%) |
| **`inc1`** | **Total wall** | 13.481 / **13.492** / 13.872 s (2.9%) | 13.402 / **13.550** / 13.733 s (2.4%) | +0.059 s (+0.4%) | -0.079 s (-0.6%) |
| `inc1` | Peak RSS | 1,081.9 / **1,081.9** / 1,082.3 MiB | 1,079.9 / **1,080.8** / 1,081.4 MiB | -1.1 MiB (-0.1%) | -2.0 MiB (-0.2%) |
| **`inc2`** | **Total wall** | 13.738 / **13.794** / 14.327 s (4.3%) | 13.665 / **13.778** / 13.896 s (1.7%) | **-0.017 s (-0.1%)** | **-0.073 s (-0.5%)** |
| `inc2` | Stage 4 (`persist`) | 3.624 / **3.656** / 3.668 s | 3.529 / **3.548** / 3.712 s | **-0.108 s (-3.0%)** | -0.095 s (-2.6%) |
| `inc2` | Peak RSS | 1,079.5 / **1,081.5** / 1,081.8 MiB | 1,078.1 / **1,078.8** / 1,079.9 MiB | -2.7 MiB (-0.2%) | -1.4 MiB (-0.1%) |
| **`inc2`** | **DB size** | **785.16 MiB** (823,296,000 B) | **771.86 MiB** (809,353,216 B) | **-13.30 MiB (-1.69%)** | **-13,942,784 B** |

- **Noise floor (GitPulse)**: within-arm spread is `0.7%–0.9%` on `cold`, `2.4%–2.9%` on `inc1`, and `1.7%–4.3%` on `inc2`. All build-time deltas (`+0.3%`, `+0.4%`, `-0.1%`) are well within the measurement noise floor.

### GitPulse Per-Object `dbstat` Breakdown (post-`inc2`, 419,303 `symbol_texts` rows, 236,445 `literal_values` rows)

| SQLite Object | `base` (Schema 48) | `opt` (Schema 49) | Delta |
|---|---:|---:|---:|
| `idx_symbol_texts_text` -> `idx_symbol_texts_hash` | 19.78 MiB (20,742,144 B / 1,266 pg) | 6.80 MiB (7,127,040 B / 435 pg) | **-12.98 MiB (-65.6%)** |
| `idx_literal_values_text` -> `idx_literal_values_hash` | 9.78 MiB (10,256,384 B / 626 pg) | 3.83 MiB (4,014,080 B / 245 pg) | **-5.95 MiB (-60.9%)** |
| **Combined dictionary indexes** | **29.56 MiB** (30,998,528 B) | **10.63 MiB** (11,141,120 B) | **-18.94 MiB (-64.1%)** |
| `symbol_texts` table (+8 B `text_hash` column) | 19.78 MiB (20,742,144 B / 1,266 pg) | 23.39 MiB (24,526,848 B / 1,497 pg) | +3.61 MiB (+18.2%) |
| `literal_values` table (+8 B `text_hash` column) | 9.78 MiB (10,256,384 B / 626 pg) | 11.81 MiB (12,386,304 B / 756 pg) | +2.03 MiB (+20.8%) |
| **Net total DB size (`inc2`)** | **785.16 MiB** (823,296,000 B) | **771.86 MiB** (809,353,216 B) | **-13.30 MiB (-1.69%)** |

### GitPulse Cold CLI Query Latency & Output Parity (min of 3 runs on post-`inc2` DB)

| Query | `base` min | `opt` min | Delta | Semantic Parity |
|---|---:|---:|---:|---|
| `devmap status --json` | 221.60 ms | 209.74 ms | -11.86 ms (-5.4%) | Identical counts & fields (only `schema_version`/`db_path` differ) |
| `devmap search resolve --json` | 167.60 ms | 165.20 ms | -2.40 ms (-1.4%) | **100% identical** |
| `devmap dead --json` | 333.32 ms | 327.62 ms | -5.70 ms (-1.7%) | **100% identical** |
| `devmap literals localhost --exact --json` | 65.70 ms | 68.55 ms | +2.85 ms (+4.3%) | **100% identical** |

## 2. DevCouncil (`8b4344aea`) — 3-Rep Interleaved Build Timing & Peak RSS

| Kind | Metric | `base` (min / med / max, spread) | `opt` (min / med / max, spread) | Delta (median) | Delta (min) |
|---|---|---:|---:|---:|---:|
| **`cold`** | **Total wall** | 65.512 / **66.330** / 67.007 s (2.3%) | 66.237 / **66.487** / 67.516 s (1.9%) | +0.157 s (+0.2%) | +0.725 s (+1.1%) |
| `cold` | Peak RSS | 1,350.6 / **1,352.6** / 1,353.6 MiB | 1,344.6 / **1,349.6** / 1,366.6 MiB | -3.0 MiB (-0.2%) | -6.0 MiB (-0.4%) |
| **`inc1`** | **Total wall** | 4.295 / **4.308** / 5.547 s (29.1%) | 4.237 / **4.276** / 4.301 s (1.5%) | -0.032 s (-0.7%) | -0.058 s (-1.4%) |
| `inc1` | Peak RSS | 569.6 / **569.9** / 571.3 MiB | 566.8 / **569.1** / 571.0 MiB | -0.8 MiB (-0.1%) | -2.8 MiB (-0.5%) |
| **`inc2`** | **Total wall** | 4.357 / **4.407** / 4.504 s (3.3%) | 4.266 / **4.360** / 4.380 s (2.6%) | **-0.048 s (-1.1%)** | **-0.091 s (-2.1%)** |
| `inc2` | Peak RSS | 563.5 / **563.7** / 565.8 MiB | 561.3 / **561.5** / 562.3 MiB | -2.2 MiB (-0.4%) | -2.2 MiB (-0.4%) |
| **`inc2`** | **DB size** | **392.58 MiB** (411,648,000 B) | **384.70 MiB** (403,390,464 B) | **-7.88 MiB (-2.01%)** | **-8,257,536 B** |

- **Noise floor (DevCouncil)**: within-arm spread is `1.9%–2.3%` on `cold` and `2.6%–3.3%` on `inc2`. All build-time deltas (`+0.2%`, `-0.7%`, `-1.1%`) are within the measurement noise floor.

### DevCouncil Per-Object `dbstat` Breakdown (post-`inc2`, 179,145 `symbol_texts` rows, 152,205 `literal_values` rows)

| SQLite Object | `base` (Schema 48) | `opt` (Schema 49) | Delta |
|---|---:|---:|---:|
| `idx_symbol_texts_text` -> `idx_symbol_texts_hash` | 9.08 MiB (9,519,104 B / 581 pg) | 2.89 MiB (3,031,040 B / 185 pg) | **-6.19 MiB (-68.2%)** |
| `idx_literal_values_text` -> `idx_literal_values_hash` | 7.00 MiB (7,340,032 B / 448 pg) | 2.45 MiB (2,572,288 B / 157 pg) | **-4.55 MiB (-65.0%)** |
| **Combined dictionary indexes** | **16.08 MiB** (16,859,136 B) | **5.34 MiB** (5,603,328 B) | **-10.74 MiB (-66.8%)** |
| `symbol_texts` table (+8 B `text_hash` column) | 9.09 MiB (9,535,488 B / 582 pg) | 10.64 MiB (11,157,504 B / 681 pg) | +1.55 MiB (+17.0%) |
| `literal_values` table (+8 B `text_hash` column) | 7.02 MiB (7,356,416 B / 449 pg) | 8.33 MiB (8,732,672 B / 533 pg) | +1.31 MiB (+18.7%) |
| **Net total DB size (`inc2`)** | **392.58 MiB** (411,648,000 B) | **384.70 MiB** (403,390,464 B) | **-7.88 MiB (-2.01%)** |

### DevCouncil Cold CLI Query Latency & Output Parity (min of 3 runs on post-`inc2` DB)

| Query | `base` min | `opt` min | Delta | Semantic Parity |
|---|---:|---:|---:|---|
| `devmap status --json` | 159.22 ms | 163.24 ms | +4.02 ms (+2.5%) | Identical counts & fields |
| `devmap search resolve --json` | 144.71 ms | 152.95 ms | +8.24 ms (+5.7%) | **100% identical** |
| `devmap dead --json` | 258.62 ms | 228.86 ms | -29.76 ms (-11.5%) | **100% identical** |
| `devmap literals symbol_texts --exact --json` | 108.32 ms | 106.49 ms | -1.83 ms (-1.7%) | **100% identical** |
| `devmap impact rust/devmap-store/src/db.rs::Store --json` | 427.35 ms | 469.17 ms | +41.82 ms (+9.8%) | **100% identical** |

## Artifacts

- `gitpulse-runs.tsv` / `gitpulse-summary.txt`: raw per-build timings and `devmap_build_ab.sh` summary on `GitPulse@8c00a17e5`
- `devcouncil-runs.tsv` / `devcouncil-summary.txt`: raw per-build timings and `devmap_build_ab.sh` summary on `DevCouncil@8b4344aea`
