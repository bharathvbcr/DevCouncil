# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261216-multirepo-lsp)

## 1. Executive Verdicts

- **Blast-radius suite (113 breaking PRs across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 33.2% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 85.8% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 100.0% > 50% threshold
- **Blast-radius suite with `--lsp` (113 breaking PRs across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap impact (--lsp) micro recall 35.1% < 80% threshold
  - Refutation trigger: devmap impact (--lsp) walk_incomplete rate 84.1% > 50% threshold
  - Refutation trigger: devmap blast (--lsp) complete:false rate 100.0% > 50% threshold
  - Delta vs syntax-only: `impact` recall `+1.9%`, `impact` `walk_incomplete` `-1.8%`, `blast` recall `+1.0%`, `blast` `complete:false` `+0.0%`.
- **Regression-suspects suite (55 `git bisect`-verified regressions across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap suspects Hit@5 (54.5%) did not beat git blame recency Hit@5 (81.8%)

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` | 113 | 19.0% | 33.2% | 24.2% | 41.9% | 85.8% (97) | — | — | — | 0.109 |
| `devmap blast` | 113 | 11.8% | 45.4% | 18.7% | 54.7% | 100.0% (113) | 100.0% (113) | 2.6% (3) | 86.7% (98) | 0.185 |
| `devmap impact` (`--lsp`) | 113 | 18.7% | 35.1% | 24.4% | 45.0% | 84.1% (95) | — | — | — | 0.109 |
| `devmap blast` (`--lsp`) | 113 | 11.9% | 46.3% | 18.9% | 55.8% | 100.0% (113) | 100.0% (113) | 2.6% (3) | 86.7% (98) | 0.181 |
| `rg` (literal) | 113 | 17.3% | 84.9% | 28.8% | 86.0% | — | — | — | — | 0.014 |
| LSP (`references`) | 113 | 57.9% | 16.1% | 25.2% | 23.7% | — | — | — | — | 4.210 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` Recall / Prec | `devmap blast` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 40 | 44.3% / 38.6% | 70.5% / 100.0% | 83.6% / 14.7% | 21.3% / 76.5% (88%) |
| `uber-go/zap` (go) | 33 | 55.4% / 23.3% | 44.6% / 100.0% | 94.6% / 35.8% | 35.7% / 50.0% (79%) |
| `colinhacks/zod` (typescript) | 40 | 11.4% / 6.5% | 28.4% / 100.0% | 79.5% / 13.8% | 0.0% / 0.0% (100%) |

### Hybrid `--lsp` Build Comparison (Deltas, Coverage & Reuse Cache)

| Repo (Language) | Cases | `impact --lsp` Recall / Prec (Δ Recall) | `blast --lsp` Recall / `complete:false` (Δ Recall) | Cold `lsp_ran` (did-not-run) | Warm `lsp_ran` (did-not-run) | Cold Edges Added (Total / Med) | Warm Reuse File Hits (Total / Med) |
|---|---:|---|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 40 | 50.8% / 32.3% (+6.6%) | 73.8% / 100.0% (+3.3%) | 92.5% (3) | 97.5% (1) | 83065 / 2486.0 | 469 / 9.0 |
| `uber-go/zap` (go) | 33 | 55.4% / 23.1% (+0.0%) | 44.6% / 100.0% (+0.0%) | 78.8% (7) | 78.8% (7) | 814 / 8.0 | 475 / 10.5 |
| `colinhacks/zod` (typescript) | 40 | 11.4% / 6.5% (+0.0%) | 28.4% / 100.0% (+0.0%) | 0.0% (40) | 0.0% (40) | — (did not run) | — (did not run) |

### Build Latency, Peak RSS & Server Accounting

| Build Mode | Cases | Median Build Wall (s) | Max Build Wall (s) | Median Peak RSS (MiB) | Max Peak RSS (MiB) | `lsp_ran` | `did_not_run` |
|---|---:|---:|---:|---:|---:|---:|---:|
| Syntax-only parent (`--full`) | 113 | 2.261 | 9.689 | 129.4 | 309.7 | — | — |
| Syntax-only commit (`--full`) | 113 | 2.071 | 8.679 | 130.2 | 309.4 | — | — |
| Hybrid `--lsp` parent (cold `--full --lsp`) | 113 | 11.170 | 91.977 | 280.9 | 864.7 | 55.8% (63) | 44.2% (50) |
| Hybrid `--lsp` commit (warm incremental `--lsp`) | 113 | 8.409 | 91.956 | 262.7 | 745.9 | 57.5% (65) | 42.5% (48) |

Did-not-run reasons:
- Cold parent `--lsp`: {"gopls: timed_out": 7, "rust-analyzer: timed_out": 2, "rust-analyzer: workspace_load_failed": 1, "typescript-language-server: protocol": 40}
- Warm commit `--lsp`: {"gopls: timed_out": 7, "rust-analyzer: timed_out": 1, "typescript-language-server: protocol": 40}

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 55 | 49.1% (27/55) | 54.5% (30/55) | 0.515 | 0.0% (0) | 90.9% (50) | 0.156 |
| `git blame` recency (symptom file) | 55 | 40.0% (22/55) | 81.8% (45/55) | 0.566 | 0.0% (0) | 0.0% (0) | 0.025 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 15 | 53.3% / 53.3% / 0.533 (0.0%) | 66.7% / 86.7% / 0.754 |
| `uber-go/zap` (go) | 20 | 55.0% / 65.0% / 0.592 (0.0%) | 35.0% / 95.0% / 0.576 |
| `colinhacks/zod` (typescript) | 20 | 40.0% / 45.0% / 0.425 (0.0%) | 25.0% / 65.0% / 0.415 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2026-12-16T23:54:28Z`
- **Repeats:** `1` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[1.11, 9.88]`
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
| `devmap` | `/app/DevCouncil/rust/target/release/devmap` | `bb50dc5415147e9f390606f2d826ee806cad614a3d3093e7361edae87019d821` |
| `gopls` | `/tmp/lsp-tools/bin/gopls` | `7daacd1b370ae816c613c0f579c5ebf1bcecddc0a96584d824d9e03c138674a1` |
| `rg` | `/usr/bin/rg` | `be2fbcdd985161603bfa268c7647eec670b9e94374f0e972da708d7de670a8fb` |
| `rust-analyzer` | `/opt/cargo/bin/rust-analyzer` | `b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55` |
| `typescript-language-server` | `/tmp/lsp-tools/node_modules/.bin/typescript-language-server` | `4fa973334a19e60d5447d1761cd0e55edb7f400194f424afe30a6934752dbc34` |

### Reproducing

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261216-multirepo-lsp \
  --out /tmp/accuracy-repro \
  --include-lsp-build
```
