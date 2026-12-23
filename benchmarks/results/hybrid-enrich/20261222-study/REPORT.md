# Selective Hybrid SCIP + Bounded LSP Build-Time Enrichment Study (`20261222-study`)

## 1. Executive Verdict

- **Hypothesis verdict:** **REFUTED** (Decision: **`iterate`** — keep behind `DEVMAP_EXP_HYBRID_ENRICH=1`, strictly off by default; do not promote to default-on).
  - **Refutation trigger 1 (4-language `devmap impact` recall):** Micro recall rose from **26.92% -> 30.77%** (+3.85 pp, +3 TPs) and micro precision rose from **12.21% -> 13.48%** (+1.27 pp), which is **below the 65.0% refutation floor** and **75.0% success gate** (and precision 13.48% < 20.0% gate).
  - **Refutation trigger 2 (DevCouncil SCIP caller oracle):** F1 remained **0.5882** (P = 0.4167, R = 1.0000) with **11 unverified cells** on both baseline and hybrid arms despite adding **83 SCIP edges** (`scip-python 0.6.8`, 1.69 s) and **184 LSP edges**. Did not beat `graphify` CLI (0.687 F1) or cut unverified cells to <= 3.
  - **Passed gates:** Query-time `devmap impact` median wall was **0.109 s** (well under the 0.500 s gate; baseline 0.152 s), and build-time enrichment stayed under the 90 s `LSP_PASS_BUDGET` on 3 of 4 repos (only 1 of 10 `colinhacks/zod` builds slightly exceeded 90 s at 93.59 s; median 48.91 s).

## 2. Four-Language Blast-Radius Evaluation (40 Breaking PRs, 3 Deterministic Repeats)

Evaluated on the frozen four-language subset of `benchmarks/results/accuracy/20261221-multirepo/` (`BurntSushi/ripgrep`, `colinhacks/zod`, `pallets/click`, `apple/swift-argument-parser`), 10 breaking PRs per repo, 3 repeats, offline environment enforced. All 3 repeats produced identical TP/FP/FN/walk_incomplete counts (0.00% variance).

### Overall (40 Cases)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | TP / FP / FN | `walk_incomplete` | Median Query Wall (s) | Median Build Wall (s) | Max Build Wall (s) | Builds > 90 s | Enriched Edges Added |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Baseline (`DEVMAP_EXP_HYBRID_ENRICH=0`) | 40 | 12.21% | 26.92% | 16.80% | 42.50% | 21 / 151 / 57 | 87.5% (35/40) | 0.1518 | 4.4300 | 11.9884 | 0 | 0 |
| Hybrid (`DEVMAP_EXP_HYBRID_ENRICH=1`) | 40 | 13.48% | 30.77% | 18.75% | 47.50% | 24 / 154 / 54 | 87.5% (35/40) | 0.1086 | 17.4541 | 93.5874 | 1 | 52,330 |
| **Delta (Hybrid - Baseline)** | — | **+1.27 pp** | **+3.85 pp** | **+1.95 pp** | **+5.00 pp** | **+3 / +3 / -3** | **0.0 pp** | **-0.0432 s** | **+13.0241 s** | **+81.5990 s** | **+1** | **+52,330** |

Frozen baseline comparison (`benchmarks/results/accuracy/20261221-multirepo/REPORT.md`): our baseline arm reproduces every per-repo `devmap impact` recall and precision figure in the frozen report to the exact decimal (`ripgrep` 41.2% / 28.0%, `zod` 18.2% / 6.2%, `click` 30.8% / 8.9%, `swift-argument-parser` 26.7% / 66.7%). On the same 4 repos, frozen `rg` (literal) achieves 64.7%–93.3% recall (10.3%–66.7% precision) and raw LSP `references` achieves 0.0%–15.4% recall (median wall 5.204 s).

### Per-Repository Breakdown (Blast Radius)

