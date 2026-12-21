# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261221-multirepo)

## 1. Executive Verdicts

- **Blast-radius suite (80 breaking PRs across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 43.2% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 82.5% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Regression-suspects suite (40 `git bisect`-verified regressions across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap suspects Hit@5 (72.5%) did not beat git blame recency Hit@5 (90.0%)

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` (qualified-first) | 80 | 17.2% | 43.2% | 24.6% | 51.9% | 82.5% (66) | — | — | — | 0.235 | 0.105 / 0.119 / 0.677 |
| `devmap impact` (legacy bare-first) | 80 | 17.2% | 43.2% | 24.6% | 51.9% | 81.2% (65) | — | — | — | 0.267 | 0.096 / 0.130 / 0.702 |
| `devmap impact` (+ `unresolved_namesakes`) | 80 | 17.3% | 50.7% | 25.8% | 59.4% | — | — | — | — | 0.235 | 0.105 / 0.119 / 0.677 |
| `devmap blast` (`--since parent`) | 80 | 2.6% | 48.6% | 4.9% | 55.5% | 92.5% (74) | 100.0% (80) | 1.2% (1) | 82.5% (66) | 0.629 | 0.281 / 0.355 / 2.520 |
| `devmap blast` (`--at def_file:line`) | 80 | 4.6% | 48.0% | 8.5% | 53.3% | 77.5% (62) | 86.2% (69) | 0.0% (0) | 8.8% (7) | 0.420 | 0.167 / 0.220 / 1.270 |
| `rg` (literal) | 80 | 15.1% | 82.4% | 25.5% | 84.4% | — | — | — | — | 0.044 | 0.013 / 0.022 / 0.166 |
| LSP (`references`) | 80 | 50.0% | 2.0% | 3.9% | 3.1% | — | — | — | — | 5.204 | 0.365 / 5.987 / 10.030 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 10 | 41.2% / 41.2% / 41.2% | 47.1% / 100.0% / 100.0% | 52.9% / 80.0% | 64.7% / 11.6% | 0.0% / 0.0% (0%) |
| `uber-go/zap` (go) | 10 | 81.2% / 81.2% / 81.2% | 50.0% / 100.0% / 50.0% | 87.5% / 50.0% | 87.5% / 37.8% | 6.2% / 50.0% (30%) |
| `colinhacks/zod` (typescript) | 10 | 18.2% / 18.2% / 21.2% | 36.4% / 100.0% / 100.0% | 12.1% / 100.0% | 78.8% / 10.3% | 0.0% / 0.0% (100%) |
| `pallets/click` (python) | 10 | 30.8% / 30.8% / 46.2% | 46.2% / 100.0% / 90.0% | 53.8% / 90.0% | 84.6% / 12.4% | 15.4% / 50.0% (50%) |
| `apple/swift-argument-parser` (swift) | 10 | 26.7% / 26.7% / 66.7% | 80.0% / 100.0% / 80.0% | 40.0% / 70.0% | 93.3% / 66.7% | 0.0% / 0.0% (40%) |
| `square/kotlinpoet` (kotlin) | 10 | 44.4% / 44.4% / 50.0% | 50.0% / 100.0% / 100.0% | 55.6% / 100.0% | 83.3% / 10.7% | 0.0% / 0.0% (0%) |
| `lz4/lz4` (c) | 10 | 80.0% / 80.0% / 80.0% | 46.7% / 100.0% / 100.0% | 33.3% / 100.0% | 73.3% / 25.6% | 0.0% / 0.0% (100%) |
| `google/gson` (java) | 10 | 47.6% / 47.6% / 52.4% | 47.6% / 100.0% / 40.0% | 76.2% / 100.0% | 95.2% / 15.3% | 0.0% / 0.0% (0%) |

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 40 | 52.5% (21/40) | 72.5% (29/40) | 0.606 | 0.0% (0) | 82.5% (33) | 0.751 | 0.182 / 1.105 / 5.497 |
| `git blame` recency (symptom file) | 40 | 50.0% (20/40) | 90.0% (36/40) | 0.660 | 0.0% (0) | 0.0% (0) | 0.084 | 0.021 / 0.110 / 1.345 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 5 | 60.0% / 60.0% / 0.600 (0.0%) | 100.0% / 100.0% / 1.000 |
| `uber-go/zap` (go) | 5 | 80.0% / 100.0% / 0.867 (0.0%) | 80.0% / 100.0% / 0.867 |
| `colinhacks/zod` (typescript) | 5 | 60.0% / 60.0% / 0.600 (0.0%) | 40.0% / 80.0% / 0.542 |
| `pallets/click` (python) | 5 | 60.0% / 80.0% / 0.667 (0.0%) | 20.0% / 100.0% / 0.450 |
| `apple/swift-argument-parser` (swift) | 5 | 40.0% / 100.0% / 0.667 (0.0%) | 40.0% / 80.0% / 0.551 |
| `square/kotlinpoet` (kotlin) | 5 | 20.0% / 40.0% / 0.300 (0.0%) | 40.0% / 100.0% / 0.700 |
| `lz4/lz4` (c) | 5 | 40.0% / 60.0% / 0.500 (0.0%) | 20.0% / 60.0% / 0.456 |
| `google/gson` (java) | 5 | 60.0% / 80.0% / 0.650 (0.0%) | 60.0% / 100.0% / 0.717 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2026-12-21T15:20:55Z`
- **Repeats:** `3` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[1.04, 18.67]`
- **Owner repositories excluded:** `devcouncil, gitpulse, manvi, portfolio-vbcr`

### Repeat Spread (min / median / max / p90)

| Suite / Metric | Min | Median | Max | p90 |
|---|---:|---:|---:|---:|
| `devmap impact` Micro Precision | 17.2% | 17.2% | 17.2% | 17.2% |
| `devmap impact` Micro Recall | 43.2% | 43.2% | 43.2% | 43.2% |
| `devmap impact` Macro Precision | 31.1% | 31.1% | 31.1% | 31.1% |
| `devmap impact` Macro Recall | 51.9% | 51.9% | 51.9% | 51.9% |
| `devmap impact` Wall (s) | 0.1051 | 0.2355 | 0.6769 | 0.3799 |
| `devmap blast` Micro Precision | 2.6% | 2.6% | 2.6% | 2.6% |
| `devmap blast` Micro Recall | 48.6% | 48.6% | 48.6% | 48.6% |
| `devmap blast` Macro Precision | 13.6% | 13.6% | 13.6% | 13.6% |
| `devmap blast` Macro Recall | 55.5% | 55.5% | 55.5% | 55.5% |
| `devmap blast` Wall (s) | 0.2806 | 0.6293 | 2.5201 | 1.2351 |
| `devmap suspects` Hit@5 | 72.5% | 72.5% | 72.5% | 72.5% |
| `devmap suspects` Wall (s) | 0.1816 | 0.7507 | 5.4966 | 3.1942 |
| `git blame` Hit@5 | 90.0% | 90.0% | 90.0% | 90.0% |
| `git blame` Wall (s) | 0.0205 | 0.0840 | 1.3448 | 0.6554 |

### Per-Repository Repeat Spread (min / median / max / p90)

| Repo (Language) | `devmap impact` Micro Precision | `devmap impact` Micro Recall | `devmap impact` Macro Precision | `devmap impact` Macro Recall | `devmap suspects` Hit@5 |
|---|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 28.0% / 28.0% / 28.0% / 28.0% | 41.2% / 41.2% / 41.2% / 41.2% | 30.1% / 30.1% / 30.1% / 30.1% | 60.0% / 60.0% / 60.0% / 60.0% | 60.0% / 60.0% / 60.0% / 60.0% |
| `uber-go/zap` (go) | 18.3% / 18.3% / 18.3% / 18.3% | 81.2% / 81.2% / 81.2% / 81.2% | 53.1% / 53.1% / 53.1% / 53.1% | 80.0% / 80.0% / 80.0% / 80.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `colinhacks/zod` (typescript) | 6.2% / 6.2% / 6.2% / 6.2% | 18.2% / 18.2% / 18.2% / 18.2% | 11.4% / 11.4% / 11.4% / 11.4% | 30.0% / 30.0% / 30.0% / 30.0% | 60.0% / 60.0% / 60.0% / 60.0% |
| `pallets/click` (python) | 8.9% / 8.9% / 8.9% / 8.9% | 30.8% / 30.8% / 30.8% / 30.8% | 8.4% / 8.4% / 8.4% / 8.4% | 40.0% / 40.0% / 40.0% / 40.0% | 80.0% / 80.0% / 80.0% / 80.0% |
| `apple/swift-argument-parser` (swift) | 66.7% / 66.7% / 66.7% / 66.7% | 26.7% / 26.7% / 26.7% / 26.7% | 35.0% / 35.0% / 35.0% / 35.0% | 40.0% / 40.0% / 40.0% / 40.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `square/kotlinpoet` (kotlin) | 47.1% / 47.1% / 47.1% / 47.1% | 44.4% / 44.4% / 44.4% / 44.4% | 25.0% / 25.0% / 25.0% / 25.0% | 30.0% / 30.0% / 30.0% / 30.0% | 40.0% / 40.0% / 40.0% / 40.0% |
| `lz4/lz4` (c) | 15.6% / 15.6% / 15.6% / 15.6% | 80.0% / 80.0% / 80.0% / 80.0% | 40.1% / 40.1% / 40.1% / 40.1% | 86.7% / 86.7% / 86.7% / 86.7% | 60.0% / 60.0% / 60.0% / 60.0% |
| `google/gson` (java) | 28.6% / 28.6% / 28.6% / 28.6% | 47.6% / 47.6% / 47.6% / 47.6% | 45.4% / 45.4% / 45.4% / 45.4% | 48.3% / 48.3% / 48.3% / 48.3% | 80.0% / 80.0% / 80.0% / 80.0% |

### Pinned External Corpus

| Repository | Language | Pinned Commit | LSP Server |
|---|---|---|---|
| `BurntSushi/ripgrep` | rust | `3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f` | `rust-analyzer` |
| `uber-go/zap` | go | `4892335e05f14bce8a98a69a577fcf3844a42623` | `gopls` |
| `colinhacks/zod` | typescript | `3202cedf255f9cb1df1b790ae481b8aa04009813` | `typescript-language-server` |
| `pallets/click` | python | `656c391b60c93f2cb052967f7e9c66a8d678900d` | `pyright-langserver` |
| `apple/swift-argument-parser` | swift | `56a2bc5f22e05cce8d3dfddda6112bd7aca01141` | `sourcekit-lsp` |
| `square/kotlinpoet` | kotlin | `8edf5f0450fdd20985521ae9870e43f5deb5d468` | `kotlin-language-server` |
| `lz4/lz4` | c | `dbf3c319f9f8afafc1ce69c56ba5f5040aef04d4` | `clangd` |
| `google/gson` | java | `e44a74aa314719656369f5f6773fe0d358f8a8cd` | `jdtls` |

### Binary Digests (SHA-256)

| Tool | Path | SHA-256 |
|---|---|---|
| `clangd` | `/tmp/lsp-tools/bin/clangd` | `553224114539729bc00ed96ac6c16df6015c40265658610624da74da930f3894` |
| `devmap` | `/app/DevCouncil/rust/target/release/devmap` | `a9659e7324f0be3276c42f6e7f1221c05bb11ca1eb4bf3ecca184319c511772e` |
| `gopls` | `/tmp/lsp-tools/bin/gopls` | `7daacd1b370ae816c613c0f579c5ebf1bcecddc0a96584d824d9e03c138674a1` |
| `jdtls` | `/tmp/lsp-tools/bin/jdtls` | `ed0980ea2da080b79566b24b67f94f510d5001eeb401c7ed316748c0b03fbfee` |
| `kotlin-language-server` | `/tmp/lsp-tools/bin/kotlin-language-server` | `29543a848c2027b7058acc20f7fa6c8f53e8bd2aba49856eb7cd17608f7427cc` |
| `pyright-langserver` | `/tmp/lsp-tools/node_modules/.bin/pyright-langserver` | `f200762078eb9880faf421a5b30f9ef3055b1d85c6f10780d75db4da8d8499f1` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |
| `rust-analyzer` | `/opt/cargo/bin/rust-analyzer` | `b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55` |
| `sourcekit-lsp` | `/tmp/lsp-tools/bin/sourcekit-lsp` | `8edb1602958a01f2a130fec7ccbb9b9689ccbffc8b7b417fbb464755fef8a0e4` |
| `typescript-language-server` | `/tmp/lsp-tools/node_modules/.bin/typescript-language-server` | `4fa973334a19e60d5447d1761cd0e55edb7f400194f424afe30a6934752dbc34` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261221-multirepo \
  --repeats 3 \
  --out /tmp/accuracy-repro
```
