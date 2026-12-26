# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261225-peer-impact)

## 1. Executive Verdicts

- **Blast-radius suite (80 breaking PRs across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 51.3% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 82.5% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Regression-suspects suite (40 `git bisect`-verified regressions across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap suspects Hit@5 (72.5%) did not beat git blame recency Hit@5 (90.0%)

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

The truth is every other source file whose edited lines in the same commit mention the changed name. It is selected by name, so it favours `rg`, can include another definition of that name, and misses affected files the commit did not edit. Read precision as a lower bound.

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` (qualified-first) | 80 | 17.1% | 51.3% | 25.6% | 58.6% | 82.5% (66) | — | — | — | 0.052 | 0.037 / 0.021 / 0.213 |
| `devmap impact` (`--budget 100000`, as peers are asked) | 80 | 11.3% | 52.7% | 18.7% | 59.5% | 82.5% (66) | — | — | — | 0.052 | 0.036 / 0.019 / 0.212 |
| `devmap impact` (legacy bare-first) | 80 | 17.1% | 51.3% | 25.6% | 58.6% | 81.2% (65) | — | — | — | 0.064 | 0.037 / 0.034 / 0.191 |
| `devmap impact` (+ `unresolved_namesakes`) | 80 | 16.5% | 56.1% | 25.5% | 63.1% | — | — | — | — | 0.052 | 0.037 / 0.021 / 0.213 |
| `devmap blast` (`--since parent`) | 80 | 2.5% | 48.6% | 4.8% | 55.5% | 92.5% (74) | 100.0% (80) | 1.2% (1) | 82.5% (66) | 0.146 | 0.083 / 0.089 / 0.345 |
| `devmap blast` (`--at def_file:line`) | 80 | 4.8% | 50.7% | 8.7% | 55.2% | 77.5% (62) | 86.2% (69) | 0.0% (0) | 8.8% (7) | 0.103 | 0.059 / 0.036 / 0.245 |
| `rg` (literal) | 80 | 15.1% | 82.4% | 25.5% | 84.4% | — | — | — | — | 0.008 | 0.006 / 0.003 / 0.036 |
| LSP (`references`) | not run | — | — | — | — | — | — | — | — | — | — |
| codebase-memory-mcp (`codebase-memory-mcp`) | 80 | 14.0% | 54.7% | 22.3% | 59.8% | — | — | — | — | 0.787 | 0.681 / 0.723 / 3.395 |
| CodeGraph (`codegraph`) | 80 | 8.0% | 54.7% | 14.0% | 63.5% | — | — | — | — | 0.186 | 0.150 / 0.036 / 0.374 |
| GitNexus (`gitnexus`) | 80 | 7.5% | 39.2% | 12.5% | 39.5% | — | — | — | — | 0.650 | 0.440 / 0.229 / 4.524 |
| Gortex (`gortex`) | 80 | 25.1% | 29.7% | 27.2% | 36.2% | — | — | — | — | 0.283 | 0.164 / 0.180 / 1.822 |
| Graphify (`graphify`) | 80 | 8.0% | 33.8% | 12.9% | 39.1% | — | — | — | — | 0.508 | 0.290 / 0.263 / 1.502 |
| Semgrep (`semgrep`) | 80 | 31.8% | 27.7% | 29.6% | 34.0% | — | — | — | — | 2.463 | 1.868 / 0.603 / 7.739 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 10 | 41.2% / 41.2% / 41.2% | 47.1% / 100.0% / 100.0% | 52.9% / 80.0% | 64.7% / 11.6% | not run |
| `uber-go/zap` (go) | 10 | 81.2% / 81.2% / 81.2% | 50.0% / 100.0% / 50.0% | 87.5% / 50.0% | 87.5% / 37.8% | not run |
| `colinhacks/zod` (typescript) | 10 | 36.4% / 36.4% / 42.4% | 36.4% / 100.0% / 100.0% | 12.1% / 100.0% | 78.8% / 10.3% | not run |
| `pallets/click` (python) | 10 | 38.5% / 38.5% / 46.2% | 46.2% / 100.0% / 90.0% | 53.8% / 90.0% | 84.6% / 12.4% | not run |
| `apple/swift-argument-parser` (swift) | 10 | 60.0% / 60.0% / 73.3% | 80.0% / 100.0% / 80.0% | 66.7% / 70.0% | 93.3% / 66.7% | not run |
| `square/kotlinpoet` (kotlin) | 10 | 44.4% / 44.4% / 50.0% | 50.0% / 100.0% / 100.0% | 55.6% / 100.0% | 83.3% / 10.7% | not run |
| `lz4/lz4` (c) | 10 | 80.0% / 80.0% / 80.0% | 46.7% / 100.0% / 100.0% | 33.3% / 100.0% | 73.3% / 25.6% | not run |
| `google/gson` (java) | 10 | 47.6% / 47.6% / 52.4% | 47.6% / 100.0% / 40.0% | 76.2% / 100.0% | 95.2% / 15.3% | not run |

### Peer Adapter Blast-Radius Breakdown

| Repo (Language) | codebase-memory-mcp (`codebase-memory-mcp`) Recall / Prec (ok%) | CodeGraph (`codegraph`) Recall / Prec (ok%) | GitNexus (`gitnexus`) Recall / Prec (ok%) | Gortex (`gortex`) Recall / Prec (ok%) | Graphify (`graphify`) Recall / Prec (ok%) | Semgrep (`semgrep`) Recall / Prec (ok%) |
|---|---|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 47.1% / 18.2% (100%) | 47.1% / 40.0% (100%) | 35.3% / 50.0% (100%) | 35.3% / 42.9% (100%) | 11.8% / 66.7% (100%) | 35.3% / 25.0% (100%) |
| `uber-go/zap` (go) | 75.0% / 34.3% (100%) | 87.5% / 22.2% (100%) | 62.5% / 14.7% (100%) | 75.0% / 17.6% (100%) | 75.0% / 48.0% (100%) | 12.5% / 33.3% (100%) |
| `colinhacks/zod` (typescript) | 33.3% / 11.6% (100%) | 36.4% / 2.8% (100%) | 24.2% / 2.4% (100%) | 15.2% / 38.5% (100%) | 18.2% / 4.4% (100%) | 15.2% / 26.3% (100%) |
| `pallets/click` (python) | 38.5% / 6.3% (100%) | 61.5% / 4.8% (100%) | 53.8% / 3.7% (100%) | 23.1% / 8.6% (100%) | 53.8% / 3.2% (90%) | 30.8% / 19.1% (100%) |
| `apple/swift-argument-parser` (swift) | 53.3% / 61.5% (90%) | 80.0% / 37.5% (100%) | 6.7% / 50.0% (100%) | 33.3% / 62.5% (100%) | 13.3% / 66.7% (100%) | 80.0% / 85.7% (100%) |
| `square/kotlinpoet` (kotlin) | 55.6% / 10.4% (90%) | 22.2% / 4.5% (90%) | 27.8% / 13.5% (90%) | 16.7% / 13.0% (90%) | 0.0% / 0.0% (80%) | 0.0% / 0.0% (100%) |
| `lz4/lz4` (c) | 73.3% / 10.8% (100%) | 73.3% / 10.8% (100%) | 60.0% / 9.3% (100%) | 20.0% / 75.0% (100%) | 73.3% / 11.1% (100%) | 33.3% / 22.7% (100%) |
| `google/gson` (java) | 76.2% / 14.0% (100%) | 57.1% / 10.6% (100%) | 57.1% / 30.0% (100%) | 33.3% / 70.0% (100%) | 47.6% / 7.6% (90%) | 33.3% / 30.4% (100%) |

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 40 | 52.5% (21/40) | 72.5% (29/40) | 0.606 | 0.0% (0) | 82.5% (33) | 0.226 | 0.079 / 0.321 / 1.753 |
| `git blame` recency (symptom file) | 40 | 50.0% (20/40) | 90.0% (36/40) | 0.660 | 0.0% (0) | 0.0% (0) | 0.025 | 0.007 / 0.035 / 0.235 |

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

- **Run timestamp (UTC):** `2026-12-25T11:41:02Z`
- **Repeats:** `3` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[1.74, 8.38]`
- **Owner repositories excluded:** `devcouncil, gitpulse, manvi, portfolio-vbcr`

### Repeat Spread (min / median / max / p90)

| Suite / Metric | Min | Median | Max | p90 |
|---|---:|---:|---:|---:|
| `devmap impact` Micro Precision | 17.1% | 17.1% | 17.1% | 17.1% |
| `devmap impact` Micro Recall | 51.3% | 51.3% | 51.3% | 51.3% |
| `devmap impact` Macro Precision | 34.1% | 34.1% | 34.1% | 34.1% |
| `devmap impact` Macro Recall | 58.6% | 58.6% | 58.6% | 58.6% |
| `devmap impact` Wall (s) | 0.0369 | 0.0517 | 0.2132 | 0.0957 |
| `devmap blast` Micro Precision | 2.5% | 2.5% | 2.5% | 2.5% |
| `devmap blast` Micro Recall | 48.6% | 48.6% | 48.6% | 48.6% |
| `devmap blast` Macro Precision | 13.1% | 13.1% | 13.1% | 13.1% |
| `devmap blast` Macro Recall | 55.5% | 55.5% | 55.5% | 55.5% |
| `devmap blast` Wall (s) | 0.0828 | 0.1464 | 0.3454 | 0.2553 |
| `devmap suspects` Hit@5 | 72.5% | 72.5% | 72.5% | 72.5% |
| `devmap suspects` Wall (s) | 0.0787 | 0.2260 | 1.7529 | 0.9247 |
| `git blame` Hit@5 | 90.0% | 90.0% | 90.0% | 90.0% |
| `git blame` Wall (s) | 0.0074 | 0.0251 | 0.2351 | 0.1479 |

### Per-Repository Repeat Spread (min / median / max / p90)

| Repo (Language) | `devmap impact` Micro Precision | `devmap impact` Micro Recall | `devmap impact` Macro Precision | `devmap impact` Macro Recall | `devmap suspects` Hit@5 |
|---|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 28.0% / 28.0% / 28.0% / 28.0% | 41.2% / 41.2% / 41.2% / 41.2% | 30.1% / 30.1% / 30.1% / 30.1% | 60.0% / 60.0% / 60.0% / 60.0% | 60.0% / 60.0% / 60.0% / 60.0% |
| `uber-go/zap` (go) | 18.3% / 18.3% / 18.3% / 18.3% | 81.2% / 81.2% / 81.2% / 81.2% | 53.1% / 53.1% / 53.1% / 53.1% | 80.0% / 80.0% / 80.0% / 80.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `colinhacks/zod` (typescript) | 8.1% / 8.1% / 8.1% / 8.1% | 36.4% / 36.4% / 36.4% / 36.4% | 17.9% / 17.9% / 17.9% / 17.9% | 54.0% / 54.0% / 54.0% / 54.0% | 60.0% / 60.0% / 60.0% / 60.0% |
| `pallets/click` (python) | 10.9% / 10.9% / 10.9% / 10.9% | 38.5% / 38.5% / 38.5% / 38.5% | 18.4% / 18.4% / 18.4% / 18.4% | 45.0% / 45.0% / 45.0% / 45.0% | 80.0% / 80.0% / 80.0% / 80.0% |
| `apple/swift-argument-parser` (swift) | 36.0% / 36.0% / 36.0% / 36.0% | 60.0% / 60.0% / 60.0% / 60.0% | 42.5% / 42.5% / 42.5% / 42.5% | 65.0% / 65.0% / 65.0% / 65.0% | 100.0% / 100.0% / 100.0% / 100.0% |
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
| `codebase-memory-mcp` | `/opt/peers/cbm/codebase-memory-mcp` | `5de0b8c9dcf511fe1960c5f42f1b06f3bb9426a3a1beb5e7b3c7bb12567b090e` |
| `codegraph` | `/opt/peers/npm/codegraph/node_modules/@colbymchenry/codegraph/npm-shim.js` | `e888db479d999529005bfeea18b9a631f720b528624c6fa7ae735001f956392d` |
| `devmap` | `/workspace/DevCouncil/rust/target/release/devmap` | `03c91fb3eca5093a3df4b75d33867156a15a6cb645869f0bb15dfdedcd134e2e` |
| `gitnexus` | `/opt/peers/npm/gitnexus/node_modules/gitnexus/dist/cli/index.js` | `e2c96d62b26a1898e536457377f7b73c539b080c7e8c316869ffc6a790003eb4` |
| `gortex` | `/opt/peers/gortex/gortex` | `61aeb0a7a50b86208b00512b93642ad7e9bc0f3ed7a0e1c17429606271a6e75a` |
| `graphify` | `/opt/peers/venv/graphify/bin/graphify` | `21cab7eba3cabd89d33e04495b6a9e67b8b168f24cddee95ada3d2c8e2340d52` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |
| `semgrep` | `/opt/peers/venv/semgrep/bin/semgrep` | `b661e97994bbc1f937931c5bc7814ae7fb89695977b8e86fea971c08d9afad98` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261225-peer-impact \
  --repeats 3 \
  --skip-lsp \
  --out /tmp/accuracy-repro
```
