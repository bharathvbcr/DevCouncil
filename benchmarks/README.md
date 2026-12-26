# DevCouncil Benchmarks

This directory holds DevCouncil's reproducible benchmarks and plot generator:

1. **PR Gate Evaluation Harness (`prgate-eval/`)** — a standalone Go harness evaluating `devcouncil pr-gate` / `dcverify` across **120 labeled pull requests** spanning **3 repositories** (`DevCouncil`, `GitPulse`, `Portfolio-VBCR`) against standard CI linter and repeated vanilla LLM baselines, plus a paired A/B comparison (`baseline-unrepaired` vs `with-parse-repair`) and an offline release-blocking CI regression gate in `.github/workflows/ci.yml`. See [`results/prgate/REPORT.md`](results/prgate/REPORT.md).
2. **DevMap Code-Intelligence Benchmarks** — competitor comparisons (`results/competition/`), indexing/query history (`results/map/`), and native Rust verification (`rust/verify.sh`).
3. **SVG Plot Generator (`plots/`)** — a stdlib-only Go program that renders every committed result under `results/` into `docs/assets/benchmarks/`.
4. **Offline Semantic Conflict Benchmark (`semantic-conflict/`)** — a zero-network, deterministic Python harness evaluating `DEVMAP_EXP_SEMANTIC_CONFLICT` across a 30-case multi-language (Rust, Go, TypeScript) labeled merge-commit corpus against `git merge-tree` and baseline `merge_queue.rs` CSR dirty-bitmap conflict detection using scratch DevMap SQLite databases. See [`semantic-conflict/README.md`](semantic-conflict/README.md) and [`../docs/research/semantic-conflict-prediction.md`](../docs/research/semantic-conflict-prediction.md).

> **Retired Python effectiveness harness:** `run_bench.py`, `tasks.py`, `analyze.py`, `_validate.py`, and `calibration_dashboard.py` (which drove the retired Python `dev` CLI on 1–11 toy single-module tasks) have been retired and removed from this directory. Their historical result files (`results/2026*.json`, `results/local_monitor_*.json`) remain tracked for historical plotting; `git log -- benchmarks/run_bench.py` preserves the source.

## PR Gate Benchmark & CI Regression Gate (`prgate-eval/`)

The Go harness in [`prgate-eval/`](prgate-eval/) replays a pinned offline corpus of 120 labeled pull requests (`prgate-eval/corpus/corpus.jsonl`) across `DevCouncil` (45 PRs), `GitPulse` (40 PRs), and `Portfolio-VBCR` (35 PRs). Each PR is materialized into a fresh temporary git repository (`base` -> `head`), diffed, and evaluated by the real `dcverify` binary under `devcouncil pr-gate`'s fail-closed verdict rules.

```bash
# Offline CI regression gate (runs in .github/workflows/ci.yml; zero LLM/network calls)
cd benchmarks/prgate-eval
GOWORK=off go test ./... -count=1
GOWORK=off go run . --mode ci-gate \
  --corpus corpus/corpus.jsonl \
  --dcverify ../../rust/target/debug/dcverify \
  --max-false-block-degraded 0.10 \
  --min-recall 0.30

# Paired A/B comparison (before vs after same-width parse repair)
GOWORK=off go run . --mode ab \
  --corpus corpus/corpus.jsonl \
  --dcverify-a /path/to/dcverify-baseline \
  --dcverify-b /path/to/dcverify-repaired \
  --out ../results/prgate
```

Latest paired A/B headline ([`results/prgate/REPORT.md`](results/prgate/REPORT.md)):
- **`baseline-unrepaired`:** 20 `stub_ast_fallback` degraded files, 18 degraded verdicts (`15.00%`, **FAILS** 10% CI gate), 0 false blocks, 44.00% recall (45.83% CI-missed recall), 100.00% precision.
- **`with-parse-repair`:** 2 `stub_ast_fallback` degraded files (only the 2 genuine syntax errors), 2 degraded verdicts (`1.67%`, **PASSES** 10% CI gate), 0 false blocks, 44.00% recall (45.83% CI-missed recall), 100.00% precision, `4.34 ms` median latency, `$0.00` cost.

![PR Gate parse-repair A/B: degradation vs recall](../docs/assets/benchmarks/prgate-ab-degraded.svg)
![PR Gate vs standard CI linter and repeated vanilla LLM](../docs/assets/benchmarks/prgate-baselines.svg)

## What is tracked, and where raw runs live

