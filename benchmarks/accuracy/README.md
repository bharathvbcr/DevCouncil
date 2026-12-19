# DevMap Blast-Radius & Regression-Suspects Accuracy Benchmark

A reproducible, offline-during-measurement accuracy benchmark evaluating DevMap (`devmap impact`, `devmap blast`, `devmap suspects` / `waylode_codeintel_suspects`) against strong baselines (`rg`, LSP `textDocument/references`, and `git blame` recency) across external, non-owner repositories covering all nine gated `RECALL_KEYS` language targets (Rust free/non-self, Go, TypeScript, Python, Swift, Kotlin, C, and Java).

## Corpus & Guardrails

- **Pinned external repositories** (`corpus.json`):
  - `BurntSushi/ripgrep` (Rust: `rust_free_self`, `rust_non_self`)
  - `uber-go/zap` (Go)
  - `colinhacks/zod` (TypeScript)
  - `pallets/click` (Python)
  - `apple/swift-argument-parser` (Swift)
  - `square/kotlinpoet` (Kotlin)
  - `lz4/lz4` (C)
  - `google/gson` (Java)
- **Owner repositories excluded:** `GitPulse`, `DevCouncil`, `Manvi`, `Portfolio-VBCR` are rejected by both `extract_cases.py` and `run_accuracy.py`.
- **Clean, frozen, offline measurement:** Every invocation runs against a clean detached git worktree (`git status --porcelain == ""`), a scratch SQLite store, and offline environment variables (`GIT_TERMINAL_PROMPT=0`, `GOPROXY=off`, `CARGO_NET_OFFLINE=true`, `NO_PROXY=*`).
- **Multi-repeat spread reporting:** `run_accuracy.py` defaults to `--repeats 3` and writes `min`, `median`, `max`, and `p90` spread metrics into a new additive result directory (refusing to overwrite frozen directories under `benchmarks/results/accuracy/`).
- **Refutation thresholds:**
  - **Blast radius:** Refuted if `devmap impact` recall < 80% OR `devmap impact` `walk_incomplete` rate > 50% OR `devmap blast` `complete: false` rate > 50%.
  - **Regression suspects:** Refuted if `devmap suspects` fails to beat `git blame` recency on Hit@5.

## Running

```bash
# 1. Build devmap release binary
cd rust && cargo build --release --locked -p devmap-cli --bin devmap

# 2. Clone pinned external repositories locally (full clones so measurement is 100% offline)
mkdir -p /tmp/accuracy-corpus
git clone https://github.com/BurntSushi/ripgrep.git /tmp/accuracy-corpus/ripgrep
git clone https://github.com/uber-go/zap.git /tmp/accuracy-corpus/zap
git clone https://github.com/colinhacks/zod.git /tmp/accuracy-corpus/zod

# 3. Reproduce a committed run using its pinned case manifests
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261214-multirepo \
  --out /tmp/accuracy-repro

# 4. Run unit tests
python3 -m unittest benchmarks/accuracy/test_accuracy.py -v
```
