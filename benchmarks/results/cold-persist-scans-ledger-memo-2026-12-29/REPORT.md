# Cold Persistence Fast Paths & Streamed Ledger Memoization — A/B Benchmark Report

- **Date:** 2026-12-29
- **Corpus:** Frozen `GitPulse@ff8eefbd2` (`git archive ff8eefbd2`, 6,133 indexed files, 189,712 symbols, 758,653 edges, 1,495,362 unresolved calls)
- **Harness:** `benchmarks/cold_build_ab.py --rounds 2` (interleaved `AB / BA` schedule, `n=2` per arm)
- **Build flags (both arms identical):** `CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --locked --release -p devmap-cli --bin devmap`
- **Arms:**
  - `a` (baseline): `main` (`464a545aa`) `rust/devmap-store/src/db/write.rs`
  - `b` (patched): `stitch/perf-cold-persist-scans-ledger-memo` (`143eb43f2`)
- **Historical noise floor reference:** `1.11%` A/A noise floor (`1.39%` spread) on `GitPulse@ff8eefbd2` at `DevCouncil@b568b74c6`.

## Interleaved A/B Results (`benchmarks/cold_build_ab.py`)

| Metric | Arm A (baseline) min / med / max | Arm B (patched) min / med / max | Delta (min) | Delta (med) |
|---|---|---|---|---|
| Total wall time (`wall_s`) | `180.13 s` / `181.67 s` / `183.22 s` (spread `1.71%`) | `173.92 s` / `177.43 s` / `180.94 s` | **-6.21 s (-3.45%)** | **-4.24 s (-2.34%)** |
| `persist:write` (`persist_write_s`) | `47.13 s` / `48.46 s` / `49.80 s` | `46.39 s` / `48.88 s` / `51.37 s` | **-0.74 s (-1.57%)** | +0.42 s (+0.86%) |
| `persist:unresolved` (`persist_unresolved_s`) | `14.24 s` / `14.47 s` / `14.70 s` | `12.27 s` / `13.28 s` / `14.30 s` | **-1.97 s (-13.85%)** | **-1.19 s (-8.22%)** |
| `persist:commit` (`persist_commit_s`) | `0.482 s` / `0.488 s` / `0.493 s` | `0.492 s` / `0.495 s` / `0.497 s` | +0.009 s | +0.007 s |
| Store size (`store_bytes`) | `768,753,664 B` (733.14 MiB) | `768,753,664 B` (733.14 MiB) | **0 B (identical)** | **0 B (identical)** |

## Post-Build `latest_unresolved_class_counts` Benchmark (1,495,362 live rows)

Measured directly against the committed `GitPulse@ff8eefbd2` SQLite store (`store-b/devmap.sqlite`, 9 distinct classifications, 1,495,362 live rows):

| Query | Wall time | Speedup |
|---|---|---|
| Previous (`unresolved_rows` v47 view + `unresolved_texts` join) | `3,168.1 ms` | 1.00x |
| New (`ledger_rows` direct `GROUP BY classification_id` + 9 `unresolved_texts` PK lookups) | `1,206.2 ms` | **2.63x (-1,961.9 ms)** |

On the incremental edit in `benchmarks/devmap_ledger_parity.sh` (`inc1`, which runs `devmap build --json` and calls `latest_unresolved_class_counts`), total wall time dropped from `35.321 s` to `32.469 s` (**-2.852 s**).

## Parity Verification

Both parity harnesses passed with **zero diff** between baseline and patched binaries on `GitPulse@ff8eefbd2`:

- `benchmarks/devmap_graph_parity.sh`:
  - `nodes.tsv`: `6a3c6033c82910f4770346e64a0e712e1cbcb50a8e5b2dabb250b916afadc3c9` (189,712 rows) — **PARITY OK**
  - `edges.tsv`: `faaaf4cdb03473cf4d9d4f33e29e4149383a71a6e7489b367646ac679cdbe405` (758,653 rows) — **PARITY OK**
  - `unresolved.tsv`: `1b8a6f860060b972f5eacde3a81c4b2a4ac07f405e757ec23d6ff64b239ed5e1` (1,495,362 rows) — **PARITY OK**
  - `dead.tsv`: `f90c8f586c29e21dbf4f82e09ba525d9f7ced937103f3273dcb429778d0a67c4` (72,649 rows) — **PARITY OK**
- `benchmarks/devmap_ledger_parity.sh` (cold build + 1 incremental `.ts` edit: `total=1495364 live=1495363 closed=1 opened=2`):
  - `texts.tsv`: `bd2ca0bd7d8d5fef6d0ad1f3a3042a645a6d084577b8b0f87dfd612055c2afa0` — **PARITY OK**
  - `rows-all.tsv`: `20ed50cce695e5b19073a5de33e2a9d7da6262045714ad0df72c4aa975fce0a4` — **PARITY OK**