| Repo (Language) | LSP Server | Arm | Micro Precision | Micro Recall | Micro F1 | Macro Recall | TP / FP / FN | `walk_incomplete` | Median Query Wall (s) | Median Build Wall (s) | Max Build Wall (s) | LSP Edges Added | `did_not_run` Accounting |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `BurntSushi/ripgrep` (rust) | `rust-analyzer` | Baseline | 28.00% | 41.18% | 33.33% | 60.00% | 7 / 18 / 10 | 90.0% (9/10) | 0.1071 | 5.1555 | 7.2288 | 0 | — |
| `BurntSushi/ripgrep` (rust) | `rust-analyzer` | Hybrid | **30.77%** | **47.06%** | **37.21%** | **65.00%** | **8 / 18 / 9** | 90.0% (9/10) | 0.1016 | 24.4239 | 30.6533 | 16,026 | 3/10 `timed_out` (7/10 ran) |
| `colinhacks/zod` (typescript) | `typescript-language-server` | Baseline | 6.25% | 18.18% | 9.30% | 30.00% | 6 / 90 / 27 | 100.0% (10/10) | 0.1932 | 10.4506 | 11.9884 | 0 | — |
| `colinhacks/zod` (typescript) | `typescript-language-server` | Hybrid | 6.19% | 18.18% | 9.23% | 30.00% | 6 / 91 / 27 | 100.0% (10/10) | 0.1090 | 48.9148 | 93.5874 | 35,125 | 0/10 (10/10 ran; 1/10 > 90 s) |
| `pallets/click` (python) | `pyright-langserver` | Baseline | 8.89% | 30.77% | 13.79% | 40.00% | 4 / 41 / 9 | 80.0% (8/10) | 0.1719 | 3.1417 | 4.6607 | 0 | — |
| `pallets/click` (python) | `pyright-langserver` | Hybrid | **12.24%** | **46.15%** | **19.35%** | **55.00%** | **6 / 43 / 7** | 80.0% (8/10) | 0.1004 | 16.5617 | 29.2305 | 1,179 | 0/10 (10/10 ran) |
| `apple/swift-argument-parser` (swift) | `sourcekit-lsp` | Baseline | 66.67% | 26.67% | 38.10% | 40.00% | 4 / 2 / 11 | 80.0% (8/10) | 0.1769 | 3.1001 | 4.5928 | 0 | — |
| `apple/swift-argument-parser` (swift) | `sourcekit-lsp` | Hybrid | 66.67% | 26.67% | 38.10% | 40.00% | 4 / 2 / 11 | 80.0% (8/10) | 0.1731 | 2.9493 | 4.2130 | 0 | 10/10 `missing_binary` |

### Case-Level Deltas (Blast Radius)

- `click-blast-004`: `TP 0/1 -> 1/1`, `FP 0 -> 0` (+127 LSP edges, 15.30 s build)
- `click-blast-008`: `TP 0/2 -> 1/2`, `FP 0 -> 0` (+116 LSP edges, 11.94 s build)
- `ripgrep-blast-003`: `TP 1/2 -> 2/2`, `FP 1 -> 1` (+2,369 LSP edges, 26.37 s build)
- `click-blast-005`: `TP 1/1 -> 1/1`, `FP 21 -> 20` (-1 FP)
- `click-blast-006`: `TP 0/1 -> 0/1`, `FP 2 -> 3` (+1 FP)
- `click-blast-009`: `TP 1/1 -> 1/1`, `FP 4 -> 6` (+2 FP)
- `zod-blast-003`: `TP 0/3 -> 0/3`, `FP 0 -> 1` (+1 FP, +3,346 LSP edges)

## 3. Four-Language Regression-Suspects Evaluation (20 Bisect Regressions, 3 Repeats)

| Arm | Cases | Hit@1 | Hit@5 | MRR | Median Query Wall (s) | Median Build Wall (s) |
|---|---:|---:|---:|---:|---:|---:|
| Baseline (`DEVMAP_EXP_HYBRID_ENRICH=0`) | 20 | 55.0% | 75.0% | 0.6333 | 0.5273 | 4.6701 |
| Hybrid (`DEVMAP_EXP_HYBRID_ENRICH=1`) | 20 | 55.0% | 75.0% | 0.6333 | 0.4367 | 21.0998 |

