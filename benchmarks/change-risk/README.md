# Per-Repo Change-Risk Scorer Offline Benchmark Harness

> **Status: Archived (`drop`).** The `change-risk-scoring` study
> (`DEVMAP_EXP_CHANGE_RISK`, registered in `docs/research/ledger.json`) was
> refuted and retired to `drop` (see `docs/research/change-risk-scoring.md`).
> The runtime GBDT sidecar scorer has been removed from `devmap-query`; these
> scripts remain archived as a reproducible offline record of the study.

Reproducible, 100% offline-during-measurement training and rolling temporal
evaluation harness for the `change-risk-scoring` research study
(`DEVMAP_EXP_CHANGE_RISK`, registered in `docs/research/ledger.json`).

## Guardrails

- **Pinned external corpus (`benchmarks/accuracy/corpus.json`)**:
  - `BurntSushi/ripgrep` (Rust)
  - `uber-go/zap` (Go)
  - `colinhacks/zod` (TypeScript)
- **Owner repositories excluded**: `GitPulse`, `DevCouncil`, `Manvi`, and
  `Portfolio-VBCR` are rejected by `validate_non_owner_repo`.
- **Clean, offline execution**: Every git subprocess runs with
  `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_GLOBAL=/dev/null`, `CARGO_NET_OFFLINE=true`,
  `GOPROXY=off`, and `NO_PROXY=*` against a clean detached checkout at the
  pinned commit.
- **Bounded history & blame**: Mirrors `rust/dc-regress/src/{history.rs,blame.rs,change.rs}`
  (`COMMIT_CAP = 2_000`, `BLAME_DEADLINE = 20s`, `BLAME_OUTPUT_CAP = 32 MiB`,
  refusing merge commits with `> 1` parent).
- **Strict temporal leakage prevention**: Training commits are labeled defective
  only if their fixing or reverting commit occurred strictly before the fold's
  split timestamp (`first_fix_timestamp < split_timestamp`).

## Running

```bash
# 1. Clone pinned external repositories once (full clones for offline execution)
mkdir -p /tmp/change-risk-corpus
git clone https://github.com/BurntSushi/ripgrep.git /tmp/change-risk-corpus/ripgrep
git clone https://github.com/uber-go/zap.git /tmp/change-risk-corpus/zap
git clone https://github.com/colinhacks/zod.git /tmp/change-risk-corpus/zod

# 2. Run offline temporal evaluation & paired bootstrap (2,000 resamples, fixed seed)
python3 benchmarks/change-risk/run_benchmark.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/change-risk-corpus \
  --out /tmp/change-risk-results

# 3. Run unit tests
python3 -m unittest benchmarks/change-risk/test_change_risk.py -v
```
