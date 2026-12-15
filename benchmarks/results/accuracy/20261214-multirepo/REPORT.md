# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261214-multirepo)

## 1. Executive Verdicts

- **Blast-radius suite (113 breaking PRs across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 32.7% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 87.6% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Regression-suspects suite (55 `git bisect`-verified regressions across 3 external repos):** **PASSED**
  - Passed: `devmap suspects` beat `git blame` recency on Hit@5.

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` | 113 | 18.8% | 32.7% | 23.9% | 41.0% | 87.6% (99) | — | — | — | 0.108 |
| `devmap blast` | 113 | 11.7% | 45.4% | 18.7% | 54.7% | 100.0% (113) | 100.0% (113) | 2.6% (3) | 86.7% (98) | 0.262 |
| `rg` (literal) | 113 | 17.3% | 84.9% | 28.8% | 86.0% | — | — | — | — | 0.015 |
| LSP (`references`) | 113 | 56.2% | 13.2% | 21.3% | 19.9% | — | — | — | — | 4.174 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` Recall / Prec | `devmap blast` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 40 | 42.6% / 38.2% | 70.5% / 100.0% | 83.6% / 14.7% | 11.5% / 87.5% (50%) |
| `uber-go/zap` (go) | 33 | 55.4% / 23.3% | 44.6% / 100.0% | 94.6% / 35.8% | 35.7% / 50.0% (79%) |
| `colinhacks/zod` (typescript) | 40 | 11.4% / 6.5% | 28.4% / 100.0% | 79.5% / 13.8% | 0.0% / 0.0% (100%) |

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 55 | 78.2% (43/55) | 85.5% (47/55) | 0.816 | 0.0% (0) | 85.5% (47) | 0.460 |
| `git blame` recency (symptom file) | 55 | 40.0% (22/55) | 81.8% (45/55) | 0.566 | 0.0% (0) | 0.0% (0) | 0.035 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 15 | 86.7% / 93.3% / 0.900 (0.0%) | 66.7% / 86.7% / 0.754 |
| `uber-go/zap` (go) | 20 | 70.0% / 80.0% / 0.744 (0.0%) | 35.0% / 95.0% / 0.576 |
| `colinhacks/zod` (typescript) | 20 | 80.0% / 85.0% / 0.825 (0.0%) | 25.0% / 65.0% / 0.415 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2026-12-14T17:52:45Z`
- **Repeats:** `1` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[1.49, 8.71]`
- **Owner repositories excluded:** `devcouncil, gitpulse, manvi, portfolio-vbcr`

### Pinned External Corpus

| Repository | Language | Pinned Commit | LSP Server |
|---|---|---|---|
| `BurntSushi/ripgrep` | rust | `3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f` | `rust-analyzer` |
| `uber-go/zap` | go | `4892335e05f14bce8a98a69a577fcf3844a42623` | `gopls` |
| `colinhacks/zod` | typescript | `3202cedf255f9cb1df1b790ae481b8aa04009813` | `typescript-language-server` |

### Binary Digests (SHA-256)

| Tool | Path | SHA-256 |
|---|---|---|
| `devmap` | `/app/DevCouncil/rust/target/release/devmap` | `ca3eb7ea20a6a341d987798db0873ac3546557f69a4510e0a4b12c5bb1fc66de` |
| `gopls` | `/tmp/lsp-tools/bin/gopls` | `b38892bc8829a5ec995a2881a5ca612a3d5c010ee6a2581a52eaa2b7576f3a07` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |
| `rust-analyzer` | `/opt/cargo/bin/rust-analyzer` | `b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55` |
| `typescript-language-server` | `/tmp/lsp-tools/node_modules/.bin/typescript-language-server` | `4fa973334a19e60d5447d1761cd0e55edb7f400194f424afe30a6934752dbc34` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261214-multirepo \
  --out /tmp/accuracy-repro
```
