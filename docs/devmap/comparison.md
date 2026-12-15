# DevMap vs Orbit, CodeGraph, GitNexus, Graphify, Gortex, and codebase-memory-mcp

<!-- BEGIN GENERATED: devmap-comparison-summary -->
**Short answer (two separate sessions — do not mix numbers across sessions or corpora):**

- **Latest Orbit session (2026-11-05, DevMap 0.2.5 schema 29 vs `orbit 0.163.0-38-g3d379c2`, 5 repositories, min of 5 interleaved reps):** Orbit beat DevMap 0.2.5 on **4/5 cold indexes** (1.7×–2.7× faster), **4/5 one-file edits** (1.3×–3.2× faster), **4/8 symbol queries** (median of 5), **5/5 store sizes** (3.4×–4.7× smaller), and **3/5 cold peak RSS** cells. DevMap 0.2.5 led **4/5 unchanged refreshes** (Orbit led `scholarlm` 0.17 s vs 0.34 s) and `scholarlm` cold index (7.39 s vs 10.70 s) and one-file edit (3.20 s vs 18.08 s). In the 2026-11-19 follow-up (4 repos), DevMap `main` retired **2.3×–9.9×** Orbit's instructions on one-file edits. Sources: [REPORT.md](../../benchmarks/results/competition/20261105-orbit/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261105-orbit/summary.json) · [provenance.json](../../benchmarks/results/competition/20261105-orbit/provenance.json).
- **Six-tool session (2026-09-14, DevMap 0.2.2 vs CodeGraph, codebase-memory-mcp, GitNexus, Graphify, and Gortex, 4 repositories, min of 3 interleaved reps):** Among the five standalone CLIs (Gortex is a resident daemon measured at its own log gates), DevMap 0.2.2 led cold indexing and unchanged refresh on all four repositories, had the lowest median in all six symbol-query cells, and found 5/5 inspected caller pairs (matched by codebase-memory-mcp). **CodeGraph beat DevMap on one-file edits on every corpus**, Graphify and CodeGraph shipped smaller stores, and Graphify used less cold peak RSS on the largest repository. Sources: [REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md) · [summary.json](../../benchmarks/results/competition/20260914-v0.2.2/summary.json) · [comparison.json](../../benchmarks/results/competition/20260914-v0.2.2/comparison.json).
<!-- END GENERATED: devmap-comparison-summary -->

Every figure here is measured from reproducible runs whose raw output is
committed in this repository. Read the linked reports for methodology,
caveats, and limits before quoting any figure.

## Latest session: DevMap 0.2.5 vs Orbit (2026-11-05)

<!-- BEGIN GENERATED: devmap-orbit-20261105 -->
Session: `20261105-orbit` (2026-11-05, Apple M5 Pro (Mac17,8), 18 cores, 64 GB, macOS 27.2). **Separate session and corpora from `20260914-v0.2.2` — do not compare cells across sessions.**

- **Arms:** DevMap schema 29 (`devmap 0.2.5 (store schema 29, code graph schema 2, extract schema 98, build 5a4a15e7a6ff)`), DevMap schema 27 (`devmap 0.2.5 (store schema 27, code graph schema 2, extract schema 98, build 782b9f168833)`), Orbit (`orbit 0.163.0-38-g3d379c2`).
- **Statistic:** minimum of 5 interleaved repeats for indexing (median and max shown in spread); median of 5 cold CLI invocations for queries.
- **Outcome summary:** Orbit beat DevMap schema 29 on **4/5 cold indexes** (1.7×–2.7× faster), **4/5 one-file edits** (1.3×–3.2× faster), **4/8 symbol queries**, **5/5 store sizes** (3.4×–4.7× smaller), and **3/5 cold peak RSS** cells. DevMap schema 29 led **4/5 unchanged refreshes** and `scholarlm` cold index and one-file edit.
- **Raw data:** [REPORT.md](../../benchmarks/results/competition/20261105-orbit/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261105-orbit/summary.json) · [provenance.json](../../benchmarks/results/competition/20261105-orbit/provenance.json).

