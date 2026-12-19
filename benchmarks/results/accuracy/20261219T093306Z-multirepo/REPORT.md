# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261219T093306Z-multirepo)

## 1. Executive Verdicts

- **Blast-radius suite (16 breaking PRs across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 32.6% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 81.2% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Regression-suspects suite (8 `git bisect`-verified regressions across 8 external repos):** **REFUTED**
  - Refutation trigger: devmap suspects Hit@5 (75.0%) did not beat git blame recency Hit@5 (87.5%)

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` (qualified-first) | 16 | 26.4% | 32.6% | 29.2% | 41.7% | 81.2% (13) | — | — | — | 0.257 |
| `devmap impact` (legacy bare-first) | 16 | 26.4% | 32.6% | 29.2% | 41.7% | 75.0% (12) | — | — | — | 0.280 |
| `devmap impact` (+ `unresolved_namesakes`) | 16 | 25.4% | 39.5% | 30.9% | 52.6% | — | — | — | — | 0.257 |
| `devmap blast` (`--since parent`) | 16 | 3.4% | 53.5% | 6.3% | 59.5% | 93.8% (15) | 100.0% (16) | 0.0% (0) | 81.2% (13) | 0.745 |
| `devmap blast` (`--at def_file:line`) | 16 | 3.8% | 30.2% | 6.8% | 41.7% | 62.5% (10) | 81.2% (13) | 0.0% (0) | 18.8% (3) | 0.402 |
| `rg` (literal) | 16 | 25.9% | 67.4% | 37.4% | 67.0% | — | — | — | — | 0.043 |
| LSP (`references`) | 16 | 0.0% | 0.0% | 0.0% | 0.0% | — | — | — | — | 0.000 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 2 | 33.3% / 33.3% / 33.3% | 66.7% / 100.0% / 100.0% | 0.0% / 100.0% | 33.3% / 14.3% | 0.0% / 0.0% (0%) |
| `uber-go/zap` (go) | 2 | 75.0% / 75.0% / 75.0% | 0.0% / 100.0% / 50.0% | 75.0% / 0.0% | 75.0% / 100.0% | 0.0% / 0.0% (0%) |
| `colinhacks/zod` (typescript) | 2 | 0.0% / 0.0% / 0.0% | 33.3% / 100.0% / 100.0% | 0.0% / 100.0% | 73.3% / 21.6% | 0.0% / 0.0% (0%) |
| `pallets/click` (python) | 2 | 33.3% / 33.3% / 33.3% | 66.7% / 100.0% / 50.0% | 66.7% / 100.0% | 100.0% / 50.0% | 0.0% / 0.0% (0%) |
| `apple/swift-argument-parser` (swift) | 2 | 0.0% / 0.0% / 66.7% | 100.0% / 100.0% / 100.0% | 33.3% / 50.0% | 100.0% / 75.0% | 0.0% / 0.0% (0%) |
| `square/kotlinpoet` (kotlin) | 2 | 20.0% / 20.0% / 40.0% | 100.0% / 100.0% / 100.0% | 20.0% / 100.0% | 40.0% / 22.2% | 0.0% / 0.0% (0%) |
| `lz4/lz4` (c) | 2 | 80.0% / 80.0% / 80.0% | 80.0% / 100.0% / 100.0% | 40.0% / 100.0% | 20.0% / 33.3% | 0.0% / 0.0% (0%) |
| `google/gson` (java) | 2 | 80.0% / 80.0% / 80.0% | 40.0% / 100.0% / 50.0% | 80.0% / 100.0% | 100.0% / 17.2% | 0.0% / 0.0% (0%) |

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 8 | 62.5% (5/8) | 75.0% (6/8) | 0.688 | 0.0% (0) | 75.0% (6) | 0.927 |
| `git blame` recency (symptom file) | 8 | 50.0% (4/8) | 87.5% (7/8) | 0.649 | 0.0% (0) | 0.0% (0) | 0.078 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 1 | 100.0% / 100.0% / 1.000 (0.0%) | 100.0% / 100.0% / 1.000 |
| `uber-go/zap` (go) | 1 | 100.0% / 100.0% / 1.000 (0.0%) | 100.0% / 100.0% / 1.000 |
| `colinhacks/zod` (typescript) | 1 | 0.0% / 0.0% / 0.000 (0.0%) | 0.0% / 100.0% / 0.250 |
| `pallets/click` (python) | 1 | 100.0% / 100.0% / 1.000 (0.0%) | 100.0% / 100.0% / 1.000 |
| `apple/swift-argument-parser` (swift) | 1 | 100.0% / 100.0% / 1.000 (0.0%) | 100.0% / 100.0% / 1.000 |
| `square/kotlinpoet` (kotlin) | 1 | 100.0% / 100.0% / 1.000 (0.0%) | 0.0% / 100.0% / 0.500 |
| `lz4/lz4` (c) | 1 | 0.0% / 100.0% / 0.500 (0.0%) | 0.0% / 0.0% / 0.111 |
| `google/gson` (java) | 1 | 0.0% / 0.0% / 0.000 (0.0%) | 0.0% / 100.0% / 0.333 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2026-12-19T09:36:16Z`
- **Repeats:** `3` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[12.06, 17.04]`
- **Owner repositories excluded:** `devcouncil, gitpulse, manvi, portfolio-vbcr`

### Repeat Spread (min / median / max / p90)

| Suite / Metric | Min | Median | Max | p90 |
|---|---:|---:|---:|---:|
| `devmap impact` Micro Recall | 32.6% | 32.6% | 32.6% | 32.6% |
| `devmap impact` Wall (s) | 0.1319 | 0.2658 | 0.5662 | 0.3916 |
| `devmap suspects` Hit@5 | 75.0% | 75.0% | 75.0% | 75.0% |
| `devmap suspects` Wall (s) | 0.1934 | 0.8582 | 3.7799 | 2.8291 |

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
| `clangd` | `not installed` | `—` |
| `devmap` | `/app/DevCouncil/rust/target/release/devmap` | `7eefeb78d2ec462796d073eb21dfdb819df9d30d79f998cba2c3f03a5aa80dba` |
| `gopls` | `not installed` | `—` |
| `jdtls` | `not installed` | `—` |
| `kotlin-language-server` | `not installed` | `—` |
| `pyright-langserver` | `not installed` | `—` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |
| `rust-analyzer` | `/opt/cargo/bin/rust-analyzer` | `b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55` |
| `sourcekit-lsp` | `not installed` | `—` |
| `typescript-language-server` | `not installed` | `—` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261219T093306Z-multirepo \
  --repeats 3 \
  --out /tmp/accuracy-repro
```
