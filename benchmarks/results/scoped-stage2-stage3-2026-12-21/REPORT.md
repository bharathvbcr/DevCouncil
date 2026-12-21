# Benchmark Report: Keep Stage 2 and Stage 3 Scoped to Affected Files

- **Date**: 2026-12-21
- **Baseline**: `DevCouncil@912498022` (`base_a`, `base_b`)
- **Patched**: `stitch/scope-stage2-stage3-affected-files-jm1-bddb01e1-f0e1-4503-871b-64d91ed34b06` (`patched`)
- **Corpus**: `GitPulse@1303db83eb3132ec466bc785bd1737aed065c664` (`1303db83e`)
  - **Indexed files**: `5,185`
  - **Graph size**: `157,485` symbols, `596,737` resolved edges, `1,222,078` unresolved references
- **Harness**: `benchmarks/devmap_build_ab.sh` with `N = 3` interleaved repetitions (`base_a`, `base_b`, `patched` rotated each rep)
- **Build flags**: `CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --locked -p devmap-cli --bin devmap` (identical for baseline and patched)

## Summary of `inc2` (Steady-State 1-File Incremental Build)

| Metric | `base_a` (min / med / max) | `base_b` (min / med / max) | `patched` (min / med / max) | Delta vs faster baseline (`base_b`) |
| --- | --- | --- | --- | --- |
| **Total wall time** | `14.222 / 14.788 / 15.188 s` (spread `0.965s`, `6.5%`) | `13.180 / 13.502 / 13.559 s` (spread `0.380s`, `2.8%`) | **`7.601 / 7.689 / 7.721 s`** (spread `0.120s`, `1.6%`) | **`-5.579 s` min (`-42.3%`, `1.73x`)** / `-5.813 s` med (`-43.1%`) |
| **Stage 2 (`resolve`)** | `5.840 / 5.872 / 5.965 s` | `5.849 / 5.873 / 6.366 s` | **`0.907 / 0.922 / 0.930 s`** | **`-4.942 s` min (`-84.5%`, `6.45x`)** / `-4.951 s` med (`-84.3%`) |
| **Stage 3 (`analyze`)** | `0.582 / 0.596 / 0.659 s` | `0.573 / 0.576 / 0.607 s` | **`0.106 / 0.106 / 0.109 s`** | **`-0.467 s` min (`-81.5%`, `5.41x`)** / `-0.470 s` med (`-81.6%`) |
| **Stage 4 (`persist:write`)** | `3.898 / 3.913 / 4.409 s` | `2.383 / 3.147 / 3.370 s` | **`1.665 / 1.666 / 1.670 s`** | **`-0.718 s` min (`-30.1%`)** / `-1.481 s` med (`-47.1%`) |
| **Peak RSS** | `3,351.4 / 3,352.0 / 3,368.1 MiB` | `3,344.3 / 3,360.2 / 3,361.6 MiB` | **`899.0 / 899.4 / 899.4 MiB`** | **`-2,445.3 MiB` min (`-73.1%`)** / `-2,460.8 MiB` med (`-73.2%`) |
| **Store size (`db_bytes`)** | `1,452,425,216 B` (`1,452.4 MB`) | `1,452,425,216 B` (`1,452.4 MB`) | **`1,391,460,352 B`** (`1,391.5 MB`) | **`-60,964,864 B` (`-58.14 MiB`, `-4.2%`)** |

- **Peak RSS target**: Pre-regression target was `< 2,464.9 MiB`. Patched `inc2` peaks at **`899.0 MiB` min (`899.4 MiB` med)**, **1,565.9 MiB below** the pre-regression level.
- **Scoped telemetry on `patched` `inc1` & `inc2`**:
  - `scoped_stage2_stage3`: `true`
  - `delta_file_state_rows_decoded`: `1` (down from all `5,185` files)
  - `extraction_json_decodes`: `0` (down from all `5,185` files; changed file prior extraction served from cache)
  - `resolver_snapshot_rewritten`: `false` (skips re-encoding and overwriting the `58.23 MiB` snapshot blob when `resolver_mutated == false`)
  - All Stage 4 fast paths active (`scoped_digests`, `edge_snapshot_patched`, `dead_symbols_carried`, `architecture_carried`, `summary_snapshot_carried`, `intel_carried`, `packages_carried`).