`results/` keeps the summary layer in git: every `REPORT.md`, `summary.json`,
`measurements.jsonl`, provenance file and the frozen run scripts copied into each
run folder. The raw per-invocation captures of the competitor runs
(`results/competition/<run>/<step>-<tool>-<n>.stdout|.stderr`) are **not**
tracked (untracked under ft-bc87301a; history still holds them). `.gitignore`
ignores that pattern, so a new run leaves its raw captures next to its results or
under `.devcouncil/benchmarks/<run>/`, both local-only. A capture a report links
by name is kept tracked so the link resolves; to cite another one, `git add -f`
that single file and link it from the REPORT.

Status of the Python here under the language policy: the scripts are throwaway
analysis and reference harnesses, not shipped tooling. `map_bench.py`,
`competition_bench.py` and the three `*_ab.py` drivers (each carries its own copy
of the ABBA `schedule()`) produced the published speed claims and stay as the
provenance of those numbers until a Rust harness reproduces them. The legacy
Python effectiveness harness (`run_bench.py`, `tasks.py`, `analyze.py`,
`_validate.py`, `calibration_dashboard.py`) has been retired in favor of the
Go PR Gate harness in `benchmarks/prgate-eval/`. CI runs both
`benchmarks/plots` and the offline `benchmarks/prgate-eval` regression gate.

## What it measures

For the **same terse goal**, run two (optionally three) arms and score each arm's
final code against the hidden ground truth:

| Arm | Description |
|-----|-------------|
| **A. raw** | The coding agent alone, terse prompt (`claude -p`). The realistic baseline. |
| **B. devcouncil** | `dev e2e --force` — full plan → gated execution → verify → report. |
| **C. raw+spec** *(optional)* | The agent alone, but with an elaborated prompt that lists edge cases. Isolates whether DevCouncil's value is just "a better prompt" vs. the gating/verification. |

### Metrics

Per task:
- **ground_truth_score** — `passed / total` hidden checks for each arm's final code.
- **devcouncil_verdict** — `passed` / `blocked` (arm B only).
- **cost_usd**, **wall_seconds** — planning cost (OpenRouter) and time.

Aggregate (the headline numbers):
- **Correctness lift** — `mean(B.score) − mean(A.score)`. Does the gated loop produce more-correct code?
- **Verdict calibration** — of arm-B tasks DevCouncil reported `passed`, what
  fraction actually scored `== 1.0` (precision); of those it `blocked`, what
  fraction actually scored `< 1.0` (recall of real problems). This is the core
  trust metric: *when DevCouncil says done, is it done?* Reported two ways:
  - **Decisive-verdict accuracy** — over hard claims only (`passed`/`blocked`).
  - **Verdict calibration incl. incomplete** — over *every* non-error task, so a
    run is never silently dropped from the denominator. DevCouncil's third verdict,
    `incomplete` (nothing failing, but some acceptance criterion lacks passing
    evidence), is scored as *cautious-correct* when the code really wasn't full and
    as an *under-credit* (too conservative) when the code actually scored `1.0`.
    The summary also prints the incomplete breakdown (cautious vs. under-credited),
    which typically rises when the reviewer model is too weak to prove the criteria.
- **Silent-failure conversion** — fraction of tasks where the raw agent shipped
  `< 1.0` (an undetected defect) that DevCouncil instead surfaced as `blocked`.
  This is DevCouncil's headline value: turning false confidence into honest gaps.
- **Overhead** — total cost and added wall-clock vs. the lift.

## Running it

Requires: `dev` on PATH (or in the project venv), a coding agent (`claude`),
and `OPENROUTER_API_KEY` in the environment for DevCouncil planning.

```bash
export OPENROUTER_API_KEY=sk-or-...           # for DevCouncil planning (arm B)
python benchmarks/run_bench.py \
    --arms A,B \
    --tasks all \
    --model z-ai/glm-5.2 \                      # OpenRouter planner
    --executor claude \                         # Claude Code
    --out benchmarks/results
```

Defaults for arm B (OpenRouter planner + OpenRouter monitor + Claude executor):
- `--model z-ai/glm-5.2` — OpenRouter planner for all council roles.
- `--dc-timeout 2400` — generous e2e budget for planning + monitoring API calls.
- `--monitor-model z-ai/glm-5.2` with `--monitor-provider openrouter`
  (pass `--monitor-model ''` to skip per-role monitor routing).
- `OPENROUTER_RPM=15` (unless set) — client-side request pacing so a run stays
  under common ~20 RPM endpoint caps instead of tripping 429s mid-run; 429s that
  still occur get their own retry budget (`DEVCOUNCIL_RATE_LIMIT_RETRIES`, default 8).
