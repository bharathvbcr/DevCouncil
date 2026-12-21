# Delta Sidecar Journal + Incremental CLI Analysis + Maintenance Gating A/B Benchmark

- **Date**: 2026-12-20
- **Corpus**: `bharathvbcr/GitPulse` @ `fbfaa116efe58481aed209ef75597692ffbb7b36` (5,110 indexed files; 153,828 symbols; 581,097 edges; 1,183,489 unresolved references)
- **Harness**: `benchmarks/devmap_build_ab.sh` (3 interleaved reps, ABAB order rotated per rep)
- **Baseline (`base`)**: `main` (`06a94bd2c37a`), store schema 45, extract schema 146, resolution reuse epoch 39
- **Optimized (`opt`)**: branch `stitch/delta-sidecar-journal-incremental-cli-jm1-91207063-f231-4759-bcaa-b37b5ad5a9a5` (`e8fd8782fd53`), store schema 45, extract schema 146, resolution reuse epoch 39

## Results Summary (3-rep medians)

| Kind | Metric | `base` (`main`) | `opt` (branch) | Delta | Speedup |
|---|---|---:|---:|---:|---:|
| **`inc2`** | **Total wall** | **24.520 s** (spread 1.9%) | **11.090 s** (spread 0.5%) | **-13.431 s (-54.8%)** | **2.21x** |
| `inc2` | `resolve` | 11.846 s | 4.540 s | -7.306 s (-61.7%) | 2.61x |
| `inc2` | `analyze` | 5.257 s | 0.539 s | -4.718 s (-89.7%) | 9.75x |
| `inc2` | `persist` | 3.088 s | 1.842 s | -1.246 s (-40.3%) | 1.68x |
| `inc2` | `prune_gen` + `vacuum` | 0.797 s + 0.458 s | 0.000 s + 0.000 s | -1.255 s (-100%) | — |
| `inc2` | Peak RSS | 2,464.0 MiB | 2,519.8 MiB | +55.8 MiB (+2.3%) | — |
| **`inc1`** | **Total wall** | **25.124 s** (spread 8.1%) | **12.171 s** (spread 4.4%) | **-12.953 s (-51.6%)** | **2.06x** |
| **`cold`** | **Total wall** | **144.460 s** (spread 4.4%) | **143.275 s** (spread 2.1%) | **-1.184 s (-0.8%)** | **1.01x** |

## Parity & Guardrails

- **Graph counts**: `153,828 symbols / 581,097 edges / 1,183,489 unresolved` across all 18 builds (`cold`, `inc1`, `inc2` x 3 reps x 2 arms).
- **Schema versions**: `MIN_READER_SCHEMA_VERSION = 30`, `CURRENT_SCHEMA_VERSION = 45` (unchanged).
- **Delta journal**: `delta_index_used = true`, `delta_journal_frames = 2`, `analysis_incremental = true`, `files_resolved = 1` on `opt-*-inc2.json`.
- **Remaining latency in standalone CLI `inc2` (11.09s)**:
  - ~3.8s: decompressing/deserializing `resolver-index.bin.zst` + `resolution-meta.bin.zst`
  - ~4.5s: decompressing/deserializing `resolution-state.bin.zst` (581k edges + 1.18M unresolved) + `analysis-extractions.bin.zst`
  - ~1.84s: SQLite `persist:write` (history 0.75s, commit 0.87s, edges/unresolved/dead 0.51s)
  - ~0.54s: `analyze_incremental` + `derive_generation_architecture_incremental` + `analysis-state.bin.zst` persistence
  - ~0.40s: filesystem scan + manifest discovery + selective extraction
  (Further reductions toward <1,000 ms for standalone CLI require memory-mapped/indexed sidecars or avoiding full-corpus edge/unresolved deserialization on narrow 1-file edits.)
