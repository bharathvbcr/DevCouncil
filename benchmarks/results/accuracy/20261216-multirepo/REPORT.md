# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report (20261216-multirepo)

## 1. Executive Verdicts

- **Blast-radius suite (113 breaking PRs across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap impact micro recall 33.2% < 80% threshold
  - Refutation trigger: devmap impact walk_incomplete rate 85.8% > 50% threshold
  - Refutation trigger: devmap blast complete:false rate 97.4% > 50% threshold
- **Regression-suspects suite (55 `git bisect`-verified regressions across 3 external repos):** **REFUTED**
  - Refutation trigger: devmap suspects Hit@5 (74.6%) did not beat git blame recency Hit@5 (81.8%)

## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `devmap impact` (qualified-first) | 113 | 19.0% | 33.2% | 24.2% | 41.9% | 85.8% (97) | — | — | — | 0.084 |
| `devmap impact` (legacy bare-first) | 113 | 19.0% | 33.2% | 24.2% | 41.9% | 85.8% (97) | — | — | — | 0.114 |
| `devmap impact` (+ `unresolved_namesakes`) | 113 | 19.3% | 45.9% | 27.1% | 54.3% | — | — | — | — | 0.084 |
| `devmap blast` (`--since parent`) | 113 | 11.8% | 45.4% | 18.7% | 54.7% | 92.0% (104) | 97.4% (110) | 2.6% (3) | 72.6% (82) | 0.205 |
| `devmap blast` (`--at def_file:line`) | 113 | 23.5% | 33.7% | 27.7% | 41.3% | 82.3% (93) | 84.1% (95) | 0.0% (0) | 1.8% (2) | 0.146 |
| `rg` (literal) | 113 | 17.3% | 84.9% | 28.8% | 86.0% | — | — | — | — | 0.015 |
| LSP (`references`) | 113 | 50.0% | 9.8% | 16.3% | 13.7% | — | — | — | — | 0.912 |

### Per-Repository Blast-Radius Breakdown

| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |
|---|---:|---|---|---|---|---|
| `BurntSushi/ripgrep` (rust) | 40 | 44.3% / 44.3% / 55.7% | 70.5% / 100.0% / 90.0% | 44.3% / 85.0% | 83.6% / 14.7% | 0.0% / 0.0% (0%) |
| `uber-go/zap` (go) | 33 | 55.4% / 55.4% / 76.8% | 44.6% / 90.9% / 36.4% | 62.5% / 66.7% | 94.6% / 35.8% | 35.7% / 50.0% (79%) |
| `colinhacks/zod` (typescript) | 40 | 11.4% / 11.4% / 19.3% | 28.4% / 100.0% / 85.0% | 8.0% / 97.5% | 79.5% / 13.8% | 0.0% / 0.0% (100%) |

### Before vs After Comparison (`20261214-multirepo` -> `20261216-multirepo` at HEAD)

| Metric | Overall (Before -> After) | `ripgrep` (Rust) | `zap` (Go) | `zod` (TypeScript) |
|---|---|---|---|---|
| `devmap impact` Micro Recall (legacy bare-first) | 32.7% -> 33.2% | 42.6% -> 44.3% | 55.4% -> 55.4% | 11.4% -> 11.4% |
| `devmap impact` Micro Recall (updated qualified-first) | 32.7% -> 33.2% | 42.6% -> 44.3% | 55.4% -> 55.4% | 11.4% -> 11.4% |
| `devmap impact` Micro Recall (+ `unresolved_namesakes`) | — -> 45.9% | — -> 55.7% | — -> 76.8% | — -> 19.3% |
| `devmap impact` `walk_incomplete` Rate | 87.6% -> 85.8% | 100.0% -> 100.0% | 75.8% -> 69.7% | 85.0% -> 85.0% |
| `devmap blast` (`--since parent`) `change_unattributed` | 86.7% -> 72.6% | 100.0% -> 90.0% | 69.7% -> 36.4% | 87.5% -> 85.0% |
| `devmap blast` (`--since parent`) `complete: false` | 100.0% -> 97.4% | 100.0% -> 100.0% | 100.0% -> 90.9% | 100.0% -> 100.0% |
| `devmap blast` (`--at def_file:line`) `change_unattributed` | — -> 1.8% | — -> 0.0% | — -> 0.0% | — -> 5.0% |
| `devmap blast` (`--at def_file:line`) `complete: false` | — -> 84.1% | — -> 85.0% | — -> 66.7% | — -> 97.5% |

See [`HANDOFF_YxlFkRVHH50.md`](./HANDOFF_YxlFkRVHH50.md) for the per-language breakdown of remaining unresolved call-site patterns at HEAD.

## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)

Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.

| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `devmap suspects` / `waylode_codeintel_suspects` | 55 | 69.1% (38/55) | 74.6% (41/55) | 0.715 | 16.4% (9) | 83.6% (46) | 0.335 |
| `git blame` recency (symptom file) | 55 | 40.0% (22/55) | 81.8% (45/55) | 0.566 | 0.0% (0) | 0.0% (0) | 0.031 |

### Per-Repository Suspects Breakdown

| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |
|---|---:|---|---|
| `BurntSushi/ripgrep` (rust) | 15 | 73.3% / 73.3% / 0.733 (26.7%) | 66.7% / 86.7% / 0.754 |
| `uber-go/zap` (go) | 20 | 60.0% / 70.0% / 0.642 (20.0%) | 35.0% / 95.0% / 0.576 |
| `colinhacks/zod` (typescript) | 20 | 75.0% / 80.0% / 0.775 (5.0%) | 25.0% / 65.0% / 0.415 |

## 4. Provenance & Reproducibility

- **Run timestamp (UTC):** `2026-12-17T00:32:00Z`
- **Repeats:** `1` (deterministic evaluation on clean frozen worktrees; offline env enforced)
- **Host 1m load range:** `[0.94, 7.58]`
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
| `devmap` | `/app/DevCouncil/rust/target/release/devmap` | `da8d44cf2b572b89bfcab069cae5e5647d6d35d3565fab189c4c28505d76208c` |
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
  --cases-dir benchmarks/results/accuracy/20261216-multirepo \
  --out /tmp/accuracy-repro
```