- Executor infra failures (agent session/usage limits, exhausted credits, the
  executor failing to launch) classify as `verdict=error`: retried on a fresh
  workspace, and excluded from means/calibration — they measure the
  infrastructure, not DevCouncil. Session/usage-limit errors are NOT retried
  (an immediate retry fails identically after burning full planning cost).
- Executor preflight & halt (`--executor-preflight`, on by default): one trivial
  agent call before the sweep catches a session-limited/logged-out executor up
  front; a mid-sweep executor infra failure re-probes the agent and halts the
  sweep (results so far are kept, `"halted"` reason recorded in the JSON) if it
  is still down. Disable with `--no-executor-preflight`.
- A 429 response pushes a cooldown shared by ALL in-flight OpenRouter calls
  (honoring `Retry-After`), so concurrent acceptance-check fan-out backs off
  together instead of each call slamming the same exhausted window.
- `--ac-samples 1` — single check per criterion (no per-criterion flag).
- Loads `OPENROUTER_API_KEY` from `.devcouncil/secrets.env` when the env var is unset.
- When `--monitor-provider ollama`, sets `OLLAMA_THINK=false` and `OLLAMA_TIMEOUT=900` unless
  already set. Override per run with `--monitor-think false|true|low|medium|high` and
  `--monitor-num-predict N` (recorded in results JSON as `ollama_env`).
- Preflight: verifies `OPENROUTER_API_KEY` is set; when monitor provider is Ollama, also checks
  that the local server is up and the model is pulled.
- Harness timeouts surface as `verdict=timeout` and are **not** retried (planner/setup errors are).

Useful flags:
- `--tasks median,chunk` — run a subset.
- `--arms A,B,C` — include the elaborated-prompt control.
- `--repeats 3` — repeat each task to measure variance (agents are stochastic).
- `--timeout 360` — per-arm raw-agent wall-clock cap.
- `--dc-timeout 3600` — raise further if a larger local monitor still runs long.
- `--keep-workspaces` — keep the temp repos for inspection.

Arm-B acceptance-check tuning (how DevCouncil proves each acceptance criterion):
- `--ac-samples N` — generate `N` *independent* per-criterion checks and decide by
  **majority vote** (default `1` for the benchmark pass). A criterion is proven only
  when a strict majority pass; an all-fail is a real defect (blocks); a split is
  inconclusive (non-blocking). `>1` outvotes a single mis-generated check — useful
  for local-monitor calibration, not the default e2e run.
- `--ac-repair-attempts N` — when a compiled check *fails to run* (wrong import, broken
  one-liner) feed the error back and regenerate the command up to `N` times (default
  `1`). Rescues the under-credited `incomplete`; can never weaken the gate, since a
  check that never ran proves nothing.
- `--ac-per-criterion` — compile **one** acceptance check per model call instead of
  batching every criterion into a single prompt. A weak/local monitor batching N criteria
  into one JSON routinely omits or mis-attributes some (a false `incomplete`); a focused
  single-criterion prompt is far more reliable. Costs N× the calls — cheap on a local
  monitor. Compounds with `--ac-samples`.

For calibrating a weak/local reviewer (not the default e2e pass), use
the e2e flags
`--ac-samples 3 --ac-repair-attempts 2 --ac-per-criterion` alongside a larger
`--monitor-model`.

## Calibration dashboard

Track false-positive / false-negative rates over time across saved result files:

```bash
python benchmarks/calibration_dashboard.py
python benchmarks/calibration_dashboard.py benchmarks/results/<run>.json
```

Reports decisive accuracy (passed/blocked), overall calibration including `incomplete`
verdicts, and infra-error exclusions per run.

The local-monitor probe (`local_monitor_probe.py`) was removed under ft-bc87301a:
it drove the retired Python `devcouncil` package (including the removed
OllamaProvider and AcceptanceTestCompiler classes), which no longer exists in this tree, so it could not
run. Its recorded runs, `results/local_monitor_*.{json,md}`, stay and are still
plotted; `git log -- benchmarks/local_monitor_probe.py` has the source.

Output: a `results/<timestamp>.json` (raw per-run data, including the
`acceptance_checks` settings used) and a printed Markdown summary table.

## Methodology notes & honesty caveats

- **Cheap planner, capable executor.** DevCouncil planning runs on a small model
  (gemini-flash) to keep cost near-zero; execution uses the agent (Claude). The
  brutal investigation showed *free* models break structured planning, so this
  benchmark uses a cheap-but-capable planner by default. Run with
  `--model <stronger>` to measure the ceiling.
- **Stochasticity.** Coding agents are non-deterministic; use `--repeats` for
  signal. A single run is illustrative, not conclusive.
