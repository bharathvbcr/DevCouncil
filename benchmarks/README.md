# DevCouncil Effectiveness Benchmark

A reproducible benchmark that measures whether DevCouncil's gated loop actually
improves AI-generated code — and whether its **verdict can be trusted** — versus
running the same coding agent alone.

It is deliberately *adversarial*: every task ships a **hidden** ground-truth test
suite that encodes subtle requirements (edge cases, input mutation, error
handling) which a terse natural-language goal omits. The agent never sees the
hidden tests; they are applied only at scoring time. This is what separates
"passes the happy path" from "actually correct".

> **Native effectiveness status: PENDING first live multi-repeat A/B/C sweep.**
> The retired Python-CLI `+0.14` lift figure (`results/20260706T182554Z.md`: 3 toy
> Python tasks, `repeats=1`, 3/3 Arm B CLI crashes with `AttributeError: 'OptionInfo'
> object has no attribute 'expanduser'`, 0% verdict calibration, no Arm C control)
> is archived history and is **not** evidence for the shipped native Go and Rust
> binaries. See [`results/native-abc-pending/REPORT.md`](results/native-abc-pending/REPORT.md)
> and [`results/LEGACY_PYTHON_CLI.md`](results/LEGACY_PYTHON_CLI.md).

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

Status of the Python here under the language policy: the remaining scripts are
throwaway analysis and reference harnesses, not shipped tooling. `map_bench.py`,
`competition_bench.py` and the three `*_ab.py` drivers (each carries its own copy
of the ABBA `schedule()`) produced the published speed claims and stay as the
provenance of those numbers until a Rust harness reproduces them. The legacy
Python effectiveness harness (`run_bench.py`, `tasks.py`, `analyze.py`,
`_validate.py`, `calibration_dashboard.py`) that drove the retired Python `dev`
CLI has been **retired and removed**. Effectiveness evaluation now runs via the
native Go harness in [`benchmarks/agenttokens/`](agenttokens/README.md). CI runs
deterministic unit tests for both `benchmarks/agenttokens` and `benchmarks/plots`
(never live LLM sweeps).

## What it measures

For the **same task on a real multi-language repository** (Go, TypeScript, Rust),
run three paired arms across at least 3 interleaved repeats (`-reps >= 3`) on
clean sealed workspaces and score each arm's final code against hidden ground-truth
tests:

| Arm | Description |
|-----|-------------|
| **A. raw (terse)** | The coding agent alone, terse prompt (`claude -p`), no DevCouncil binaries or MCP servers. The realistic baseline. |
| **B. native DevCouncil** | Native shipped Go/Rust binaries only (`devmap`, `devcouncil verify`, `dcverify`). Any fatal CLI crash or non-verdict exit-code failure counts as an invalid/error outcome, never a clean pass. |
| **C. raw + elaborated prompt** | The coding agent alone with an elaborated prompt control (`elaborated_prompt`), isolating prompt elaboration from DevCouncil's native code-graph and verification loop. |

### Metrics

Per run (`benchmarks/agenttokens/analyze.go`):
- **ground_truth pass / score** — hidden-test pass rate and score on real repositories.
- **Arm B verdict calibration** — precision (`passed` & actually passed), recall (`blocked` & actually failed), decisive accuracy, calibration including `incomplete`, incomplete rate, and **fatal CLI crash count** (must be 0 for published runs).
- **cost_usd**, **total_tokens**, **wall_s** — token cost and wall-clock seconds per run.

Aggregate (published with 95% confidence intervals):
- **Paired bootstrap 95% CIs** for Arm B vs Arm A and Arm B vs Arm C (pass-rate delta, wall-time delta/ratio, and token/cost ratios).
- **Leave-one-repo-out sensitivity checks** so no single repository carries the headline unseen.
- **Overhead** — mean/median wall-clock seconds and token cost alongside pass-rate lift.

## Running the native A/B/C harness

Requires: shipped native `devmap`, `devcouncil`, and `dcverify` binaries (never
the retired Python `dev` CLI), a coding agent (`claude`), and operator API
credentials. Publishable campaigns enforce `-reps >= 3` and cumulative/per-run
spend caps (`-cap-usd`, `-run-cap-usd`).

