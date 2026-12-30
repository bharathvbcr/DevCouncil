# Selective Hybrid SCIP + Bounded LSP Enrichment Follow-Up Study (`20261229-study`)

## 1. Executive Verdict

- **Hypothesis verdict:** **REFUTED** (Decision: **`drop`** — remove `DEVMAP_EXP_HYBRID_ENRICH` from code; keep `--lsp` off by default).
  - **SCIP oracle lookup fix succeeded:** Supporting native SCIP symbol parsing (`parse_scip_symbol`) in `rust/devmap-query/src/query_match.rs` and querying qualified SCIP callees in `benchmarks/hybrid_enrich_study.py` reduced DevCouncil SCIP caller oracle unverified cells from **11 -> 0** (passing `<= 3`, `100%` of 27 callee symbols / 28 definitions resolved with `resolution == Available`), while keeping bare-name ambiguity refusals intact.
  - **Refutation trigger (DevCouncil SCIP caller oracle F1):** Even with **0 unverified cells** and **301 `rust-analyzer` LSP edges added**, verified DevCouncil SCIP caller oracle F1 remained **0.4965** (P = `0.3398`, R = `0.9211`, TP = `35/38`, returned = `103`) on both baseline and hybrid arms — **0.0000 F1 lift** and well below the frozen `graphify` CLI target (**0.687** F1).
  - **Refutation trigger (4-language blast-radius recall):** Frozen `20261222-study` already established four-language micro recall at **30.77%** (vs **65.0%** refutation floor / **75.0%** target) and micro precision at **13.48%** (vs **20.0%** target), with TypeScript barrel/type-reference expansion (`colinhacks/zod`) and Swift `sourcekit-lsp` provisioning (`apple/swift-argument-parser`) out of scope. On this offline host, external 4-repo git clones under `/tmp/accuracy-corpus` were absent and are recorded honestly as `did_not_run: missing_corpus`.
  - **Query latency:** Median `devmap impact` wall time was **0.2731 s** (baseline) and **0.2736 s** (hybrid), passing `< 0.500 s`.

## 2. DevCouncil SCIP Caller Oracle Evaluation (3 Deterministic Repeats)

Evaluated against `benchmarks/results/scip-oracle/devcouncil-combined.json` (`scip-caller-oracle/v1`, 27 queried callee symbols / 28 qualified SCIP callee definitions across Python, Go, Rust, and TypeScript) across 3 deterministic offline repeats (0.00% variance across repeats).

| Arm | Build Wall (s) | SCIP Edges Added | LSP Edges Added | Overall P / R / F1 | TP / Expected / Returned | Unverified Cells | Median Query Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| Baseline (`DEVMAP_EXP_HYBRID_ENRICH=0`) | 70.85 | 0 | 0 | 0.3398 / 0.9211 / 0.4965 | 35 / 38 / 103 | **0** | 0.2731 |
| Hybrid (`DEVMAP_EXP_HYBRID_ENRICH=1`) | 112.36 | 0 | 301 | 0.3398 / 0.9211 / 0.4965 | 35 / 38 / 103 | **0** | 0.2736 |
| Previous `20261222-study` (bare-name lookup) | 89.85 / 157.48 | 0 / 83 | 0 / 184 | 0.4167 / 1.0000 / 0.5882 | 20 / 20 / 48 | 11 | 0.3944 / 0.3989 |
| Frozen `graphify` CLI (`20261221-sixtool-accuracy`, target to beat) | — | — | — | 0.550 / 0.917 / 0.687 | — | 16 | — |

### Per-Stratum Breakdown (Identical Across Both Arms and All 3 Repeats)

| Stratum | Symbols | Expected | Returned | True Positives | Precision | Recall | F1 | Unverified Cells |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `direct` | 26 | 35 | 99 | 33 | 0.3333 | 0.9429 | 0.4925 | 0 |
| `interface` | 1 | 2 | 4 | 2 | 0.5000 | 1.0000 | 0.6667 | 0 |
| `namesake` | 1 | 1 | 14 | 0 | 0.0000 | 0.0000 | 0.0000 | 0 |

### Why Hybrid Enrichment Cannot Close the Oracle Gap

1. Resolving all 11 previously unverified cells (`11 -> 0`) expanded verified oracle coverage from `20` to `38` expected caller edges (`35/38` true positives = `92.11%` recall).
2. However, precision dropped to `33.98%` (`35/103`) due to `68` false-positive callers already present in the syntax graph. Because `DEVMAP_EXP_HYBRID_ENRICH` is strictly additive on unresolved call sites, it cannot prune false-positive syntax callers and delivered **+0.0000 F1** despite adding `301` LSP edges and `+41.51 s` build wall time (`70.85 s -> 112.36 s`).

## 3. Honest `did_not_run` Accounting

- **LSP servers during DevCouncil hybrid build:**
  - `rust-analyzer` (`1.100.0`): `did_not_run: timed_out` after finishing `256/1,175` files and adding `301` LSP edges (`4,597` locations outside repo).
  - `typescript-language-server`: `did_not_run: missing_binary` (`90` files considered, `0` finished).
  - `pyright-langserver`: `did_not_run: missing_binary` (`118` files considered, `0` finished).
  - `sourcekit-lsp`: `did_not_run: missing_binary` (no Swift files in DevCouncil oracle).
- **Four-language external corpus (`eval_four_repo_suite`):**
  - `status: did_not_run` (`reason: missing_corpus`) for all 4 repos (`ripgrep`, `zod`, `click`, `swift-argument-parser`; 40 blast cases, 20 suspects cases) because `/tmp/accuracy-corpus` was not provisioned on this offline sandbox. Frozen 4-repo measurements from `benchmarks/results/hybrid-enrich/20261222-study/` remain intact and unmodified.

## 4. Provenance & Reproducibility

- **Run window (UTC):** `2026-12-30T04:08:12Z` to `2026-12-30T04:12:02Z`
- **DevMap binary SHA-256:** `90bddfe947aeb71da5b43ca4e6c1ecffe7c026e455d5a38014eb220522838749`
- **Repeats:** `3` (zero variance across repeats)
- **Zero paid API usage:** Local offline `rust-analyzer` only.
- **Raw data:** `benchmarks/results/hybrid-enrich/20261229-study/results.json`