- **Small, self-contained tasks.** Tasks are single-module functions so the
  ground truth is unambiguous and runs fast. This favors clarity over realism;
  it does not measure large-codebase behavior.
- **The hidden tests are the benchmark's bias.** They encode *one* reasonable
  reading of each goal's full intent. They are intentionally strict about edge
  cases a terse prompt omits — that strictness is the point, but it means the
  absolute scores depend on how demanding the hidden suite is. Relative
  arm-to-arm comparison is the trustworthy signal, not the absolute numbers.

See `tasks.py` for the task suite and each task's hidden checks.

## Plots of every recorded run

Every committed result under `results/` is plotted below, one chart per
question. The SVGs live in [`docs/assets/benchmarks/`](../docs/assets/benchmarks/)
and are generated from the result JSON by a standard-library Go program, so a
plot can always be traced to the file it came from:

```bash
GOWORK=off go run -C benchmarks/plots . -root "$(git rev-parse --show-toplevel)"
GOWORK=off go test -C benchmarks/plots .   # loads and renders every committed result
```

Timing charts use each benchmark's own headline statistic, the **minimum** of
interleaved repeats, with a tick at the median and a whisker to the maximum.
Score charts use the mean, as `analyze.py` does. Log axes are labelled. These
runs were taken on a shared, loaded machine; read ratios, not absolutes.

### Effectiveness: does the gated loop beat the raw agent?

![Hidden-test score per run](../docs/assets/benchmarks/effectiveness-score.svg)

Only the 10 runs that have both a raw-agent arm (A) and a DevCouncil arm (B)
are scored. Nine files are left out: one run scored 0% on both arms (a broken
run, not a data point), and eight have no baseline arm (arm B only, including
`diag/`). The B-only runs still appear in the verdict and cost charts below.
Run sizes differ (1 to 11 tasks), so the label carries `n`.

![Wall time per task](../docs/assets/benchmarks/effectiveness-wall-time.svg)
![DevCouncil verdicts per run](../docs/assets/benchmarks/effectiveness-verdicts.svg)
![Planning cost of arm B](../docs/assets/benchmarks/effectiveness-cost.svg)

### Local monitor: do acceptance checks discriminate?

![Local monitor verdict grid](../docs/assets/benchmarks/local-monitor.svg)

### `dev map` performance over time

![devmap map performance over time](../docs/assets/benchmarks/map-history.svg)
![devmap on other corpora](../docs/assets/benchmarks/map-scaling.svg)
![devmap across four repositories](../docs/assets/benchmarks/map-repositories.svg)

All 15 `results/map/` runs are plotted. The history chart holds the 11 runs on
the real DevCouncil corpus (10 single-repository runs plus DevCouncil's row of
the 2026-09-13 cross-repository run). The four remaining runs, two on the
scholarlm repository and two on generated synthetic corpora, are in the scaling
chart. The corpus and the binary change between runs (the 09-02 runs are
optimization passes), so the history shows drift, not a clean trend.

### Competitor comparison, run by run

