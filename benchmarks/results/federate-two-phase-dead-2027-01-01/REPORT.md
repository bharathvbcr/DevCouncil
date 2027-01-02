# Bounded concurrency and two-phase dead supergraph processing

Measured 2027-01-01 on Linux x86_64 (4 vCPUs, glibc 2.39). Release builds using the
workspace's `[profile.release]` (`lto = "thin"`, `codegen-units = 1`).

- **Arm A (baseline)**: `aa5cb13e4` — `federate clones` and `federate dead` hardcode
  `Freshness::WalkTree`, Pass 2 of `clones` and Step 2b/2c of `impact` re-open with
  `WalkTree`, and `federate_dead_in_with_limits` loads `local_extractions` and
  `latest_edges(0.0)` across all repositories concurrently in `map_entries_parallel`.
- **Arm B (candidate)**: `federate status|impact|clones|dead` all default to
  `Freshness::GenerationOnly` with opt-in `--check-freshness` and global
  `--no-freshness-walk` override; re-opens in `clones` Pass 2, `impact` Step 2b/2c,
  and `dead` Phase 2 use `Freshness::GenerationOnly`; `federate_dead_in_with_limits`
  splits into parallel Phase 1 metadata collection and concurrency-bounded Phase 2
  supergraph summarization (default 1 permit).
- **Harness**: `benchmarks/federate_queries_ab.py --rounds 2` (ABBA interleaved schedule;
  exact child Peak RSS via `os.wait4` `ru_maxrss`). Raw data: `results.json`.

## Corpus

4 repositories totaling **14,452 files**, **346,441 symbols**, **1,464,490 edges**,
and **1,639,202,816 B (~1.53 GiB)** of SQLite stores (all synced with `workspace sync`
before measurement):

| Repository | Commit | Files | Symbols | Edges | Store size |
|---|---|---:|---:|---:|---:|
| `DevCouncil` | `aa5cb13e4` | 3,869 | 78,079 | 339,361 | 431.3 MiB |
| `Gusset` | `59e94bf95` | 602 | 8,442 | 33,972 | 40.0 MiB |
| `Manvi` | `5ea7de22b` | 3,602 | 54,902 | 279,441 | 263.6 MiB |
| `WayLode` | `af9ce086a` | 6,379 | 205,018 | 811,716 | 828.4 MiB |
| **Total** | — | **14,452** | **346,441** | **1,464,490** | **1,563.3 MiB** |

## Noise floor

Process startup (`devmap --version`, 4 interleaved rounds):

- Arm A: min **10.41 ms**, median **10.56 ms**, spread **2.36 ms**
- Arm B: min **10.42 ms**, median **11.27 ms**, spread **1.40 ms**

## Interleaved A/B results

Every pair of JSON outputs was compared between Arm A and Arm B (`source_freshness`
stripped when comparing default `GenerationOnly` against baseline `WalkTree`) and was
**100% identical** (`parity_ok: true`).

| Query | A min (spread) | B min (spread) | Latency delta | Peak RSS, A to B | RSS delta |
|---|---:|---:|---:|---:|---:|
| `federate status` (default) | 47.0 ms (0.5 ms) | 36.3 ms (0.7 ms) | -10.7 ms | 19.9 to 23.4 MiB | +3.5 MiB |
| `federate impact Store --intra-repo-hops 2 --check-freshness` | 2,924.9 ms (418.2 ms) | 2,420.0 ms (12.0 ms) | **-504.9 ms (-17.3%)** | 254.4 to 218.2 MiB | **-36.3 MiB** |
| `federate clones` (default) | 5,299.0 ms (235.8 ms) | 1,605.6 ms (3.6 ms) | **-3,693.4 ms (-69.7%)** | 410.5 to 219.8 MiB | **-190.7 MiB** |
| `federate clones --check-freshness` | 5,281.5 ms (6.0 ms) | 3,168.1 ms (119.7 ms) | **-2,113.4 ms (-40.0%)** | 425.8 to 404.6 MiB | **-21.2 MiB** |
| `federate dead` (default) | 24,947.8 ms (2,018.0 ms) | 39,559.4 ms (193.0 ms) | +14,611.6 ms (+58.6%) | 3,426.7 to 2,300.1 MiB | **-1,126.6 MiB (-32.9%)** |

## Notes

- Eliminating the duplicate Pass 2 tree walk cut `federate clones --check-freshness` by
  **2.11 s (-40.0%)**, and defaulting `federate clones` to `Freshness::GenerationOnly`
  cut default latency by **3.69 s (-69.7%)** and Peak RSS by **190.7 MiB**.
- Eliminating duplicate Step 2b/2c tree walks cut `federate impact --intra-repo-hops 2 --check-freshness`
  by **504.9 ms (-17.3%)**.
- On this 14,452-file / 1.46M-edge corpus (where `WayLode` alone is 828.4 MiB /
  811,716 edges and uses 1,578.9 MiB Peak RSS by itself), bounding Phase 2 supergraph
  execution to 1 concurrent heavy repository reduced `federate dead` Peak RSS by
  **1,126.6 MiB (-32.9%, from 3,426.7 MiB to 2,300.1 MiB)** while preserving exact
  output parity. Serializing Phase 2 across 4 repositories on 4 vCPUs trades wall-clock
  time (+14.6 s on this 1.46M-edge corpus) for the strict 1-repo heavy-phase memory
  ceiling.