### Indexing: DevMap 0.2.5 vs Orbit (min of 5 interleaved reps; med, max spread)

| Repo | Stage | DevMap schema 29 | DevMap schema 27 | Orbit | Winner (s29 vs Orbit) |
|---|---|---:|---:|---:|---|
| DevPrism | cold | 0.83 s (med 0.84, max 0.85) | 0.91 s (med 0.95, max 1.01) | **0.48 s** (med 0.48, max 0.50) | Orbit (1.7×) |
| DevPrism | refresh | **0.04 s** (med 0.04, max 0.04) | 0.04 s (med 0.04, max 0.04) | 0.13 s (med 0.14, max 0.14) | DevMap s29 (3.3×) |
| DevPrism | edit | 0.28 s (med 0.28, max 0.29) | 0.41 s (med 0.41, max 0.43) | **0.19 s** (med 0.19, max 0.20) | Orbit (1.5×) |
| DevCouncil | cold | 3.18 s (med 3.31, max 3.52) | 3.41 s (med 3.65, max 3.94) | **1.31 s** (med 1.37, max 1.95) | Orbit (2.4×) |
| DevCouncil | refresh | **0.09 s** (med 0.10, max 0.11) | 0.09 s (med 0.09, max 0.09) | 0.16 s (med 0.16, max 0.17) | DevMap s29 (1.8×) |
| DevCouncil | edit | 0.94 s (med 0.95, max 0.97) | 1.48 s (med 1.50, max 1.53) | **0.29 s** (med 0.30, max 0.30) | Orbit (3.2×) |
| GitPulse | cold | 5.82 s (med 5.96, max 6.49) | 6.30 s (med 6.52, max 6.70) | **2.12 s** (med 2.17, max 3.06) | Orbit (2.7×) |
| GitPulse | refresh | **0.10 s** (med 0.10, max 0.12) | 0.09 s (med 0.10, max 0.10) | 0.16 s (med 0.16, max 0.17) | DevMap s29 (1.6×) |
| GitPulse | edit | 1.77 s (med 1.78, max 2.61) | 2.73 s (med 2.73, max 2.81) | **1.24 s** (med 1.25, max 1.28) | Orbit (1.4×) |
| orbit-knowledge-graph | cold | 1.83 s (med 2.04, max 2.15) | 2.11 s (med 2.18, max 2.40) | **0.87 s** (med 0.92, max 1.27) | Orbit (2.1×) |
| orbit-knowledge-graph | refresh | **0.09 s** (med 0.09, max 0.10) | 0.08 s (med 0.08, max 0.09) | 0.16 s (med 0.16, max 0.18) | DevMap s29 (1.8×) |
| orbit-knowledge-graph | edit | 0.78 s (med 0.80, max 0.81) | 1.08 s (med 1.08, max 1.11) | **0.58 s** (med 0.58, max 0.60) | Orbit (1.3×) |
| scholarlm | cold | **7.39 s** (med 7.56, max 7.67) | 8.60 s (med 8.68, max 9.15) | 10.70 s (med 10.76, max 12.33) | DevMap s29 (1.4×) |
| scholarlm | refresh | 0.34 s (med 0.35, max 0.36) | 0.34 s (med 0.35, max 0.36) | **0.17 s** (med 0.18, max 0.18) | Orbit (2.0×) |
| scholarlm | edit | **3.20 s** (med 3.23, max 3.28) | 4.72 s (med 4.75, max 4.84) | 18.08 s (med 18.48, max 18.53) | DevMap s29 (5.6×) |

### Store size and cold peak RSS

| Repo | Schema 29 store | Schema 27 store | Orbit store | Cold RSS (s29) | Cold RSS (Orbit) |
|---|---:|---:|---:|---:|---:|
| DevPrism | 44 MiB | 94 MiB | **13 MiB** (3.38× smaller) | **447 MiB** | 515 MiB |
| DevCouncil | 176 MiB | 368 MiB | **39 MiB** (4.51× smaller) | 1267 MiB | **921 MiB** |
| GitPulse | 288 MiB | 608 MiB | **69 MiB** (4.17× smaller) | 2317 MiB | **1365 MiB** |
| orbit-knowledge-graph | 96 MiB | 208 MiB | **25 MiB** (3.84× smaller) | 859 MiB | **800 MiB** |
| scholarlm | 432 MiB | 896 MiB | **91 MiB** (4.75× smaller) | **2982 MiB** | 4515 MiB |