The six `results/competition/` runs, oldest first. The single-repository runs
time one corpus; the later two cover four repositories. Their one-file edit
stage is called `edit` in the first four runs and `touch` in the last two.
Tools do not do identical work; these are descriptive timings, not an accuracy
ranking (see each run's `REPORT.md`).

| Run | Indexing | Queries |
|---|---|---|
| 2026-09-12 52d63a1a | [indexing](../docs/assets/benchmarks/competition-20260912-52d63a1a-indexing.svg) | [queries](../docs/assets/benchmarks/competition-20260912-52d63a1a-queries.svg) |
| 2026-09-12 expanded | [indexing](../docs/assets/benchmarks/competition-20260912-expanded-indexing.svg) | [queries](../docs/assets/benchmarks/competition-20260912-expanded-queries.svg) |
| 2026-09-13 build 48cd3c7 | [indexing](../docs/assets/benchmarks/competition-20260913-48cd3c7-indexing.svg) | [queries](../docs/assets/benchmarks/competition-20260913-48cd3c7-queries.svg) |
| 2026-09-13 v0.2.1 | [indexing](../docs/assets/benchmarks/competition-20260913-v0.2.1-indexing.svg) | [queries](../docs/assets/benchmarks/competition-20260913-v0.2.1-queries.svg) |
| 2026-09-13 multirepo | [indexing](../docs/assets/benchmarks/competition-20260913-multirepo-indexing.svg) | not measured |
| 2026-09-14 v0.2.2 | [indexing](../docs/assets/benchmarks/competition-20260914-v0.2.2-indexing.svg) | [A/B queries](../docs/assets/benchmarks/ab-v0.2.1-vs-v0.2.2-queries.svg) |

![devmap in the competition runs, over time](../docs/assets/benchmarks/competition-devmap-drift.svg)

The v0.2.2 run in full, with its footprint and the v0.2.1 → v0.2.2 A/B, is
plotted in [the DevMap comparison](../docs/devmap/comparison.md).

### Build-cost A/Bs (2026-10-07)

Interleaved A/B runs of HEAD against a one-change variant, from
`results/competition/20261007-build-cost/`. In the cold-index A/B the variant
drops the `idx_unresolved_rows_callee` index (`patches/no-callee-index.patch`).
In the teardown and edit-latency A/Bs it `mem::forget`s the build's resolution,
resolver, extraction and analysis structures after the JSON line, instead of
freeing them at exit. The 1-minute host load average was
30 to 45 during the cold-index A/B and 18 to 31 during the teardown A/B, so read
the pairs, not the absolute times; interleaving is what makes the pairs
comparable.

![Cold index, HEAD vs no callee index](../docs/assets/benchmarks/build-cost-cold-index.svg)
![Process exit, HEAD vs variant](../docs/assets/benchmarks/build-cost-teardown.svg)
![Edit-to-query latency](../docs/assets/benchmarks/build-cost-edit-latency.svg)

### Not plotted

- The correctness, staleness and semantic-audit results in the competition
  runs are counts and pass/fail tables, kept as tables in each `REPORT.md`.
- Gortex's gate logs for the multirepo run and every command's raw
  stdout/stderr stay as committed evidence only.
- The Go `testing.B` benchmarks (`backend/go_orchestrator/repomap/bench_test.go`,
  `.../dc/store/workbench_bench_test.go`) have no stored results to plot.

## DevMap v0.2.2 competitor comparison: 2026-09-14 UTC

The [v0.2.2 report](results/competition/20260914-v0.2.2/REPORT.md) is a
historical competitor comparison; see the
[competition index](results/competition/README.md) for the 2026-12-21 and
2026-12-24 runs of 0.2.5. The v0.2.2 report was the first to carry both halves in one run:
the four-repository indexing/memory/store matrix **and** the correctness-and-query
campaign (definitions, callers, edit visibility, index staleness, query latency,
coverage inventories). It measures DevPrism, DevCouncil, Waylode (measured as GitPulse in the 2026-09-14 run) and scholarlm
— 595 to 4,335 files — against CodeGraph, codebase-memory-mcp, Graphify,
GitNexus, Gortex and a ripgrep text baseline. All 180 matrix measurements
succeeded.

DevMap 0.2.2 had the lowest cold and unchanged-refresh times on **all four**
corpora, the lowest median in **all six** query cells, and **5/5** inspected
caller pairs (matched only by CBM). CodeGraph had the lowest one-file-edit time
on all four. Graphify had the smallest store everywhere and lower sampled memory
than DevMap on scholarlm.

It adds two **controlled A/Bs** between v0.2.1 and v0.2.2, alternating both
binaries on the same corpora in one session: cold indexing 1.14–1.40× faster,
the largest corpus's edit 1.37× faster, the store 16–19% smaller — for a
byte-identical graph — while **query latency and caller accuracy did not
change**. That second A/B exists because reading the raw query numbers across
reports suggests a 3× speedup that the controlled measurement does not support;
the difference is campaign conditions.

Its competitor executables were deleted by a 2026-09-13 cleanup pass and
reinstalled from their pinned releases, each verified byte-for-byte against the
digest the build-48cd3c7 run recorded, so the tool builds are unchanged. Its
corpora sit at newer HEADs, so only the A/B sections are controlled version
comparisons. `verify_report.py` asserts the published tables still match the raw
measurements.

## DevMap build 48cd3c7 competitor comparison: 2026-09-13 UTC

The [build-48cd3c7 competitor report](results/competition/20260913-48cd3c7/REPORT.md)
was the record as of 2026-09-13 of the DevMap, Graphify, Gortex, GitNexus, CodeGraph,
codebase-memory-mcp, and ripgrep comparison. It includes per-tool positives and
negatives, cold/warm/edit and query timings, memory/storage tradeoffs, inspected
caller pairs, stale-index recovery, capped-query follow-ups, coverage warnings,
reproducibility limits, and suggested next experiments. It reruns the
[previous report](results/competition/20260913-v0.2.1/REPORT.md) because the
installed DevMap executable advanced 49 commits past the build that report
measured. The [DevMap guide](../docs/devmap/README.md#benchmark-comparison) has
the shorter summary; the [competition index](results/competition/README.md) also
links the initial GitNexus comparison and its separate Rust verification evidence.

The rerun completed 261 competitive timing samples on the same frozen
1,186-file DevCouncil snapshot. DevMap had the lowest cold/unchanged/query
medians and sampled cold RSS; CodeGraph had the lowest one-file edit median and
a smaller store. CBM matched DevMap's five inspected caller pairs. Gortex
returned four by default and five with name-only inclusion. GitNexus needed a
forced rebuild to remove a deleted probe. These are observations for the pinned
builds and measured modes, not a general accuracy ranking or an end-to-end
coding-agent evaluation.

An additional 82 timing samples alternated the preserved `506a617` and
`48cd3c7` binaries on that corpus. In this control, `48cd3c7`'s cold median was
5.0% lower, unchanged-refresh median 4.8% lower, and edit median 0.2% lower:
**1.05× faster**, **1.05× faster**, and **1.002× faster**, respectively. Both
builds produced an identical cold graph on this corpus, so the intervening
commits did not change what was extracted from this workload. The observed
ranges overlap and desktop load remains a limitation. The report keeps these
samples separate from the competitor campaign and the historical comparison;
the earlier reports and raw measurements are preserved. The report and guide
include explicit speed-factor tables for each competitor. For example,
DevMap cold indexing was **16.79× faster than GitNexus**, while DevMap edits
were **2.30× slower than CodeGraph** (2.30 times as long). Factors use the
unrounded elapsed-time medians and retain the different-pipeline caveats.

The task-local Python recorders invoke real vendor CLIs and retain commands,
raw output, wall time, process-tree samples, and correctness checks. They do not
replace the native engine gates below or reinstate the retired mapping harness.
Cold indexes and source edits live in disposable corpus copies; do not rerun
them over a working product index. The dated scripts refuse to overwrite their
existing cold-run directories. Preserve the report's distinction between
standalone queries, Gortex's resident daemon, and unmeasured persistent MCP
performance for the other tools.

## Code-intelligence performance

Python code-intel ratchets (the removed `tests/performance` suite and scripts/codeintel-benchmark.py)
are retired. The mapping engine's required gate is `rust/verify.sh`
(determinism, peak RSS, growth plateau, incremental-vs-cold soak).

```bash
cd rust && ./verify.sh
```

### Pinned local tool comparison

`competition_bench.py` compares DevMap, CodeGraph and CBM on fresh clones of
explicit Git revisions. It checks exact definition names and paths across ten
language fixtures, standalone queries and persistent MCP queries, and repeated
edit, rename, delete and empty-file restoration scenarios. Raw responses,
unsuccessful checks, executable hashes and source manifests are retained.

Pass a JSON configuration containing absolute executable paths under `devmap`,
`codegraph` and `cbm`, and a `repositories` array whose entries have `name`,
`path` and `revision`. Repository names must use lowercase letters, digits,
underscores or hyphens. The output directory must not already exist.

```bash
# 1. Generate an out-of-tree compiler-derived SCIP caller-truth manifest
python3 benchmarks/scip_oracle.py --config oracle.json --out /tmp/scip-truth.json

# 2. Score DevMap, CodeGraph, and CBM over CLI and persistent MCP against the SCIP manifest
python3 benchmarks/competition_bench.py --mode accuracy --config comparison.json \
    --out results/scip-accuracy  # each repository's scip_manifest: /tmp/scip-truth.<name>.json

# 3. Run decoupled noise-gated latency with A/A calibration, host-load gate, and 95% CIs
python3 benchmarks/competition_bench.py --mode latency --config comparison.json \
    --out results/latency --repeat 6 --aa-rounds 4 --max-load 4.0 --collect-instructions

python3 -m unittest discover -s benchmarks -p 'test_*bench.py'
```

`accuracy` and `latency` can also be invoked as positional subcommands
(`competition_bench.py accuracy ...` / `competition_bench.py latency ...`).
End-to-end coding-agent outcomes (task pass rate, token spend, and cost) remain
strictly isolated in [`benchmarks/agenttokens/`](agenttokens/README.md).

The legacy `--mode campaign` runs each tool's whole campaign before starting the next tool's,
so its timings are neither interleaved nor counterbalanced. For a per-edit
comparison without A/A noise-floor calibration, `--mode edit-latency` remains available:

```bash
python3 benchmarks/competition_bench.py --mode edit-latency --config comparison.json \
    --out results/edit-latency --repeat 6 --seed 20261007
```

The config takes the same keys, plus an optional `devmap_b` (a second DevMap
executable timed against `devmap` in the same schedule). An arm left out of the
config is skipped and listed in `skipped_arms`. Each arm indexes its own clone
of the same revision, with the seeded fixtures from `ground_truth.py` planted
in it. Each round, every arm then edits one file, rebuilds, and must find the
new symbol by search. It then restores the file, rebuilds, and must no longer
find it.

Arm order follows a rotated Latin square, with every other block reversed (ABBA
for two arms). `--repeat` must therefore be a multiple of the arm count, between
2 and 60; anything else is refused rather than run unbalanced. The planned and
executed orders, each sample's position and the host load average are all
recorded. `edit-latency.json` reports n, min, median and max per arm and
scenario, split by position. Only verified samples are timed; failures are
counted beside them.

The same mode scores each arm's direct-callers answer for every planted leaf
against `ground_truth.json`, which the generator computes; no tool under test
produces it. It reports precision, recall, misses and extras per symbol.
DevMap is queried with `impact --depth 1` and counts `Calls` edges only.
CodeGraph is queried with `callers --json` and counts `function`/`method` rows
only; its `file` rows are counted separately. A tool with no verified callers
interface (CBM, here) is `not_measured`, never zero recall.

The runner installs no tools or providers. Its adapters target the native
command and response contracts recorded in each run's version/schema artifacts;
an unknown response is unverified, never an empty successful answer. One cold
sample is recorded per tool/repository. Native build work and bundled provider
availability differ, and synthetic definition checks do not estimate caller
recall. Read [the hardening audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/BENCHMARK_HARDENING_AUDIT.md)
before interpreting the results as a product comparison. This comparative
runner supplements the Rust gates; the historical `map_bench.py` stages below
remain retired.

---

# `dev map` performance

The mapping engine's native gates use `verify.sh` and the kernel's own `--json`
timings. The dated competitor comparison above adds a CLI wall-time recorder;
the historical Python mapping harness described below remains retired. Where
`run_bench.py` asks whether the gated loop produces better code, this section
asks how long `devmap` takes and where the time goes.

A second of avoidable overhead on the map is paid hundreds of times a day —
rebuilt by hooks, by the watcher, and by hand.

## Running it

```bash
cd rust
./verify.sh
cargo run --release -p devmap-cli -- --db /tmp/scratch.sqlite --progress never --json build ..
```

`--json` prints per-phase timings. `verify.sh` is the bound that must hold; a
scratch `--db` is required so a benchmark cannot mutate the working index.

The staged numbers below (`cold` / `warm` / `touch` / `manifest` / `e2e`) were
taken by a retired Python harness (`map_bench.py`) and are retained as the
2026-09-02 optimization record. They are not a live command.

| stage | what it times |
|---|---|
| `cold` | full index of every discovered file into an empty store |
| `warm` | incremental build that finds no changed file (the watcher's common tick) |
| `touch` | incremental build after one file's content changes (the agent's common case) |
| `manifest` | writing `repo_map.json` + `code_graph.json` from the store |
| `e2e` | the real `dev map` command, Python wrapper included |

Two design choices worth knowing:

- **Minimum, not mean.** Wall-clock latency has a hard floor and an unbounded
  tail — background load can only make a run slower — so the mean measures the
  machine's mood while the minimum measures the code. Median and max are
  recorded alongside so a pathological tail stays visible.
- **A scratch store, always.** Every stage writes to a temporary database, never
  the target repository's `.devcouncil/`. A benchmark that mutates the tree it
  measures is not repeatable, and this one runs against real working repos.

For a finer breakdown than the five stages, run the kernel directly — each phase
reports its own cost, and the persist phase is split into its four parts:

```bash
rust/target/release/devmap --progress always build .
```

## Results: 2026-09-02 optimization pass

Baseline `20260902T164552Z`, final `20260902T181600Z`, on DevCouncil itself
(1,308 tracked / 994 code files, 41.8 MB), 5 repeats, Apple Silicon.

| stage | before | after | change |
|---|---|---|---|
| `cold` | 3.37s | 2.13s | **−36.8%** (295 → 466 files/s) |
| `warm` | 230ms | 196ms | −14.7% |
| `touch` | 2.04s | 1.31s | **−35.7%** |
| `manifest` | 520ms | 367ms | −29.5% |
| `e2e` (`dev map`) | 2.44s | 1.04s | **−57.5%** |
| `code_graph.json` | 26.21 MB | 20.59 MB | −21.5% |

Compare like with like: a run taken while a background daemon was re-indexing
measured `cold` at 2.38s rather than 2.13s. `e2e` is the stable stage (±2%);
the kernel stages carry a few percent of spread on a busy machine. On a
4,321-file repository the same build runs at 359 files/s and the graph drops
from 104.5 MB to 84.3 MB.

What changed, each found by measurement rather than review:

1. **The Python wrapper was most of `dev map`.** `stamp_freshness` read each
   finished artifact back, parsed it, set three scalars and re-serialized the
   whole thing — 1.68s of a 2.72s command, nearly all of it re-encoding a 26 MB
   graph the kernel had just encoded. `devmap manifest` now takes the three
   digests as flags and writes them itself.
2. **`mcp` was imported on every `dev` command.** `cli.commands.lease` →
   `execution.lease_ops` → `integrations.mcp.util` imported `mcp.types` at
   module scope for a symbol only one function needs at runtime. 208ms of a
   490ms CLI import, paid by commands that never speak MCP.
3. **A full `VACUUM` ran on nearly every build.** Pruning a generation pushes
   the freelist over the 5% threshold every time, so the store paid an
   O(database) whole-file rewrite — 937ms, 28% of an incremental build — to
   reclaim a few percent. Now `PRAGMA incremental_vacuum`, which costs what the
   waste costs (2ms). The reclaim decision also had to be moved after a WAL
   checkpoint: it was reading the pre-prune freelist and declining to reclaim
   while a third of the file was free.
4. **The store ran on SQLite's defaults.** `synchronous=FULL` fsynced every
   commit of a *derived* index, and a 2 MiB page cache could not hold the
   working set of a bulk generation write.
5. **The writer recompiled its SQL per row.** ~73,000 edge inserts and ~146,000
   path-id lookups, each compiling its statement afresh. Now `prepare_cached`
   plus a per-transaction path-id memo: `persist:write` 1180ms → 613ms.
6. **Resolution was the last serial CPU phase.** Extraction was parallel;
   resolution walked files one at a time, and it does *not* shrink on an
   incremental build (it deliberately covers the whole tree so liveness and
   community detection mean the same thing on both paths). Now parallel, with
   `parallel_determinism.rs` proving 1-thread and 8-thread results are identical
   field-by-field — verified end-to-end too: the artifacts are byte-identical
   under `RAYON_NUM_THREADS` of 1, 2 and 8.
7. **The release profile did not exist.** Default `codegen-units = 16` and no
   LTO, for a binary built rarely and run constantly.
8. **`code_graph.json` was pretty-printed.** 23% of a 27 MB machine-only
   artifact was indentation no reader sees; `repo_map.json`, which agents do
   open, stays indented.

### The trade in (3), stated plainly

Incremental vacuum does not compact the file the way a full `VACUUM` did. Over
15 consecutive builds the DevCouncil store settles at 295 MB against ~197 MB of
live data and stays there — free pages are reused by the next generation rather
than returned and immediately re-allocated. Checked on a 4,321-file repository
too: 1,155 MB, unmoved across 8 builds. The cost is a bounded ~50% space
overhead; the bound is what makes it acceptable, and it is asserted by
`new_stores_use_incremental_auto_vacuum_and_reclaim_without_a_full_rewrite`.

## Measuring a small change on a busy machine

Comparing a later run against a JSON written at some earlier time,
and that comparison is only as good as the machine's state in between. On a
loaded developer machine it is not good at all: three consecutive `cold` runs of
one unchanged binary measured 4.35 s, 2.96 s and 5.20 s here, and the same
unchanged code read "+143.9% vs baseline" purely because a background indexer
for an unrelated repository was saturating the CPU. Waiting for the load to
settle is not a reliable option either — an interactive machine has other work.

For a change expected to cost single-digit percent, measure a **ratio** rather
than an absolute, by interleaving:

1. Build two release binaries that differ only in the change under test. Keep
   both aside (`cp target/release/devmap …`), because the next `cargo build`
   overwrites one of them.
2. **Verify they actually behave differently** before timing anything. A build
   that silently reused a stale artifact, or a source edit that did not take,
   produces two identical binaries and a beautiful null result. Assert on an
   observable: here, the with-signatures binary wrote 11,514 signed symbols and
   the without wrote 0.
3. Alternate A, B, A, B … for several rounds against the same repository, each
   round rebuilding a scratch store from cold. Both arms then absorb the same
   load excursions.
4. Report minimums *and* medians, and say so when the difference is smaller than
   the spread.

The last point is the one that matters. In the clone-signature measurement the
arm doing *more* work came out 6.2% faster on minimums — not a speedup, but the
correct conclusion that the cost is below this machine's noise floor. Reporting
"-6.2%" as a win, or picking the run that showed "+143.9%" as a regression,
would both have been fabrications drawn from the same data.
