# Scoped `CI:local` Git-Replay & Fault-Injection Calibration Report

- **Generated (UTC):** `2026-12-14T19:35:32.435632+00:00`
- **DevMap binary:** `devmap 0.2.5 (store schema 39, code graph schema 2, extract schema 123, stack lease format 2, resolution reuse epoch 17, build 4292ef7fbb25)`
- **Hardware:** `Linux-6.18.65-x86_64-with-glibc2.39` · `4` vCPU · `7.77 GiB RAM`
- **Tool versions:** `rustc=rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo=cargo 1.100.1 (3acc79c0c 2026-11-05)`, `go=go version go1.24.3 linux/amd64`, `node=v22.23.5`, `cargo_nextest=cargo-nextest 0.9.152 (26ebeda79 2026-11-13)`
- **Planner under test:** `DevCouncil/rust/devmap-cli/src/commands/affected.rs` + `GitPulse/src-tauri/src/ci_local.rs` (`plan_ci_from_affected`, `rust_scope`)

## Gate Evaluation

| Metric | Measured | Target Gate | Status |
|---|---:|---:|---|
| Verified test-breaking mutations/commits | 112 | `>= 100` | **PASS** |
| Defect-escape rate | 0.00% (0/112) | `<= 5.0%` | **PASS** |
| Fail-closed fallback rate | 92.86% (104/112) | `<= 30.0%` | **FAIL** |
| Median wall-time savings across timed trials | 49.5% | `>= 20.0%` | **PASS** |

## Per-Repository Replay Breakdown

| Repository | Pinned Commit | Language | Breaking Cases | Scoped Runs | Fallback Runs | Fallback Rate | Escaped Defects | Escape Rate |
|---|---|---|---:|---:|---:|---:|---:|---:|
| [bytes](https://github.com/tokio-rs/bytes) | `67edc2b999d6` | `rust` | 36 | 0 | 36 | 100.0% | 0 | 0.0% |
| [zustand](https://github.com/pmndrs/zustand) | `e76346b36c1e` | `frontend` | 12 | 7 | 5 | 41.7% | 0 | 0.0% |
| [jotai](https://github.com/pmndrs/jotai) | `cee57633e01e` | `frontend` | 12 | 0 | 12 | 100.0% | 0 | 0.0% |
| [cobra](https://github.com/spf13/cobra) | `27be41434d81` | `go` | 36 | 0 | 36 | 100.0% | 0 | 0.0% |
| [viper](https://github.com/spf13/viper) | `e4b6dba70383` | `go` | 16 | 1 | 15 | 93.8% | 0 | 0.0% |

## Fail-Closed Fallback Breakdown by Reason

| Fallback Reason | Count | Share of All Runs |
|---|---:|---:|
| `fail_closed_graph` | 104 | 92.9% |

## Repeated Wall-Time Trials (1 warmup + 5 measured runs)

| Repo (`lang`) | Seed File | Full Suite Median (IQR / Noise) | Native Incremental Median (IQR) | Scoped `CI:local` Median (IQR) | Savings vs Full | Scoped? |
|---|---|---:|---:|---:|---:|---|
| `bytes` (`rust`) | `src/buf/limit.rs` | 28007 ms (IQR 817 ms / 2.9%) | `cargo nextest run`: 51308 ms (IQR 4382 ms) | 28007 ms (IQR 817 ms) | **0.0%** | fallback: fail_closed_graph |
| `zustand` (`typescript`) | `src/vanilla/shallow.ts` | 7957 ms (IQR 186 ms / 2.3%) | `vitest run --changed`: 2456 ms (IQR 9 ms) | 2400 ms (IQR 22 ms) | **69.8%** | yes |
| `cobra` (`go`) | `doc/md_docs.go` | 945 ms (IQR 24 ms / 2.6%) | — | 478 ms (IQR 13 ms) | **49.5%** | yes |