### Cold CLI symbol queries (median of 5; min, max spread)

| Symbol (Repo) | DevMap schema 29 | DevMap schema 27 | Orbit | Winner (s29 vs Orbit) |
|---|---:|---:|---:|---|
| `literalWrites` (DevCouncil) | **81.8 ms** (min 80.8, max 83.1) | 80.1 ms (min 77.8, max 80.5) | 162.8 ms (min 160.4, max 163.5) | DevMap s29 |
| `toolStateCapReason` (DevCouncil) | **79.7 ms** (min 78.5, max 80.3) | 91.2 ms (min 90.3, max 91.6) | 162.8 ms (min 159.8, max 164.6) | DevMap s29 |
| `build_deletion_statements` (orbit-knowledge-graph) | **106.3 ms** (min 105.4, max 107.3) | 104.6 ms (min 103.7, max 111.2) | 164.6 ms (min 161.0, max 170.3) | DevMap s29 |
| `check_grammar_bound` (orbit-knowledge-graph) | **95.9 ms** (min 94.5, max 97.0) | 92.3 ms (min 92.0, max 93.0) | 162.7 ms (min 161.5, max 167.9) | DevMap s29 |
| `applyNotesToDraft` (GitPulse) | 187.3 ms (min 185.8, max 196.7) | 184.0 ms (min 183.1, max 186.1) | **153.6 ms** (min 149.6, max 166.0) | Orbit |
| `agentCwdTargets` (GitPulse) | 234.8 ms (min 231.7, max 237.5) | 232.8 ms (min 230.8, max 235.3) | **155.4 ms** (min 151.4, max 157.4) | Orbit |
| `academicPoliteEmail` (scholarlm) | 257.6 ms (min 256.4, max 259.7) | 280.1 ms (min 277.1, max 285.5) | **174.6 ms** (min 173.5, max 177.1) | Orbit |
| `buildDeterministicAttributions` (scholarlm) | 234.1 ms (min 231.4, max 236.3) | 231.9 ms (min 230.1, max 238.3) | **171.5 ms** (min 168.5, max 180.1) | Orbit |
<!-- END GENERATED: devmap-orbit-20261105 -->

## One-file edit instruction retirement: DevMap `main` vs Orbit (2026-11-19)

<!-- BEGIN GENERATED: devmap-orbit-20261119 -->
Session: `20261119-orbit` (2026-11-19, Apple M5 Pro 18 cores 64 GB macOS 27.2 (shared; load1 20-81 during run)). Wall times in this session were load-skewed (load1 20–81) and are not comparable to `20261105-orbit`; retired instruction counts are load-independent. DevMap `main` retired **2.3×–9.9×** Orbit's instructions on one-file edits across the 4 tested repos. Raw data: [REPORT.md](../../benchmarks/results/competition/20261119-orbit/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261119-orbit/summary.json) · [provenance.json](../../benchmarks/results/competition/20261119-orbit/provenance.json).

| Repo | DevMap `main` (min / med / max) | DevMap schema 29 (min / med / max) | Orbit (min / med / max) | `main` / Orbit | s29 / Orbit |
|---|---:|---:|---:|---:|---:|
| DevPrism | 7.75 / 7.81 / 7.89 B | 10.96 / 11.07 / 11.12 B | 2.57 / 2.76 / 2.97 B | **3.0×** | 4.3× |
| DevCouncil | 29.00 / 30.07 / 30.46 B | 45.63 / 47.08 / 47.38 B | 5.37 / 5.53 / 5.85 B | **5.4×** | 8.5× |
| GitPulse | 55.48 / 56.95 / 57.76 B | 86.66 / 87.74 / 88.28 B | 5.60 / 5.62 / 7.92 B | **9.9×** | 15.5× |
| orbit-knowledge-graph | 23.94 / 23.98 / 24.86 B | 35.68 / 35.84 / 36.88 B | 10.64 / 10.73 / 14.81 B | **2.3×** | 3.4× |
<!-- END GENERATED: devmap-orbit-20261119 -->