```bash
cd benchmarks/agenttokens
GOWORK=off go test ./...                                      # deterministic unit tests (runs in CI)
GOWORK=off go build -o ~/.local/share/dc-agent-bench/agenttokens .
B=~/.local/share/dc-agent-bench/agenttokens

$B prepare  -arms A,B,C                                       # sealed A/B/C workspaces per task
$B validate -times 3                                          # hidden tests: fail before, pass after, 3/3
$B smoke    -arms A,B,C -model claude-haiku-5-5               # wiring check: A/C raw, B native devmap
$B run      -tag native-abc-v1 -arms A,B,C -reps 3 -jobs 1 -cap-usd 75 -run-cap-usd 4
$B analyze  -tag native-abc-v1                                # writes summary.json and REPORT.md
```

Copy `summary.json`, `REPORT.md`, and `metadata.json` into
`benchmarks/results/native-abc-v1/` and regenerate plots:

```bash
GOWORK=off go run -C benchmarks/plots . -root "$(git rev-parse --show-toplevel)"
GOWORK=off go test -C benchmarks/plots .
```

The local-monitor probe (`local_monitor_probe.py`) was removed under ft-bc87301a
and its recorded runs (`results/local_monitor_*.{json,md}`) remain archived.

## Methodology notes & honesty caveats

- **Stochasticity.** Coding agents are non-deterministic; publishable campaigns
  enforce `-reps >= 3` with rotated Latin-square arm interleaving on clean sealed
  workspaces. Single-repeat runs are refused for publishable tags.
- **Real multi-language repositories.** `benchmarks/agenttokens/tasks.json` uses
  real reversed bug fixes and caller-analysis tasks across Go, TypeScript, and
  Rust repositories, replacing the retired single-file Python toy functions.
- **Honest reporting.** If a native A/B/C study shows null or negative lift over
  Arm A or Arm C, the full report and 95% CIs are published as measured without
  cherry-picking tasks.
- **No live LLM sweeps in CI.** Pull-request CI runs deterministic unit tests
  for grading, analysis, calibration, and SVG plotting only.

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

### Native A/B/C effectiveness (shipped Go/Rust binaries)

Native multi-repeat A/B/C summary charts (`native-abc-pass-rate.svg`,
`native-abc-wall-time.svg`, `native-abc-cost.svg`, and
`native-abc-verdict-calibration.svg`) are automatically rendered by
`benchmarks/plots` from `benchmarks/results/native-abc-*/summary.json` once a
completed live sweep (`-reps >= 3`) is committed. Current status: **pending
first live sweep** ([`results/native-abc-pending/REPORT.md`](results/native-abc-pending/REPORT.md)).

### Legacy Python-CLI effectiveness (archived, retired CLI)

> **Archived historical records only:** the four charts below plot retired
> single-repeat (`repeats=1`) Python `dev` CLI runs from `results/2026*.json`
> and `results/diag/2026*.json`. They are **not** evidence for the shipped
> native Go and Rust binaries; see [`results/LEGACY_PYTHON_CLI.md`](results/LEGACY_PYTHON_CLI.md).

![Legacy Python-CLI hidden-test score per run](../docs/assets/benchmarks/effectiveness-score.svg)

Only the 10 legacy runs that have both a raw-agent arm (A) and a DevCouncil arm
(B) are scored. Nine files are left out: one run scored 0% on both arms (a
broken run, not a data point), and eight have no baseline arm (arm B only,
including `diag/`). Run sizes differ (1 to 11 tasks), so the label carries `n`.

![Legacy Python-CLI wall time per task](../docs/assets/benchmarks/effectiveness-wall-time.svg)
![Legacy Python-CLI DevCouncil verdicts per run](../docs/assets/benchmarks/effectiveness-verdicts.svg)
![Legacy Python-CLI planning cost of arm B](../docs/assets/benchmarks/effectiveness-cost.svg)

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

The [v0.2.2 report](results/competition/20260914-v0.2.2/REPORT.md) is the
current competitor comparison and the first to carry both halves in one run:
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
is the latest record of the DevMap, Graphify, Gortex, GitNexus, CodeGraph,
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
python3 benchmarks/competition_bench.py --config comparison.json --out results/comparison --repeat 3
python3 -m unittest discover -s benchmarks -p 'test_*bench.py'
```

The default campaign runs each tool's whole campaign before starting the next tool's,
so its timings are neither interleaved nor counterbalanced. For a per-edit
comparison use `--mode edit-latency`:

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
