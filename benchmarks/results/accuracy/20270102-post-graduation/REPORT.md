# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20270102-post-graduation)

## 1. Executive Verdicts

- **Blast-radius suite (80 breaking PRs across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 51.3% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 82.5% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Regression-suspects suite (40 `git bisect`-verified regressions across 8 external repos):** **PASSED**
  - Passed: `devmap suspects` beat `git blame` recency on Hit@5.

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

The truth is every other source file whose edited lines in the same commit mention the changed name. It is selected by name, so it favours `rg`, can include another definition of that name, and misses affected files the commit did not edit. Read precision as a lower bound.

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` (qualified-first) | 80 | 17.1% | 51.3% | 25.7% | 58.6% | 82.5% (66) | — | — | — | 0.061 | 0.041 / 0.026 / 0.248 |
| `devmap impact` (`--budget 100000`, as peers are asked) | 80 | 11.3% | 52.7% | 18.7% | 59.5% | 82.5% (66) | — | — | — | 0.059 | 0.041 / 0.025 / 0.198 |
| `devmap impact` (legacy bare-first) | 80 | 17.1% | 51.3% | 25.7% | 58.6% | 81.2% (65) | — | — | — | 0.069 | 0.043 / 0.028 / 0.178 |
| `devmap impact` (+ `unresolved_namesakes`) | 80 | 16.5% | 56.1% | 25.5% | 63.1% | — | — | — | — | 0.061 | 0.041 / 0.026 / 0.248 |
| `devmap blast` (`--since parent`) | 80 | 2.5% | 47.3% | 4.7% | 54.5% | 92.5% (74) | 100.0% (80) | 1.2% (1) | 82.5% (66) | 0.258 | 0.112 / 0.181 / 0.862 |
| `devmap blast` (`--at def_file:line`) | 80 | 4.8% | 50.7% | 8.7% | 55.2% | 77.5% (62) | 86.2% (69) | 0.0% (0) | 8.8% (7) | 0.144 | 0.075 / 0.059 / 0.393 |
| `rg` (literal) | 80 | 15.1% | 82.4% | 25.5% | 84.4% | — | — | — | — | 0.014 | 0.011 / 0.004 / 0.035 |
| LSP (`references`) | not run | — | — | — | — | — | — | — | — | — | — |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 10 | 41.2% / 41.2% / 41.2% | 47.1% / 100.0% / 100.0% | 52.9% / 80.0% | 64.7% / 11.6% | not run |
| `uber-go/zap` (go) | 10 | 81.2% / 81.2% / 81.2% | 50.0% / 100.0% / 50.0% | 87.5% / 50.0% | 87.5% / 37.8% | not run |
| `colinhacks/zod` (typescript) | 10 | 36.4% / 36.4% / 42.4% | 36.4% / 100.0% / 100.0% | 12.1% / 100.0% | 78.8% / 10.3% | not run |
| `pallets/click` (python) | 10 | 38.5% / 38.5% / 46.2% | 46.2% / 100.0% / 90.0% | 53.8% / 90.0% | 84.6% / 12.4% | not run |
| `apple/swift-argument-parser` (swift) | 10 | 60.0% / 60.0% / 73.3% | 80.0% / 100.0% / 80.0% | 66.7% / 70.0% | 93.3% / 66.7% | not run |
| `square/kotlinpoet` (kotlin) | 10 | 44.4% / 44.4% / 50.0% | 38.9% / 100.0% / 100.0% | 55.6% / 100.0% | 83.3% / 10.7% | not run |
| `lz4/lz4` (c) | 10 | 80.0% / 80.0% / 80.0% | 46.7% / 100.0% / 100.0% | 33.3% / 100.0% | 73.3% / 25.6% | not run |
| `google/gson` (java) | 10 | 47.6% / 47.6% / 52.4% | 47.6% / 100.0% / 40.0% | 76.2% / 100.0% | 95.2% / 15.3% | not run |

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) | Wall Spread (min / IQR / max) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 40 | 62.5% (25/40) | 95.0% (38/40) | 0.752 | 0.0% (0) | 82.5% (33) | 0.376 | 0.102 / 0.756 / 2.836 |
| `git blame` recency (symptom file) | 40 | 50.0% (20/40) | 90.0% (36/40) | 0.660 | 0.0% (0) | 0.0% (0) | 0.039 | 0.013 / 0.052 / 0.288 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 5 | 80.0% / 100.0% / 0.900 (0.0%) | 100.0% / 100.0% / 1.000 |
| `uber-go/zap` (go) | 5 | 80.0% / 100.0% / 0.867 (0.0%) | 80.0% / 100.0% / 0.867 |
| `colinhacks/zod` (typescript) | 5 | 80.0% / 80.0% / 0.800 (0.0%) | 40.0% / 80.0% / 0.542 |
| `pallets/click` (python) | 5 | 60.0% / 100.0% / 0.707 (0.0%) | 20.0% / 100.0% / 0.450 |
| `apple/swift-argument-parser` (swift) | 5 | 40.0% / 100.0% / 0.667 (0.0%) | 40.0% / 80.0% / 0.551 |
| `square/kotlinpoet` (kotlin) | 5 | 80.0% / 100.0% / 0.900 (0.0%) | 40.0% / 100.0% / 0.700 |
| `lz4/lz4` (c) | 5 | 20.0% / 80.0% / 0.479 (0.0%) | 20.0% / 60.0% / 0.456 |
| `google/gson` (java) | 5 | 60.0% / 100.0% / 0.700 (0.0%) | 60.0% / 100.0% / 0.717 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2027-01-02T03:14:38Z`
- **Repeats:** `3` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[3.08, 5.03]`
- **Owner repositories excluded:** `devcouncil, gitpulse, manvi, portfolio-vbcr`

### Repeat Spread (min / median / max / p90)

| Suite / Metric | Min | Median | Max | p90 |
|---|---:|---:|---:|---:|
| `devmap impact` Micro Precision | 17.1% | 17.1% | 17.1% | 17.1% |
| `devmap impact` Micro Recall | 51.3% | 51.3% | 51.3% | 51.3% |
| `devmap impact` Macro Precision | 34.1% | 34.1% | 34.1% | 34.1% |
| `devmap impact` Macro Recall | 58.6% | 58.6% | 58.6% | 58.6% |
| `devmap impact` Wall (s) | 0.0410 | 0.0613 | 0.2484 | 0.1044 |
| `devmap blast` Micro Precision | 2.5% | 2.5% | 2.5% | 2.5% |
| `devmap blast` Micro Recall | 47.3% | 47.3% | 47.3% | 47.3% |
| `devmap blast` Macro Precision | 13.1% | 13.1% | 13.1% | 13.1% |
| `devmap blast` Macro Recall | 54.5% | 54.5% | 54.5% | 54.5% |
| `devmap blast` Wall (s) | 0.1119 | 0.2577 | 0.8621 | 0.4485 |
| `devmap suspects` Hit@5 | 95.0% | 95.0% | 95.0% | 95.0% |
| `devmap suspects` Wall (s) | 0.1015 | 0.3764 | 2.8361 | 1.4505 |
| `git blame` Hit@5 | 90.0% | 90.0% | 90.0% | 90.0% |
| `git blame` Wall (s) | 0.0127 | 0.0391 | 0.2885 | 0.1920 |

### Per-Repository Repeat Spread (min / median / max / p90)

| Repo (Language) | `devmap impact` Micro Precision | `devmap impact` Micro Recall | `devmap impact` Macro Precision | `devmap impact` Macro Recall | `devmap suspects` Hit@5 |
|---|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 29.2% / 29.2% / 29.2% / 29.2% | 41.2% / 41.2% / 41.2% / 41.2% | 30.6% / 30.6% / 30.6% / 30.6% | 60.0% / 60.0% / 60.0% / 60.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `uber-go/zap` (go) | 18.3% / 18.3% / 18.3% / 18.3% | 81.2% / 81.2% / 81.2% / 81.2% | 53.1% / 53.1% / 53.1% / 53.1% | 80.0% / 80.0% / 80.0% / 80.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `colinhacks/zod` (typescript) | 8.1% / 8.1% / 8.1% / 8.1% | 36.4% / 36.4% / 36.4% / 36.4% | 17.9% / 17.9% / 17.9% / 17.9% | 54.0% / 54.0% / 54.0% / 54.0% | 80.0% / 80.0% / 80.0% / 80.0% |
| `pallets/click` (python) | 10.9% / 10.9% / 10.9% / 10.9% | 38.5% / 38.5% / 38.5% / 38.5% | 18.4% / 18.4% / 18.4% / 18.4% | 45.0% / 45.0% / 45.0% / 45.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `apple/swift-argument-parser` (swift) | 36.0% / 36.0% / 36.0% / 36.0% | 60.0% / 60.0% / 60.0% / 60.0% | 42.5% / 42.5% / 42.5% / 42.5% | 65.0% / 65.0% / 65.0% / 65.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `square/kotlinpoet` (kotlin) | 47.1% / 47.1% / 47.1% / 47.1% | 44.4% / 44.4% / 44.4% / 44.4% | 25.0% / 25.0% / 25.0% / 25.0% | 30.0% / 30.0% / 30.0% / 30.0% | 100.0% / 100.0% / 100.0% / 100.0% |
| `lz4/lz4` (c) | 15.6% / 15.6% / 15.6% / 15.6% | 80.0% / 80.0% / 80.0% / 80.0% | 40.1% / 40.1% / 40.1% / 40.1% | 86.7% / 86.7% / 86.7% / 86.7% | 80.0% / 80.0% / 80.0% / 80.0% |
| `google/gson` (java) | 28.6% / 28.6% / 28.6% / 28.6% | 47.6% / 47.6% / 47.6% / 47.6% | 45.4% / 45.4% / 45.4% / 45.4% | 48.3% / 48.3% / 48.3% / 48.3% | 100.0% / 100.0% / 100.0% / 100.0% |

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
| `devmap` | `/tmp/bench-bins/devmap-head` | `308d495f9fd74053df725c65dca1021776671abfd6c6b4977c517ae5de83dc96` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20270102-post-graduation \
  --repeats 3 \
  --skip-lsp \
  --out /tmp/accuracy-repro
```
