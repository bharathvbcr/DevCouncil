# `prgate-eval` — Go PR Gate Evaluation Harness

Standalone, zero-external-dependency Go benchmark module that evaluates
`devcouncil pr-gate --mode enforce --format json` on a versioned corpus of
labeled real pull requests against two matched baselines:

1. **Standard CI static linters** (`ci_linter`): native formatting/syntax checks
   (`gofmt`, `node --check`, `python3 -m py_compile`) plus diff-level static rules.
2. **Vanilla LLM diff reviewer** (`vanilla_llm`): repeated `>= 3` times per corpus
   item under matched latency and cost budgets to report median, spread, and noise
   floor. Supports both live OpenAI-compatible/OpenRouter HTTP API mode
   (`-llm-mode api`, requires `OPENROUTER_API_KEY`) and offline deterministic-seed
   stochastic mode (`-llm-mode offline-stochastic`, clearly labeled in provenance).

## Corpus (`corpus.json`)

- **Schema:** `devcouncil.prgate_corpus/v1`
- **Scale:** 108 labeled real commits / pull requests across 3 public repositories
  (`bharathvbcr/DevCouncil`, `bharathvbcr/GitPulse`, `bharathvbcr/Portfolio-VBCR`,
  36 entries each).
- **Labeling criteria:**
  - `defective`: a subsequent `fix:` / `revert` / `hotfix` commit within the next
    15 first-parent commits modified at least one of the same source files
    (`evidence_ref` records the follow-up fix commit SHA).
  - `ci_pass_status`: `"failed"` when the follow-up fix explicitly addressed a CI,
    lint, clippy, build, or typecheck regression (`ci_regression`); `"passed"` when
    the defect landed on `main` past standard CI (a **CI-missed defect**).
  - `clean`: no follow-up fix or revert touched the changed source files within
    the lookahead window (`defect_category: "none"`, `ci_pass_status: "passed"`).

## Fail-closed scoring & falsification rules

- Every `OutcomeError` (exit 2) or `DegradedItem` verdict is counted in the
  degraded rate and (on clean PRs) in the false-positive block rate.
- `OutcomeError` / degraded outcomes are **never** credited as true-positive
  defect detections.
- A run is automatically marked **`refuted`** if any of the three falsification
  rules triggers:
  1. `false_block_plus_degraded_rate > 10%` (or either false-block rate or
     degraded rate exceeds 10%).
  2. `ci_missed_recall < 30%`.
  3. `pr_gate F1 < vanilla_llm median F1`.

## Commands

```bash
# Offline CI checks (validates corpus.json, runs scoring unit tests, replays pinned fixtures)
cd benchmarks/prgate-eval
GOWORK=off go vet ./...
GOWORK=off go test ./... -count=1

# Validate manifest directly
GOWORK=off go run . validate -corpus corpus.json

# Replay pinned offline fixtures
GOWORK=off go run . replay -fixtures testdata/fixtures

# Run full evaluation against local clones using native binaries
GOWORK=off go run . run \
  -corpus corpus.json \
  -repos DevCouncil=/path/to/DevCouncil,GitPulse=/path/to/GitPulse,Portfolio-VBCR=/path/to/Portfolio-VBCR \
  -devcouncil /path/to/devcouncil \
  -devmap /path/to/devmap \
  -dcverify /path/to/dcverify \
  -out ../results/prgate/YYYYMMDD-run
```