## Six-tool session: Indexing across four repositories (v0.2.2, 2026-09-14)

Each tool indexed its own copy of four repositories — 595 to 4,335 files, mixing
Rust, Go, TypeScript, Python and Swift. Minimum of three interleaved repeats.
`×N` is the competitor's time as a multiple of DevMap's.

<!-- BEGIN GENERATED: devmap-v022-indexing -->
Session: `20260914-v0.2.2` (2026-09-14, `devmap 0.2.2 (store schema 22, code graph schema 2, build 1d680486869d)`, min of 3 interleaved repeats across DevPrism (595 files), DevCouncil (1,098 files), GitPulse (1,999 files), scholarlm (4,335 files)). Raw data: [REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md) · [summary.json](../../benchmarks/results/competition/20260914-v0.2.2/summary.json) · [comparison.json](../../benchmarks/results/competition/20260914-v0.2.2/comparison.json).

| Stage | DevMap 0.2.2 min across corpora | Max rep observed | Standalone-CLI result |
|---|---:|---:|---|
| Cold index | 0.757 s – 4.611 s | up to 5.183 s | **Fastest on all 4**, by 1.6× to 21× |
| Unchanged refresh | 0.053 s – 0.141 s | up to 0.241 s | **Fastest on all 4**, by 2.2× to 107× |
| One file changed | 0.389 s – 2.449 s | up to 2.628 s | **Not fastest** — CodeGraph wins all 4 |
<!-- END GENERATED: devmap-v022-indexing -->

The unchanged-refresh margin is the widest and the most load-bearing: it is the
watcher's common tick, and DevMap stays near-flat as the corpus grows (0.053 s
at 595 files to 0.141 s at 4,335) while Graphify grows nearly sevenfold.

![Indexing time by tool, v0.2.2, four repositories](../assets/benchmarks/competition-20260914-v0.2.2-indexing.svg)

Bars are the minimum of three repeats, ticks the median, whiskers the maximum,
on a log axis. Gortex's cold bar is its resident daemon's query-ready gate. The
same run's footprint:

![Index size on disk, v0.2.2](../assets/benchmarks/competition-v0.2.2-index-size.svg)
![Peak memory of a cold index, v0.2.2](../assets/benchmarks/competition-v0.2.2-peak-rss.svg)

## Head-to-head on one corpus (v0.2.2, 2026-09-14)

The detailed table uses the 1,098-file DevCouncil corpus from the 2026-09-14
session, where the correctness and query campaign also ran. Cold/refresh/edit
are minimums of three interleaved repeats (with median and max spread);
query medians are in the [full v0.2.2 report](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md).

<!-- BEGIN GENERATED: devmap-v022-devcouncil-matrix -->
Session: `20260914-v0.2.2` (2026-09-14, DevCouncil corpus, min of 3 interleaved repeats; spread shows median and max). Raw data: [REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md) · [summary.json](../../benchmarks/results/competition/20260914-v0.2.2/summary.json) · [comparison.json](../../benchmarks/results/competition/20260914-v0.2.2/comparison.json).

| Tool | Version | Cold index (min; spread) | Unchanged refresh (min; spread) | Single-file edit (min; spread) | Peak RSS | Index size | Caller pairs |
|---|---|---:|---:|---:|---:|---:|---:|
| **DevMap** | 0.2.2 | **2.012 s** (med 2.050, max 2.050) | **0.089 s** (med 0.100, max 0.102) | 0.816 s (med 0.868, max 0.875) | **678 MiB** | 144 MiB | **5/5** |
| CodeGraph | 1.6.0 | 3.294 s (med 3.748, max 4.018) | 0.235 s (med 0.247, max 0.345) | **0.512 s** (med 0.530, max 0.576) | 2430 MiB | 73 MiB | 3/5 |
| codebase-memory-mcp | 0.10.8 | 9.357 s (med 9.365, max 9.942) | 5.726 s (med 5.855, max 5.872) | 8.894 s (med 8.954, max 9.314) | — | — | **5/5** |
| Graphify | 0.9.59 | 14.989 s (med 15.555, max 16.219) | 5.080 s (med 5.162, max 5.573) | 4.883 s (med 5.231, max 5.245) | 3417 MiB | **49 MiB** | 3/5 |
| GitNexus | 1.6.9 | 33.689 s (med 34.242, max 34.869) | 0.699 s (med 0.731, max 0.734) | 31.841 s (med 32.460, max 33.355) | 3355 MiB | 470 MiB | 3/5 |
| Gortex | 0.64.3 | 16.5 s to query-ready (daemon, n=1) | — | — | — | 398 MiB | 4/5 |
<!-- END GENERATED: devmap-v022-devcouncil-matrix -->