Per-repo suspects (identical across both arms and all 3 repeats, matching frozen `20261221-multirepo/REPORT.md`):
- `BurntSushi/ripgrep`: Hit@1 60.0% / Hit@5 60.0% / MRR 0.600
- `colinhacks/zod`: Hit@1 60.0% / Hit@5 60.0% / MRR 0.600
- `pallets/click`: Hit@1 60.0% / Hit@5 80.0% / MRR 0.667
- `apple/swift-argument-parser`: Hit@1 40.0% / Hit@5 100.0% / MRR 0.667

## 4. DevCouncil SCIP Caller Oracle Evaluation (3 Repeats)

Evaluated against `benchmarks/results/scip-oracle/devcouncil-combined.json` (`scip-caller-oracle/v1`, 27 queried callee symbols across Python, Go, Rust, and TypeScript) using a real offline binary SCIP index generated by `scip-python 0.6.8` (`/tmp/devcouncil-py.scip`, 242 documents, 1,318 definitions mapped in 1.69 s) plus the selective hybrid LSP pass.

| Arm | Build Wall (s) | SCIP Edges Added | LSP Edges Added | Overall P / R / F1 | TP / Expected / Returned | Unverified Cells | Median Query Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| Baseline (`DEVMAP_EXP_HYBRID_ENRICH=0`) | 89.85 | 0 | 0 | 0.4167 / 1.0000 / 0.5882 | 20 / 20 / 48 | 11 | 0.3944 |
| Hybrid (`DEVMAP_EXP_HYBRID_ENRICH=1` + `scip-python`) | 157.48 | 83 | 184 | 0.4167 / 1.0000 / 0.5882 | 20 / 20 / 48 | 11 | 0.3989 |
| Frozen `devmap` CLI (`20261221-sixtool-accuracy`, older commit) | — | 0 | 0 | 0.469 / 1.000 / 0.639 | — | 9 | — |
| Frozen `graphify` CLI (`20261221-sixtool-accuracy`, target to beat) | — | — | — | 0.550 / 0.917 / 0.687 | — | 16 | — |

### Root Cause of Zero Oracle Movement

1. **All 11 unverified cells fail before graph traversal**, raising `DevMap impact resolution is not Available` (bare-name symbol ambiguity or missing symbol definition in `devmap impact` target lookup), not missing `uninferred_receiver` / `unresolved_member` edges.
2. **Recall on the verified subset is already 100.0%** (20/20 true positives); the 0.4167 precision ceiling is due to 28 false-positive callers already present in the syntax graph, which additive SCIP/LSP enrichment cannot remove.

## 5. Provenance & Reproducibility

- **Run window (UTC):** `2026-12-22T19:13:52Z` to `2026-12-22T19:34:22Z`
- **DevMap binary SHA-256:** `00c5029a33467941512e20c51df11bd05cfa5e09c3ad5514b0d2c6363a4f6873`
- **Repeats:** `3` (zero variance across repeats on all accuracy metrics)
- **Zero paid API usage:** Local offline `typescript-language-server` (with `typescript@5.7.3`), `pyright-langserver`, `rust-analyzer`, and `scip-python 0.6.8` only. `sourcekit-lsp` was absent on Linux and recorded honestly as `did_not_run: missing_binary`.
- **Raw data:** `benchmarks/results/hybrid-enrich/20261222-study/results.json`

### Reproducing

```bash
python3 benchmarks/hybrid_enrich_study.py \
  --devmap rust/target/release/devmap \
  --repos-dir /tmp/accuracy-corpus \
  --cases-dir benchmarks/results/accuracy/20261221-multirepo \
  --scip-manifest benchmarks/results/scip-oracle/devcouncil-combined.json \
  --devcouncil-scip-index /tmp/devcouncil-py.scip \
  --repeats 3 \
  --out /tmp/hybrid-enrich-repro
```