- **Graph count consistency**: On `inc1` and `inc2`, `patched` preserves exact cold-build edge count (`596,737`), whereas baseline dropped 18 non-file-keyed edges (`596,719`) when reloading all `delta_file_state` rows.

## A/A Noise Floor (`base_a` vs `base_b`, median)

- `cold`: `182.684 s` vs `182.432 s` -> `-0.251 s` (`-0.1%`, `1.00x`)
- `inc1`: `18.171 s` vs `17.291 s` -> `-0.879 s` (`-4.8%`, `1.05x`)
- `inc2`: `14.788 s` vs `13.502 s` -> `-1.286 s` (`-8.7%`, `1.10x`)

The observed A/B improvements on `inc2` (`-42.3%` to `-48.0%` total wall time, `-84.5%` Stage 2, `-73.1%` peak RSS) exceed the A/A noise floor by 5x–10x.

## `cold` and `inc1` Summary

- **`cold` (min / med / max)**:
  - `base_a`: `181.206 / 182.684 / 185.474 s` (spread `4.267s`, `2.3%`), RSS `3,919.5 / 3,988.7 / 3,992.3 MiB`, DB `1,141.6 MB`
  - `base_b`: `181.658 / 182.432 / 219.170 s` (spread `37.513s`, `20.6%`), RSS `3,968.8 / 3,971.8 / 3,984.5 MiB`, DB `1,141.6 MB`
  - `patched`: `179.988 / 182.231 / 182.254 s` (spread `2.266s`, `1.2%`), RSS `3,916.2 / 3,923.5 / 3,989.6 MiB`, DB `1,141.6 MB`
- **`inc1` (min / med / max)**:
  - `base_a`: `16.937 / 18.171 / 18.185 s` (spread `1.248s`, `6.9%`), Stage 2 `6.231 s` min, RSS `3,359.2 MiB` min
  - `base_b`: `17.042 / 17.291 / 18.024 s` (spread `0.982s`, `5.7%`), Stage 2 `5.994 s` min, RSS `3,363.1 MiB` min
  - `patched`: **`8.025 / 8.216 / 8.264 s`** (spread `0.239s`, `2.9%`), Stage 2 **`0.927 s`** min (`-84.5%`), RSS **`899.3 MiB`** min (`-73.2%`)

## Query Latency Delta (5 Interleaved Repetitions on Post-`inc2` GitPulse DB)

| Query | Baseline min (ms) | Baseline med (ms) | Patched min (ms) | Patched med (ms) | Delta min | Delta med |
| --- | --- | --- | --- | --- | --- | --- |
| `status --json` | `1317.45` | `1353.58` | `1330.02` | `1351.28` | `+12.57 ms` (`+1.0%`) | `-2.30 ms` (`-0.2%`) |
| `dead --json` | `498.14` | `512.61` | `500.51` | `514.21` | `+2.38 ms` (`+0.5%`) | `+1.60 ms` (`+0.3%`) |
| `search main --json` | `273.30` | `279.32` | `279.02` | `284.07` | `+5.73 ms` (`+2.1%`) | `+4.75 ms` (`+1.7%`) |
| `architecture --json` | `195.72` | `202.63` | `197.96` | `201.38` | `+2.24 ms` (`+1.1%`) | `-1.25 ms` (`-0.6%`) |
| `diagnostics --json` | `2550.35` | `2671.74` | `2604.12` | `2640.11` | `+53.77 ms` (`+2.1%`) | `-31.63 ms` (`-1.2%`) |

All query latencies are within measurement noise (~1–2%), with no query latency regression.

## Raw Data

- `runs.tsv`: per-rep raw measurements from `benchmarks/devmap_build_ab.sh`
- `summary.txt`: aggregated summary emitted by `benchmarks/devmap_build_ab.sh`