Gortex runs a resident daemon, so its cold figure is a log gate rather than a
CLI wall time and is not comparable to the column. codebase-memory-mcp ran with
`--persistence false`, so it leaves no store; its sampled memory was too
unstable to report.

A ripgrep text baseline searched the same corpus in ~45 ms. That is a different
operation — literal text occurrences, not symbol resolution — included so the
graph tools can be read against something that builds no graph at all.

## Correctness, not just speed

Three symbols (one each in Rust, Go and Python), five repetitions, and five
direct caller pairs inspected in the source before the run.

| Tool | Exact definitions | Caller pairs | Edits visible | Stale after revert |
|---|---:|---:|---:|---|
| **DevMap 0.2.2** | 15/15 | **5/5** | 3/3 | clean |
| CodeGraph | 15/15 | 3/5 | 3/3 | clean |
| codebase-memory-mcp | 15/15 | **5/5** | 3/3 | clean |
| Graphify | 15/15 | 3/5 | 3/3 | clean |
| GitNexus | 15/15 | 3/5 | 3/3 | **serves a deleted symbol** |
| Gortex | 15/15 | 4/5 (5/5 opt-in) | 3/3 | not measured |

Every tool found every definition and saw every edit. **The separation is
entirely in caller recall**, and three tools miss the same two Rust `#[test]`
callers.

## Where each tool stands

### DevMap vs CodeGraph

The closest comparison, and the one that splits. DevMap indexed cold **1.64×
faster** and refreshed an unchanged tree **2.63× faster** on this corpus, and
led on all four repositories at both stages. It answered definition lookups
**~10× faster** and caller lookups **~3.7× faster**, on a quarter of the memory.

**CodeGraph wins the edit loop, on every corpus.** DevMap takes 1.08× its time
on the smallest repository and **3.61×** on Waylode (measured as GitPulse in the 2026-09-14 run). The cause is known and
measured: roughly 59% of a DevMap incremental build is whole-tree work that does
not shrink with the change set, because resolution deliberately covers the whole
tree so liveness and community detection mean the same thing on both paths. If
your workload is dominated by tight edit-reindex cycles rather than cold starts
and queries, that difference is real. CodeGraph also keeps a smaller store
(73 MiB vs 144 MiB here; 1.6–2.0× smaller across the four).

On the five inspected caller pairs CodeGraph returned 3/5, missing both Rust
test callers.

### DevMap vs GitNexus

The widest gap in the set. DevMap indexed cold **16.7× faster**, edited **39×
faster**, refreshed **7.8× faster**, and queried **~82× faster** on definitions
and **~28× faster** on callers.

GitNexus also produced the run's one correctness failure. When a file is
reverted to content GitNexus has already indexed, it keeps answering with a
symbol that no longer exists in the source, through two ordinary refreshes; only
a forced rebuild clears it. A weaker probe — leaving the file with content the
tool has never seen — does not catch this, which is why both probes are in the
report. GitNexus context responses do include source text and relationships,
which the narrower tools do not.

### DevMap vs codebase-memory-mcp

codebase-memory-mcp matched DevMap at **5/5 caller pairs** — the only other tool
to do so — and reports the highest node and edge counts in the set. Its measured
latency is far higher across the board (9.4 s cold, 5.7 s refresh, ~3.9 s
queries), but these timings come from its standalone CLI, which opens a fresh
process per call. **They do not qualify its persistent MCP engine**, which this
benchmark did not measure.

### DevMap vs Graphify

Graphify ships the **smallest index in the set** — 49 MiB here, and 2.8–4.7×
smaller than DevMap's across the four repositories — and completed AST-only
extraction with no hosted inference. It also **used less memory than DevMap on
the largest repository** (1,458 MB against 1,725 MB): its sampled peak barely
moves with corpus size while DevMap's grows.

Against that, it indexed cold 7.4× slower here, and its unchanged refresh
degrades badly with scale — 14.0 s on the 4,335-file corpus, ~100× DevMap's.
Its clustering and LLM enrichment were disabled for this run, so its
full-feature behaviour is unmeasured.

### DevMap vs Gortex

Gortex runs a resident daemon, so its query latency (75–104 ms) reflects
client-to-daemon transport rather than process startup, and its cold figure is a
log gate — query-ready at 16.5 s on this corpus, enrichment complete at 36.9 s.
It returned 4/5 caller pairs by default and **5/5** when explicitly asked to
include name-only matches at a lower confidence tier. Those name-only edges are
inferred rather than resolved. It carries by far the largest store on the
biggest corpus (2,334 MB).

## What changed in v0.2.2

Measured by running both binaries alternately on the same corpora in the same
session — the only controlled way to compare releases on a shared machine.

| | v0.2.1 → v0.2.2 |
|---|---|
| Cold index | **1.14–1.40× faster** on all four repositories |
| One-file edit | **1.37× faster** on the largest corpus; unchanged elsewhere |
| Store on disk | **16–19% smaller** on all four |
| Extracted graph | **identical** on all four |
| Query latency | **unchanged** — every cell within measurement spread |
| Caller accuracy | **unchanged** — 5/5 in both |
| Unchanged refresh | **~12% slower** on the smallest corpus (a real regression, ~5 ms) |

![devmap v0.2.1 vs v0.2.2, indexing A/B](../assets/benchmarks/ab-v0.2.1-vs-v0.2.2-indexing.svg)
![devmap v0.2.1 vs v0.2.2, query A/B](../assets/benchmarks/ab-v0.2.1-vs-v0.2.2-queries.svg)

The query row matters for anyone reading across reports: the raw numbers appear
to show a 3× query speedup against the previous report, and the controlled A/B
shows none. The difference was campaign conditions, not the release.

## What this benchmark does not establish

- **Four repositories, one machine.** Three-to-five repetitions, three symbols,
  five inspected caller pairs. No population-level accuracy claim follows.
- **Latency is not analysis.** Output scopes differ: DevMap `explore` returns a
  broader neighbourhood, GitNexus returns source, CodeGraph and Gortex return
  narrower traversals. Equal milliseconds are not equal answers.
- **Caller recall on five pairs is not graph accuracy.** Additional returned
  edges are unjudged, so this is not a precision measurement.
- **Persistent MCP latency is unmeasured** for every tool except Gortex.
- **No coding-agent outcome** — task success, token savings, and answer
  usefulness were not evaluated.
- **DevMap reports 106,217 unexplained call-attribution sites** on this corpus,
  the largest coverage warning any tool here volunteers about itself.

## Reproducing it

The corpora are pinned at explicit commits, each tool gets its own clone, and
the competitor binaries are verified byte-for-byte against recorded SHA-256
digests before use. The scripts, every command's stdout/stderr, and the audit of
each semantic check are committed next to the report:

- [Full report](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md)
- [All runs, including prior versions](../../benchmarks/results/competition/README.md)
- [Benchmark hardening audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/BENCHMARK_HARDENING_AUDIT.md)
- [Plots of every recorded run](../../benchmarks/README.md#plots-of-every-recorded-run), regenerated from the result JSON

Earlier single-corpus reports remain published with their own measurements:
[build 48cd3c7](../../benchmarks/results/competition/20260913-48cd3c7/REPORT.md)
and [the four-repository v0.2.1 run](../../benchmarks/results/competition/20260913-multirepo/REPORT.md).
