# Dev Map

This folder is the **live** DevMap guide and contracts. Port ledgers, dated
audits, and qualification dumps are in [archive/devmap/](https://github.com/bharathvbcr/DevCouncil/tree/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap).

[Repository input and verification boundaries](../SECURITY_BOUNDARIES.md)
cover unsafe paths, passive diagnostics, bounded analysis and unavailable
source evidence, including Rust API changes for embedders.

Kernel sources live under [`rust/`](../../rust/) (`devmap-*` crates, `vendor/`,
`testdata/`, `verify.sh`). Older archived pages still say `rust-port/`.

Concurrent agent worktrees: [design, audit and rollout contract](AGENTIC_WORKTREE_DESIGN.md), with archived [native qualification and schema-20 cutover](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/SCHEMA20_QUALIFICATION_2026-09-09.md). Navigation is read-only; use explicit `devmap repair --schema` only after coordinating all installed readers and writers.

Latest dated reviews: [extraction and resolver audit, 2026-10-02](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/EXTRACTION_RESOLVE_AUDIT_2026-10-02.md) and [resolver precision A/B, 2026-10-07](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/RESOLVER_PRECISION_AB_2026-10-07.md).

Host applications can link the query crate or use the versioned JSON and HTML
process contract in [HOST_INTEGRATION.md](HOST_INTEGRATION.md).

**Components cutover (2026-09-10):** DevCouncil ships `devmap` + Go `devcouncil` +
`dcstore` as the binary plugin contract. Python map/orchestration consumers are
deleted — see [../PHASE7_LONG_TAIL.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/PHASE7_LONG_TAIL.md). The Python
consumer ledger is archived at [../archive/devmap/CONSUMERS.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/CONSUMERS.md).

Symbol-level code intelligence for coding agents and the people who supervise
them. One binary, one SQLite store, no daemon required and no network.

It parses a repository with tree-sitter, resolves calls and imports into a graph
it can defend, and answers the questions that actually come up mid-change:
who calls this, what breaks if I change it, which tests cover it, what is dead,
what did that edit just do.

```bash
devmap build --manifest # index this worktree and export its repository map
devmap explore handler  # the whole neighbourhood of a symbol, in one call
devmap affected src/api.py   # the tests a change here reaches
devmap dead                  # confident vs unconfirmed dead candidates (not one flat list)
```

![DevMap interactive dependency map and symbol graph in Waylode (formerly GitPulse)](../assets/DevMap.png)

<!-- BEGIN GENERATED: devmap-architecture-diagram -->
```mermaid
flowchart TD
    subgraph Source["Source Repository"]
        Files["Working Tree Files<br/>(Rust, Go, TS, Python, Swift, etc.)"]
    end

    subgraph Extraction["1. Extraction (devmap-extract)"]
        Scanner["Ignore-Aware File Scanner"]
        TreeSitter["Tree-Sitter Language Parsers"]
        ExtractedData["AST Symbols, Imports, Calls & Spans"]
        Scanner --> TreeSitter --> ExtractedData
    end

    subgraph Resolution["2. Symbol Resolution (devmap-resolve)"]
        SymTable["Symbol & Scope Hierarchy"]
        EdgeResolver["Call & Import Reference Resolver"]
        EvidenceTiers["Evidence Tier Assignment<br/>(Proven / Observed / Derived / Gap)"]
        SymTable --> EdgeResolver --> EvidenceTiers
    end

    subgraph Analysis["3. Graph Intelligence (devmap-analyze)"]
        CallGraph["Call Graph & Transitive Traversal"]
        BlastRadius["Blast Radius & Impact Modeling"]
        DeadCode["Dead Code & Liveness Candidate Classification"]
        TestReach["Affected Test Reachability Analysis"]
        CallGraph --> BlastRadius
        CallGraph --> DeadCode
        CallGraph --> TestReach
    end

    subgraph Storage["4. Canonical Store (devmap-store)"]
        SQLiteStore[("devmap.sqlite<br/>(Schema 48: Compressed Payloads, Nodes, Edges, Evidence, Gaps)")]
        ManifestExports["Artifact Exports<br/>(repo_map.json, code_graph.json, AGENTS.md)"]
    end

    subgraph Serving["5. Query & Consumer Interfaces"]
        QueryEngine["devmap-query (Composed Graph Queries)"]
        CLI["devmap CLI (69 subcommands: explore, impact, affected, dead, blast, suspects, ...)"]
        Daemon["devmap serve (Warm Background Watcher)"]
        MCP["devmap mcp (39-Tool Repository-Aware Stdio MCP)"]
    end

    Files --> Scanner
    ExtractedData --> SymTable
    EvidenceTiers --> CallGraph
    Analysis --> SQLiteStore
    SQLiteStore --> ManifestExports
    SQLiteStore --> QueryEngine
    QueryEngine --> CLI
    QueryEngine --> Daemon
    QueryEngine --> MCP
```
<!-- END GENERATED: devmap-architecture-diagram -->

## Why not grep

Grep finds strings. This resolves *edges*, and — more to the point — it tells
you when it could not.

Every answer carries what it could not see. A budgeted list reports
`shown`/`hidden`/`total` and whether it was truncated. A walk stopped by its
depth cap sets `walk_incomplete`. An edge carries the evidence tier it was
resolved on, so a speculative match never reads like a certain one. A dead-code
verdict is confident (parsed, no inbound evidence) or unconfirmed
(`only_ambiguous_callers`, unresolved namesake, or coverage-capped) — never a
flat delete list. `NoNamesake` sites are explained gaps in the unresolved
ledger, not dead findings.

This is the whole design constraint: **a check that could not run must never
report the same result as a check that ran and passed.** An agent acting on
"no callers found" needs to know whether that means "nothing calls this" or
"we stopped looking."

```mermaid
flowchart TD
    Call["Call Site / Reference in Code"] --> RecCheck{"Receiver or Scope<br/>Resolved?"}

    RecCheck -->|"Exact AST definition in scope"| Proven["Tier 1: Proven<br/>(High confidence, direct match)"]
    RecCheck -->|"In-scope signature match"| Observed["Tier 2: Observed<br/>(Standard confidence, typed call)"]
    RecCheck -->|"Unqualified namesake match"| Ambiguous["Tier 3: Ambiguous Global<br/>(Flagged candidate, unverified)"]
    RecCheck -->|"External library / runtime global"| ExtGap["Explained Gap<br/>(Excluded external / std built-in)"]
    RecCheck -->|"Dynamic dispatch / unknown receiver"| UnresolvedGap["Unresolved Gap<br/>(NoNamesake or attributed gap)"]

    subgraph Envelopes["Query Result Envelope"]
        Result["Symbol / Impact Result"]
        Meta["Qualification Metadata:<br/>- confidence level<br/>- is_fresh (source + analyzer)<br/>- walk_incomplete (depth capped)<br/>- truncated / total (budget capped)<br/>- coverage_gaps count"]
    end

    Proven --> Result
    Observed --> Result
    Ambiguous --> Result
    ExtGap --> Meta
    UnresolvedGap --> Meta
    Result --- Meta
```

`status` verifies current source bytes and analyzer identity before reporting
freshness. Status reports nullable `source_freshness` and `analyzer_freshness`
independently: a parser-free reader can verify source bytes while leaving
analyzer compatibility unverified. Both must pass for overall `is_fresh`.
Query envelopes carry a `source_freshness` object: `fresh` is `true`/`false`
when verified against the working tree, or `null` with a `reason` when that
whole-tree check was not performed; changed source snippets are withheld with
a reason.

Calls with an explicit receiver no longer fall through to bare-name
`AmbiguousGlobal` fan-out; external/std receivers classify as explained gaps
instead of edges to every same-named method. `edge_confidence_mismatches` has
one owner (`Store::edge_confidence_mismatches`); CLI and IPC status both read
it.

Marker inventories publish their source, examined and total path counts,
completeness, and error counts beside bounded error samples. Git discovery
covers deep packages without a depth ceiling; non-Git discovery remains bounded
in depth, directories, frontier size, entries and cooperative elapsed time.
`*_computed` alone never proves completeness, and marker completeness does
not imply complete language or call-graph coverage.
See the [coverage and robustness audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/RELIABILITY_AUDIT_2026-09-09.md) for
current fixes, measured stress results, and remaining language/platform limits.
The [earlier reliability audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/RELIABILITY_AUDIT_2026-09-08.md) records the
previous binding and source-read repairs.

An incomplete query can have several independent causes:

- `truncated` means the output budget withheld known results. Increase
  `--budget` to display more; `total` still describes only what the walk reached.
- A depth limit in `walk_incomplete` means traversal stopped before exhausting
  the indexed graph. Increase `--depth` to explore further.
- Attribution warnings describe repository-wide unresolved sites, not a count
  of missing edges for the selected symbol. Known built-ins, runtime globals,
  and external imports are excluded using the recorded resolution breakdown.
  Callbacks, unknown receivers, and other unbound targets still qualify the
  answer. Older or inconsistent breakdowns report unknown coverage.

Impact, trace, affected tests, and the layers in composed answers retain these
coverage qualifications. Rebuilding refreshes stale source data; it does not
remove language limitations or make unresolved dynamic calls deterministic.

## Benchmark comparison

For the full per-tool breakdown, caveats, and methodology, see
[DevMap vs Orbit, CodeGraph, GitNexus, Graphify, Gortex, and codebase-memory-mcp](comparison.md).

<!-- BEGIN GENERATED: devmap-readme-benchmarks -->
**Short answer (separate dated sessions — do not mix numbers across sessions or corpora):**

- **2026-12-25: 11 local tools on `click`, `zap`, `ripgrep`, `zod` (min of 3 interleaved repetitions).** Lowest time by number of repositories: cold index: DevMap on 4; unchanged refresh: DevMap on 4; one-file edit: DevMap on 3, Gortex on 1; CLI symbol search: DevMap on 4; CLI callers: DevMap on 4; warm MCP search: Graphify on 4. Smallest store: Aider on 4. Raw data: [REPORT.md](../../benchmarks/results/competition/20261225-peer-stages/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261225-peer-stages/summary.json) · [provenance.json](../../benchmarks/results/competition/20261225-peer-stages/provenance.json).
- **2026-12-25: direct-caller F1 against compiler indexes of `click`, `zap`, `ripgrep`, `zod`, better of CLI and MCP:** CodeQL 1.000, CodeGraph 0.988, Serena 0.968 (1 of 120 symbols unverified), DevMap 0.949, Graphify 0.901, Gortex 0.901, codebase-memory-mcp 0.891, GitNexus 0.839. Raw data: [REPORT.md](../../benchmarks/results/competition/20261225-peer-accuracy/REPORT.md).
- **Latest Orbit session (2026-11-05, DevMap 0.2.5 schema 29 vs `orbit 0.163.0-38-g3d379c2`, 5 repositories, min of 5 interleaved reps):** Orbit beat DevMap 0.2.5 on **4/5 cold indexes** (1.7×–2.7× faster), **4/5 one-file edits** (1.3×–3.2× faster), **4/8 symbol queries** (median of 5), **5/5 store sizes** (3.4×–4.7× smaller), and **3/5 cold peak RSS** cells. DevMap 0.2.5 led **4/5 unchanged refreshes** (Orbit led `scholarlm` 0.17 s vs 0.34 s) and `scholarlm` cold index (7.39 s vs 10.70 s) and one-file edit (3.20 s vs 18.08 s). In the 2026-11-19 follow-up (4 repos), DevMap `290e355b` retired **2.3×–9.9×** Orbit's instructions on one-file edits. Sources: [REPORT.md](../../benchmarks/results/competition/20261105-orbit/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261105-orbit/summary.json) · [provenance.json](../../benchmarks/results/competition/20261105-orbit/provenance.json).

### Latest noise-gated six-tool latency

Session: `20261221-sixtool-latency` (2026-12-21, corpus: `devcouncil_scripts`, arms: `devmap`, `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`, A/A noise floor: calibrated (`mde_ms=87.2`, `mde_pct=20.49%`)). Raw data: [REPORT.md](../../benchmarks/results/competition/20261221-sixtool-latency/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261221-sixtool-latency/summary.json) · [latency.json](../../benchmarks/results/competition/20261221-sixtool-latency/latency.json).

| Arm comparison | Scenario | Delta (ms) | 95% CI (ms) | A/A Noise Floor (mde_ms) | Load gate | Verdict |
|---|---|---:|---:|---:|---|---|
| cbm vs devmap | `edit` | +9230.8 | [9085.0, 9473.1] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| cbm vs devmap | `restore` | +9281.4 | [9074.9, 9333.4] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| codegraph vs devmap | `edit` | +474.4 | [429.3, 488.2] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| codegraph vs devmap | `restore` | +554.8 | [529.1, 579.0] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| gitnexus vs devmap | `edit` | +14546.9 | [14441.6, 15466.6] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| gitnexus vs devmap | `restore` | — | — | 87.2 | passed (max 8, 0 rejected) | **unverified** (`insufficient_samples`) |
| gortex vs devmap | `edit` | — | — | 87.2 | passed (max 8, 0 rejected) | **unverified** (`insufficient_samples`) |
| gortex vs devmap | `restore` | — | — | 87.2 | passed (max 8, 0 rejected) | **unverified** (`insufficient_samples`) |
| graphify vs devmap | `edit` | +1856.1 | [1800.5, 1928.3] | 87.2 | passed (max 8, 0 rejected) | **slower** (`exceeds_noise_floor_and_ci`) |
| graphify vs devmap | `restore` | — | — | 87.2 | passed (max 8, 0 rejected) | **unverified** (`insufficient_samples`) |

*Skipped edit-capable peers (not installed on host):* `devmap_b`.

### Latest SCIP-verified caller accuracy

Session: `20261225-peer-accuracy` (2026-12-25, corpus: `click`, `zap`, `ripgrep`, `zod`, measured: `devmap`, `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`, `serena`, `aider`, `codeql`). Raw data: [REPORT.md](../../benchmarks/results/competition/20261225-peer-accuracy/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261225-peer-accuracy/summary.json) · [accuracy.json](../../benchmarks/results/competition/20261225-peer-accuracy/accuracy.json).

All repositories pooled. A symbol a tool refused, or answered in a shape the harness cannot read, is unverified and leaves that tool's score, so read F1 together with the last column.

| Tool | Transport | Precision | Recall | F1 | Unverified symbols |
|---|---|---:|---:|---:|---:|
| CodeQL | CLI | 1.000 | 1.000 | 1.000 | 0/120 |
| CodeGraph | CLI | 1.000 | 0.976 | 0.988 | 0/120 |
| CodeGraph | MCP | 1.000 | 0.976 | 0.988 | 0/120 |
| Serena | MCP | 1.000 | 0.937 | 0.968 | 1/120 |
| **DevMap** | CLI | 1.000 | 0.903 | 0.949 | 0/120 |
| **DevMap** | MCP | 1.000 | 0.903 | 0.949 | 0/120 |
| Graphify | MCP | 0.996 | 0.823 | 0.901 | 0/120 |
| Graphify | CLI | 0.996 | 0.822 | 0.901 | 1/120 |
| Gortex | CLI | 0.980 | 0.833 | 0.901 | 0/120 |
| Gortex | MCP | 0.980 | 0.833 | 0.901 | 0/120 |
| codebase-memory-mcp | CLI | 0.967 | 0.826 | 0.891 | 0/120 |
| codebase-memory-mcp | MCP | 0.967 | 0.826 | 0.891 | 0/120 |
| GitNexus | CLI | 0.995 | 0.726 | 0.839 | 0/120 |
| GitNexus | MCP | 0.995 | 0.726 | 0.839 | 0/120 |

By repository:

| Tool | Transport | Direct P / R / F1 | Namesake P / R / F1 | Interface P / R / F1 | Unverified cells |
|---|---|---|---|---|---:|
| Aider (click) | CLI | not supported | not supported | not supported | 0 |
| Aider (click) | MCP | not supported | not supported | not supported | 0 |
| codebase-memory-mcp (click) | CLI | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| codebase-memory-mcp (click) | MCP | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (click) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (click) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (click) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (click) | MCP | not supported | not supported | not supported | 0 |
| **DevMap** (click) | CLI | 1.000 / 0.959 / 0.979 | — (0 symbols) | — (0 symbols) | 0 |
| **DevMap** (click) | MCP | 1.000 / 0.959 / 0.979 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (click) | CLI | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (click) | MCP | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (click) | CLI | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (click) | MCP | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (click) | CLI | 1.000 / 0.750 / 0.857 | — (0 symbols) | — (0 symbols) | 1 |
| Graphify (click) | MCP | 1.000 / 0.755 / 0.860 | — (0 symbols) | — (0 symbols) | 0 |
| Serena (click) | CLI | not supported | not supported | not supported | 0 |
| Serena (click) | MCP | 1.000 / 0.750 / 0.857 | — (0 symbols) | — (0 symbols) | 1 |
| Aider (ripgrep) | CLI | not supported | not supported | not supported | 0 |
| Aider (ripgrep) | MCP | not supported | not supported | not supported | 0 |
| codebase-memory-mcp (ripgrep) | CLI | 0.903 / 0.915 / 0.909 | — (0 symbols) | — (0 symbols) | 0 |
| codebase-memory-mcp (ripgrep) | MCP | 0.903 / 0.915 / 0.909 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (ripgrep) | CLI | 1.000 / 0.915 / 0.956 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (ripgrep) | MCP | 1.000 / 0.915 / 0.956 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (ripgrep) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (ripgrep) | MCP | not supported | not supported | not supported | 0 |
| **DevMap** (ripgrep) | CLI | 1.000 / 0.634 / 0.776 | — (0 symbols) | — (0 symbols) | 0 |
| **DevMap** (ripgrep) | MCP | 1.000 / 0.634 / 0.776 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (ripgrep) | CLI | 0.977 / 0.592 / 0.737 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (ripgrep) | MCP | 0.977 / 0.592 / 0.737 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (ripgrep) | CLI | 0.956 / 0.915 / 0.935 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (ripgrep) | MCP | 0.956 / 0.915 / 0.935 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (ripgrep) | CLI | 0.975 / 0.549 / 0.703 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (ripgrep) | MCP | 0.975 / 0.549 / 0.703 | — (0 symbols) | — (0 symbols) | 0 |
| Serena (ripgrep) | CLI | not supported | not supported | not supported | 0 |
| Serena (ripgrep) | MCP | 1.000 / 0.915 / 0.956 | — (0 symbols) | — (0 symbols) | 0 |
| Aider (zap) | CLI | not supported | not supported | not supported | 0 |
| Aider (zap) | MCP | not supported | not supported | not supported | 0 |
| codebase-memory-mcp (zap) | CLI | 0.990 / 0.980 / 0.985 | — (0 symbols) | — (0 symbols) | 0 |
| codebase-memory-mcp (zap) | MCP | 0.990 / 0.980 / 0.985 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (zap) | CLI | 1.000 / 0.990 / 0.995 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (zap) | MCP | 1.000 / 0.990 / 0.995 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (zap) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (zap) | MCP | not supported | not supported | not supported | 0 |
| **DevMap** (zap) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| **DevMap** (zap) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (zap) | CLI | 1.000 / 0.918 / 0.957 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (zap) | MCP | 1.000 / 0.918 / 0.957 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (zap) | CLI | 0.980 / 1.000 / 0.990 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (zap) | MCP | 0.980 / 1.000 / 0.990 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (zap) | CLI | 1.000 / 0.929 / 0.963 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (zap) | MCP | 1.000 / 0.929 / 0.963 | — (0 symbols) | — (0 symbols) | 0 |
| Serena (zap) | CLI | not supported | not supported | not supported | 0 |
| Serena (zap) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| Aider (zod) | CLI | not supported | not supported | not supported | 0 |
| Aider (zod) | MCP | not supported | not supported | not supported | 0 |
| codebase-memory-mcp (zod) | CLI | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| codebase-memory-mcp (zod) | MCP | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (zod) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeGraph (zod) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (zod) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| CodeQL (zod) | MCP | not supported | not supported | not supported | 0 |
| **DevMap** (zod) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| **DevMap** (zod) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (zod) | CLI | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| GitNexus (zod) | MCP | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (zod) | CLI | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| Gortex (zod) | MCP | 1.000 / 0.571 / 0.727 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (zod) | CLI | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| Graphify (zod) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |
| Serena (zod) | CLI | not supported | not supported | not supported | 0 |
| Serena (zod) | MCP | 1.000 / 1.000 / 1.000 | — (0 symbols) | — (0 symbols) | 0 |

*Peers not asked in this run:* `scip`, `semgrep`.

### Latest Orbit session: DevMap 0.2.5 vs Orbit (2026-11-05)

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

### One-file edit instruction retirement (2026-11-19)

Session: `20261119-orbit` (2026-11-19, Apple M5 Pro 18 cores 64 GB macOS 27.2 (shared; load1 20-81 during run)). Wall times in this session were load-skewed (load1 20–81) and are not comparable to `20261105-orbit`; retired instruction counts are load-independent. DevMap `290e355b` retired **2.3×–9.9×** Orbit's instructions on one-file edits across the 4 tested repos. Raw data: [REPORT.md](../../benchmarks/results/competition/20261119-orbit/REPORT.md) · [summary.json](../../benchmarks/results/competition/20261119-orbit/summary.json) · [provenance.json](../../benchmarks/results/competition/20261119-orbit/provenance.json).

| Repo | DevMap `290e355b` (min / med / max) | DevMap schema 29 (min / med / max) | Orbit (min / med / max) | `290e355b` / Orbit | s29 / Orbit |
|---|---:|---:|---:|---:|---:|
| DevPrism | 7.75 / 7.81 / 7.89 B | 10.96 / 11.07 / 11.12 B | 2.57 / 2.76 / 2.97 B | **3.0×** | 4.3× |
| DevCouncil | 29.00 / 30.07 / 30.46 B | 45.63 / 47.08 / 47.38 B | 5.37 / 5.53 / 5.85 B | **5.4×** | 8.5× |
| GitPulse | 55.48 / 56.95 / 57.76 B | 86.66 / 87.74 / 88.28 B | 5.60 / 5.62 / 7.92 B | **9.9×** | 15.5× |
| orbit-knowledge-graph | 23.94 / 23.98 / 24.86 B | 35.68 / 35.84 / 36.88 B | 10.64 / 10.73 / 14.81 B | **2.3×** | 3.4× |
<!-- END GENERATED: devmap-readme-benchmarks -->

<!-- BEGIN GENERATED: devmap-readme-v022-ab -->
> **Pre-gate historical baseline:** Recorded before A/A noise-floor calibration and SCIP-verified caller accuracy gates; treat as descriptive historical context rather than a noise-gated verdict.

**Historical v0.2.2 headlines (`20260914-v0.2.2`, 2026-09-14):** In the controlled same-session v0.2.1 → v0.2.2 A/B, cold indexing was **1.14–1.40× faster**, `scholarlm`'s one-file edit **1.37× faster**, and the store was **16–19% smaller** for an **identical** extracted graph on all 4 corpora — while **query latency and caller accuracy were unchanged** (every query A/B cell fell within measurement spread, showing that apparent cross-report query speedups came from campaign conditions). Against those gains sit one measured regression (`DevPrism`'s unchanged refresh (+12.5%, ~5 ms)) and two areas where DevMap did not lead: Graphify used less cold peak RSS on `scholarlm` (1458 MiB vs 1725 MiB), and CodeGraph won one-file edits on **4/4 corpora**. Sources: [REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md) · [summary.json](../../benchmarks/results/competition/20260914-v0.2.2/summary.json) · [comparison.json](../../benchmarks/results/competition/20260914-v0.2.2/comparison.json) · [ab-measurements.jsonl](../../benchmarks/results/competition/20260914-v0.2.2/ab-measurements.jsonl) · [query-ab.jsonl](../../benchmarks/results/competition/20260914-v0.2.2/query-ab.jsonl).
<!-- END GENERATED: devmap-readme-v022-ab -->

**Competitors:** In the September 2026 runs (DevMap 0.2.1–0.2.2, five
hand-inspected caller pairs), CBM also returned all five pairs. Graphify had
the smallest measured store. Gortex returned four pairs by default and
five with explicit lower-confidence inclusion; exact-ID lookups proved
deletion after capped fuzzy searches were inconclusive. GitNexus again kept
a deleted probe across two ordinary refreshes; a forced rebuild cleared it.
Graphify, GitNexus, and CodeGraph missed both inspected Rust test callers.

**Build comparison:** the separate alternating control in
[20260913-48cd3c7/REPORT.md](../../benchmarks/results/competition/20260913-48cd3c7/REPORT.md)
compared `48cd3c7` against the preserved `506a617` executable across cold,
unchanged-refresh, and edited runs. All three timing ranges overlapped; those
small pre-gate samples do not establish a general regression or improvement.
Both builds passed the selected definitions, caller pairs, and edit/removal
controls, and produced an **identical** cold graph on that corpus — 857 files,
10,193 symbols, 33,789 edges, and the same per-language resolution breakdown —
so the 49 intervening commits did not change what was extracted from this
workload. That is a statement about this corpus, not about the changed
extractors in general. Keep those control samples separate from the competitor
medians above.

Graphify used AST-only extraction with clustering disabled. Gortex's cold
figure is its resident daemon's query-ready log gate (n=1; query-ready and
enrichment timestamps are recorded in
[20260914-v0.2.2/REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md)),
and its queries use a resident daemon; the other measured interfaces were
standalone CLIs. CBM's standalone CLI query timings do not measure its
persistent MCP engine. Native filters, output scope, index formats, and sampled
RSS differ.

The report retains per-tool positives and negatives, complete timing ranges,
raw outputs, memory/storage, coverage warnings, and inferred follow-up work.
No product test suite, hosted inference, UI, persistent-MCP parity, or broad
language-accuracy qualification was run for the build-48cd3c7 follow-up above.
That run's old dirty binary lacks its exact source patch; its new binary was
hash-verified but not rebuilt during it.

## Install

No-checkout install (verified: succeeds without a local clone; cold build ~1–2
minutes depending on the machine, because every tree-sitter grammar compiles):

```bash
cargo install --git https://github.com/bharathvbcr/DevCouncil --tag vX.Y.Z --locked devmap-cli  # vX.Y.Z: a release tag
```

From a checkout of this tree:

```bash
cargo install --path rust/devmap-cli --locked --force
```

That puts `devmap` on `PATH` via `~/.cargo/bin` (what GUI apps such as Waylode
search when they lack a shell profile). `--locked` keeps the tree's
`Cargo.lock`; `--force` refreshes an earlier install. Requires a Rust toolchain.

Or build in place — the binary lands at `rust/target/release/devmap`:

```bash
cargo build --release --manifest-path rust/Cargo.toml
```

Requires a Rust toolchain. Nothing else: the grammars are compiled in, and the
HTML view embeds its own renderer.

Prebuilt binaries (when a version tag is pushed) land on GitHub Releases for
`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`, and
`x86_64-pc-windows-msvc`, each with a `.sha256` checksum. A failed Windows build
fails the release rather than omitting that target.

### Version contract

`devmap --version` prints the crate version and the store / code-graph schema
numbers the binary reads. Hosts that shell out for build / status / preview
should treat a missing binary and a schema mismatch as distinct failures — never
as an empty “all clear”.

Prefer `devmap doctor --json` for machine verification: it emits
`schema_version`, `expected_schema_version`, `code_graph_schema_version`,
`linked_grammar_count`, and `store_path` as one JSON object, so a host does not
need to scrape `--version` prose.
## Use

### Index

```bash
devmap build .              # cold or incremental, decided by content hash
devmap build . --full       # ignore the caches and re-parse everything
devmap build . --manifest   # also write repo_map.json and code_graph.json
devmap status               # generation, node/edge counts, freshness
```

`--full` re-parses every source and writes a full generation. Over an index that
was not made in this checkout (`devmap status --json` has `index_origin`) it makes
a new store and replaces the old one, so generations count from 1 again and
`devmap history` starts over. `--verify-rows` is
its cheap half: it keeps incremental extraction and only re-derives the validity
of every stored edge. `--force` is a different flag: it needs `--manifest` and
replaces a repo map or code graph written by another schema or tool; it does not
widen the rebuild.

Ctrl-C stops a build. The first interrupt makes it return at the next file with
nothing committed and exit **130**. A second interrupt, or one that arrives after
extraction has finished and the build is persisting, exits 130 immediately. The
serial retry of budget-refused files is covered too, so a long retry no longer
needs a second kill. A build cancelled during extraction commits no generation.

State lives in `.devmap/` by default. See **Where state lives** below.
Linked worktrees can also use stacked delta indexing (`devmap seed --stacked`,
writing `stack_lease.json` + `delta.sqlite` over the lane's own clone of a base
published under `<common_git_dir>/devmap/bases/`;
`devmap paths --json` reports `stack_lease_path` and `stacked_exists`). Each
stacked seed then runs a bounded collection of that cache (at most 16 removals
or 2 s, reported as `bases_gc`; `--no-gc-bases` skips it): superseded
generations, every entry of a donor checkout that is gone, entries past 7 days
or a 1 GiB total, and `.stage-*` directories whose publisher is gone (or that
are older than 15 minutes). It runs under the bases lock every publisher holds,
so it never meets a publish in flight, and no lease names a shared entry.
`devmap seed --gc-bases` runs the same rules with a larger bound. Remote
store/CSR bundles can be packed, verified, or pushed/pulled via Waylode Relay
with `devmap cache pack|unpack|status|push|pull`.

For a fresh checkout or linked worktree, run `devmap paths --json` to find
the resolved database and `repo_map` paths, then `devmap status --json` to
inspect readiness. Generated state is local to a worktree and is not copied
by Git. A missing store is an uninitialized checkout, not an empty graph.
Run `devmap build --manifest` to create both the database and exported maps;
use the same command to restore a missing map beside an existing database.
Read-only discovery never creates or copies state from another worktree.
See the [state-discovery audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/STATE_DISCOVERY_AUDIT_2026-09-09.md) for
reproduced failures, regression evidence, and qualification limits.

```mermaid
flowchart LR
    subgraph GitRepo["Git Repository"]
        RootWorktree["Main Worktree (.git/)"]
        AgentLaneA["Worktree / Agent Lane A"]
        AgentLaneB["Worktree / Agent Lane B"]
    end

    subgraph StateA["Lane A State (.devmap/)"]
        DB_A[("devmap.sqlite (Lane A)")]
        Map_A["repo_map.json"]
    end

    subgraph StateB["Lane B State (.devmap/)"]
        DB_B[("devmap.sqlite (Lane B)")]
        Map_B["repo_map.json"]
    end

    AgentLaneA --> DB_A
    AgentLaneA --> Map_A
    AgentLaneB --> DB_B
    AgentLaneB --> Map_B

    DB_A -.->|"Independent builds<br/>No database sharing"| DB_B
```

Default discovery also skips `testdata/` directory segments, the
`vendor/grammars/` prefix, and sources over the 1 MiB ceiling (they are not
charged as coverage loss). Extend the skip list with
`DEVMAP_INDEX_EXCLUDES` (comma-separated repo-relative prefixes).

When a repository argument is omitted, builds, rendering, and queries agree
on the nearest Git worktree root, including from a subdirectory. Explicit
paths retain their scope: `devmap build .` deliberately indexes the current
directory. Outside Git, omitted roots use the current directory.

Finite commands now share a command-specific loader: search follows a thread,
impact traces ripples, status takes a pulse, and repair mends the map. Their
orbit is indeterminate; it does not imply measured progress. Interactive result
details retain their full counts and coverage disclosures, with numeric accents
and a completion card. Protocols, raw exports, and generated configuration opt
out of decoration.

Interactive builds show a pulsing five-node trail, the active operation (including
writer-lock waits), and elapsed stage time. The first frame appears immediately;
subsequent frames refresh at most every 80 ms. There is no artificial minimum
build duration. Phases move from “Reading the terrain” to “Connecting the dots,”
“Finding the patterns,” “Saving your map,” and, when requested, “Packing the
essentials.” Completed phases leave a compact trail after 150 ms of work. Reading and
extraction show measured file counts and a phase percentage once their total is
known. Wider terminals also show throughput and an approximate phase ETA after
at least ten files and one second of measured work. The node trail is not an
overall percentage: resolving and writing have different costs.

An interactive completion card shows generation, elapsed time, file/symbol/edge counts,
added/changed/removed sources and actual cache hits. Unchanged builds report the
current generation once under “Already mapped.” Details wrap to the terminal
width without dropping counts or coverage disclosures. Redirected output and
`--progress never` retain the compact plain report. `--verbose` retains phase, reclaim and resolution
details and enables debug tracing; coverage refusals and reclaim failures remain visible by default.
Requested consumer artifacts must finish before completion is announced.

```bash
devmap build . --progress auto     # animated on interactive stderr (default)
devmap build . --progress always   # also show plain progress in redirected logs
devmap build . --progress never    # suppress progress; diagnostics still appear
devmap build . --verbose           # include phase and resolution details
devmap build . --json              # JSON only on stdout, including stage timings
```

`--json --progress always` keeps JSON on stdout and progress on stderr. Live
rows adapt to terminal width; `TERM=dumb` uses plain lines and Windows uses
ASCII plain lines. `NO_COLOR=1` disables color. Non-UTF-8 locales use ASCII progress. Redirected
output never contains progress animation escapes. Paths and diagnostics escape
terminal control characters.

Progress output has a bounded queue and shutdown. A paused, full or disconnected
stderr cannot hold the command result on a separate stdout pipe. Server tracing
uses the same bounded diagnostic channel, so a full stderr cannot stop MCP HTTP
startup or request handling. Primary result
output still follows ordinary stdout backpressure, after releasing the build's
writer lock. `progress_output` in JSON
reports failed writes, dropped updates, and retained/omitted diagnostics; a
successful write means the stream accepted the bytes, not that a person saw
them. Human summaries disclose incomplete progress output too.

JSON `file_progress` carries scan and extraction counters plus source deltas.
An extraction value of `null` means it was skipped; zero cache hits means it ran
without a hit. Removed sources are absent from the readable scan compared with
the previous generation; discovery refusals are counted separately. See
[PROGRESS_AUDIT.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/PROGRESS_AUDIT.md) for verification evidence and platform limits.

Runtime failures include `diagnostic_context` in JSON and a `DevMap context:`
line on stderr: command, binary/version, PID, timestamp, repository root, selected
database, elapsed time, and the active build stage (null before a stage begins).
Non-UTF-8 paths are marked as lossy display strings. Query text, preview buffers,
and environment variables are excluded from this context. Build errors retain
their cause chain, phase timings, and progress-delivery receipt. Other runtime
errors carry the same bounded diagnostic-delivery receipt. `doctor` and `paths`
inspect binary paths and identity without executing configured or discovered
programs. The current process reports its compiled version; external versions
remain unavailable, with skipped execution explained in `probe_error`. An
unavailable version is not evidence that two installations match. See
[SECURITY_BOUNDARIES.md](../SECURITY_BOUNDARIES.md) for the execution and source
access contracts.

If SQLite full-text search index shadow tables are corrupted, `status` reports
`query_ready: false` and `search_index_damaged: true` with the corruption finding.
`build` performs a pre-write readable probe; if damaged, it refuses and provides the
exact path and remediation instructions (move/delete and rebuild) rather than exiting 0.
When resolution ambiguity limits are reached on large trees (e.g. Linux kernel scale),
candidate lists degrade gracefully per list, marking exported maps partial (`partial: true`)
with named reasons rather than aborting.
See [CLI_PRESENTATION_AUDIT.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/CLI_PRESENTATION_AUDIT.md) for the command-wide
audit and verification limits.

To capture a diagnosable build while keeping machine output separate:

```bash
devmap build . --json --progress always --verbose > /tmp/devmap-report.json 2> /tmp/devmap.log
```

These are caller-selected output files; the CLI does not keep an automatic log
history. Waylode's **Code → Map → Copy DevMap logs** combines its captured CLI
diagnostics with the panel state and its existing rotating logs.

### Ask

| Command | Answers |
|---|---|
| `devmap explore <query>` | Definitions, source, callers, callees and blast radius — one call |
| `devmap search <query>` | Symbols by name (add `--semantic` to rank by similarity) |
| `devmap impact <target>` | What a change here reaches |
| `devmap deps <file>` | What this file depends on |
| `devmap trace <a> <b>` | A path between two symbols |
| `devmap neighbors <targets…>` | Callers and callees for several targets at once |
| `devmap affected <targets…>` | Files holding tests the change reaches, nearest first — test-path files, and runner-invoked tests (`#[test]`, pytest `test_*`, JUnit `@Test`) beside the code. For Rust, `affected` and `blast` also add a changed file's inline tests and the integration test targets of the workspace binaries built from it, each with a `reason` |
| `devmap dead` | Dead-symbol candidates: confident vs unconfirmed, each with reason and site evidence, plus what was never examined |
| `devmap clones` | Duplicated and structurally similar bodies |
| `devmap doc-drift [PATH…]` | Markdown references to code that no longer exists or has moved — see below |
| `devmap preview --file f --content -` | What an *unsaved* edit would break |
| `devmap savings` | What the index cost against reading the files |
| `devmap cypher '<query>'` | A small openCypher subset over the graph |
| `devmap pdg <file>` | Control/data dependency graph per function (Python) |
| `devmap routes` | HTTP routes, their handlers, and the clients that call them |
| `devmap shape-check` | Keys a handler returns against the keys its callers read |
| `devmap api-impact <route>` | What changing one route reaches, with a risk band |
| `devmap ast <query>` | Symbols by kind, language and name, with an exact total |
| `devmap export` | The graph as GraphML, for Gephi, yEd, Cytoscape or networkx |
| `devmap blast [--since <rev>] [--at <loc>]` | Forward change impact: downstream symbols, files, modules, and tests |
| `devmap suspects <symptom> --since <rev>` | Backward regression: which commits caused this failure |

`devmap doc-drift [PATH…] [--exclude PREFIX]… [--budget N]` is a deterministic report, no model,
of Markdown that names code which is gone or has moved. It reads the indexed Markdown files (or
the PATHs given: files or directory prefixes) and resolves three kinds of reference against the
latest generation and the working tree: links `[text](target)` and `[x]: target` definitions
(missing file, `#L10` past the end of the file, `#heading` no heading produces, a symbol named in
the link text that no longer lives in the target — `symbol_moved` with the current files, or
`missing_symbol`), backticked paths such as `src/lib.rs:12-30` (`missing_file`,
`line_out_of_range`), and symbol-shaped backticked names such as `VerifyTask`, `run()` or
`Store::latest_file` (`missing_symbol`). Fenced and indented code and HTML comments are not
scanned. Precision beats recall: plain words, ALL_CAPS, flags, bare file names, URLs, absolute and
home paths, generated paths (`tmp/`, `target/`, tool dot-directories, `.log`), paths whose first
directory is not in this tree, and names that appear as a word in some source file although the
index defines no symbol of that name (enum variants, fields, config keys) are counted under
`skipped` with a reason and never reported. `--json` and the `devmap_doc_drift` MCP tool carry
`docs_scanned`, `references`, `checked` and `skipped` counts and `findings`
(`doc`, `line`, `kind`, `reference`, `detail`, `current_locations`), with the usual
`shown`/`hidden`/`total`/`truncated`. `available: false` means no generation exists and nothing was
checked; an empty `findings` list is clean only when `walk_incomplete` is absent. The exit status
is 0 with findings: it is a report. Documents the index never read (over the size limit,
ignored) are not scanned, and secret paths are never opened (judged after symlinks are
resolved; a link that leaves the repository is `outside_repo` and never stat'd past).

What the report cannot see, each surfaced as a `skipped` count rather than hidden:

- A name that survives in a comment or a string suppresses `missing_symbol`
  (`defined_outside_symbol_index`): a deleted function still mentioned in a comment goes
  unreported.
- `qualifier_unmatched` hides references to a renamed owner: `OldType::method` is not reported
  while `method` exists under another type.
- `external_qualifier`: `serde_json::Value`, `tokio::spawn` — a qualifier the repository's own
  manifests declare (`Cargo.toml` dependency tables including `name.workspace = true` and
  renamed `package =`, `go.mod` requires, `package.json` dependencies, read only from indexed
  files; a malformed one is named in `walk_incomplete`) or a standard root listed in the code.
  Compared as written, `-` as `_`: `Store` is not the `store` crate. A path dependency, a local
  `replace`, a `file:`/`workspace:` package, or a name that is a symbol, directory, file stem or
  crate of this repository is never external, even if a dependency or a standard root shares
  the name. A qualifier nothing declares and nothing defines (`oldmod::run_task`) is a vanished
  module and is reported as `missing_symbol`.
- A target path written with backslashes is `backslash_path`: never resolved, on any platform.
- Symlinks are resolved the way the operating system does, a component at a time with `..`
  applying to the physical directory a link led to. Leaving the repository (or 40 links) is
  `outside_repo` with nothing past it examined, so the report cannot tell a host path that
  exists from one that does not; inside, a missing component, a dangling link included, is
  `missing_file`.
- A path whose spelling differs from the on-disk entry only in case (`guide.md` for
  `GUIDE.md`) is `missing_file` with the on-disk spelling in its detail, on case-sensitive and
  case-insensitive file systems alike (each component is checked against its directory's
  entries, up to 20 000 per directory; a directory past the cap is named in `walk_incomplete`
  and counted as `skipped.spelling_unchecked`). A difference in Unicode normalisation only is
  not case: it is reported only when some entry equals the reference ignoring case.
- A dependency on a sibling npm or yarn workspace member (a package whose `name` some
  `package.json` in the repository gives) is the repository's own even when declared by plain
  version. `crate::`, `self::` and `super::` paths are the repository's own: the relative root
  is dropped and the rest is checked like any qualified name (`self.x` and `Self::x` stay
  skipped).
- A heading that cannot be rendered within bounds (a long link destination, a tag too long to
  close) makes that document's anchors incomplete: `anchor_target_unscanned`, not a wrong slug.
- A directive counts only on a prose line: not fenced, not indented code, not inside an HTML
  comment.
- Links and spans differ on a missing top-level directory: `[x](oldpkg/main.go)` is
  `missing_file`, `` `oldpkg/main.go` `` is `unrooted_path`, because a span's root is ambiguous.
- `docs/archive/` is excluded by default (`default_excludes`, `docs_excluded_by_default` and a
  plain `scope_note` in the report, and a `note:` line in the text output): an empty findings
  list then covers only the scanned documents, with the excluded count beside it. It is not a
  `walk_incomplete` reason. Name a path inside it, or pass `--no-default-excludes` /
  `default_excludes: false`.
- A document opts out deliberately with a whole-line comment outside a fence:
  `<!-- devmap:doc-drift ignore-next-line -->` or `<!-- devmap:doc-drift ignore-file -->`; what
  it hid is `skipped.ignored_by_comment`.

Heading anchors follow github-slugger (emphasis, entities, inline code and links reduced to text;
a taken `-N` suffix is skipped; `id`/`name` attributes count; headings in blockquotes and list
items count). A target with a line too long to scan makes a missing anchor
`anchor_target_unscanned`, not a finding. Extraction is linear and cancellable; the unindexed-name
word search reads at most 64 MiB and says when it was cut; the finding cap keeps the first 10 000
by document and line.

```mermaid
flowchart TD
    Query["Target Symbol, File or Revision"] --> Dispatcher{"devmap Query Command"}

    Dispatcher -->|"explore <sym>"| Explore["Explore Neighborhood<br/>- Definitions & Spans<br/>- Direct Callers & Callees<br/>- Immediate Blast Radius"]
    Dispatcher -->|"impact <file>"| Impact["Impact Analysis<br/>- Downstream Dependencies<br/>- Transitive Inbound Callers<br/>- Structural Blast Radius"]
    Dispatcher -->|"affected <file>"| Affected["Affected Tests<br/>- Reverse Graph Traversal<br/>- Nearest Test Files First<br/>- Candidate Verification Suite"]
    Dispatcher -->|"blast --since <rev>"| Blast["Forward Change Impact<br/>- Inbound Call Edge Fan-Out<br/>- Downstream Symbols & Files<br/>- Affected Test Candidates"]
    Dispatcher -->|"suspects <sym> --since <rev>"| Suspects["Backward Root Cause<br/>- Outbound Dependency Cone<br/>- Blamed Commits in Window<br/>- Byte Span Joining"]
    Dispatcher -->|"trace <a> <b>"| Trace["Shortest Path Trace<br/>- Call & Import Chains<br/>- Directional Edge Steps"]
    Dispatcher -->|"dead"| Dead["Liveness Candidates<br/>- Confident Dead (zero callers)<br/>- Unconfirmed (ambiguous callers)<br/>- Excludes NoNamesake Gaps"]

    Explore --> GraphStore[("devmap.sqlite<br/>Canonical Graph")]
    Impact --> GraphStore
    Affected --> GraphStore
    Blast --> GraphStore
    Suspects --> GraphStore
    Trace --> GraphStore
    Dead --> GraphStore

    GraphStore --> BoundsCheck{"Budget & Depth<br/>Limits Checked?"}
    BoundsCheck -->|"Within depth & budget"| FullAnswer["Complete Query Answer<br/>(walk_incomplete: false)"]
    BoundsCheck -->|"Hit budget / depth ceiling"| BoundedAnswer["Bounded Query Answer<br/>(truncated: true, walk_incomplete: true)"]
```

Add `--json` to any of them for a machine-readable answer — on either side of
the subcommand.

`cypher` supports one shape:

```
MATCH (a)-[r:calls|imports|…]->(b) WHERE … RETURN a, b LIMIT n
```

with `contains(a.name, '…')` and `starts with(b.path, '…')` joined by `AND`.
Anything outside it is **refused rather than widened** — a `WHERE` term it
cannot evaluate would otherwise return every row in the graph under a successful
status, and a relationship name the graph cannot emit would return zero rows
that read as "nothing matches" rather than "that name cannot match". Refusals
exit non-zero, so a script can tell "not run" from "matched nothing".

A relationship row carries the edge's `confidence` (`extracted`, `inferred` or
`ambiguous`), its `resolution_kind` (the evidence tier the confidence rests on)
and its `resolution_source` (`stored`, or `reconstructed` when the generation
predates the column and the tier is a labelled guess). Text output prints the
confidence after each edge: `a  -[calls]->  b  [extracted]`.

### Dependence and taint

```bash
devmap pdg src/handlers.py           # CFG + data dependencies, per function
devmap pdg src/handlers.py --taint   # only functions reaching a sink
```

Intra-procedural: a closure's body is its own graph, not part of its enclosing
function's control flow. Python only — that is the language the analysis this
replaces covered, and claiming a language whose statement tree nothing produces
would return an empty result that reads as *this file has no control flow*.
Every other language is refused by name.

A file the grammar cannot fully read is not an empty one. `--json` carries
`parse` (`ok`, `partial` or `failed`), `complete`, and `skipped`: each syntax
error region, each function refused because it contains one (it is never built
from what survived), and each function nested past the 64-level cap.
`skipped_total` is the real count when the list is capped. `total` counts the
graphs built, and is the file's function count only when `complete` is true.

A reported sink is evidence. **Its absence is not a safety claim** — the sink
patterns are a heuristic list of well-known ones, and the analysis has no scope
resolution, no alias tracking and no cross-function reasoning.

### Routes

```bash
devmap routes .                       # every route, its handler, its callers
devmap shape-check .                  # where producer and consumer disagree
devmap api-impact /api/users/{id} .   # blast radius for one route
```

Routes come from the graph's route nodes — one per `@app.get` / `@app.route` /
`router.post` the extractor found, keyed `file::VERB path` and carrying the
framework — with the resolver's `routes_to` edges attaching handlers. One row
per declaration: three files here declare `GET /health`, and they are three
routes with three files and two frameworks, not one row claiming both. A route
whose handler never bound is still reported, with no handler, because "nothing
in this index serves it" is an answer. A generation built before route nodes
existed has only the edges, and is still read: those routes carry no framework
and are counted separately. Client call sites come from
a **pattern scan** — `fetch`, `axios`, `requests`, `httpx` — over the files the
graph names, so a `fetch` inside a comment is a hit and a caller built from a
computed URL is not. Every site is labelled `evidence: "regex"`.

The scan is bounded (`--max-files`, `--max-file-bytes`) and reports itself:
`files_read`, `files_skipped_budget`, `files_over_size`, `files_unreadable`, and
a `complete` flag. **This is what the risk band is built on.** A route with no
caller found is `none_observed` when the scan finished and `unknown` when it did
not — never a band that reads as "safe to change", because absence from an
unfinished, pattern-based search is not evidence of no caller. It is also
`unknown` when the scan finished but the generation's analysis was partial,
timed out or unreadable: the routes and handlers come from that generation, and
`risk_reason` names which. In a stacked lane that analysis is the one recomputed
over the base plus the lane's synced edits, and edits the delta has not ingested
yet make the band `unknown` as well. `scope` says what
`complete` covers: the files the graph names, not the whole working tree.

`middleware` is read where a producer exists — Express (`X.use(...)` registered
earlier on the same router, mount paths honoured, plus the arguments between
path and handler) and Go routers (chi, gin, echo, gorilla/mux, net/http: `r.Use`,
chi's `.With(...)`, and `Group`/`With` derivations). Router-level entries are
lexical: a `Use` covers the routes after it in its own block, so a chi
`r.Group(func(r chi.Router) { r.Use(auth) ... })` does not leak `auth` onto the
routes after the group. Each entry carries its `expression`, its `scope`
(`router` or `route`) and `symbol.resolution`: `id` when a `registers` edge
binds it to a repository symbol, `unbound` when it names one the resolver could
not place or an external package (the unresolved ledger says which),
`anonymous` for an inline function. Flask, FastAPI, Django and Axum routes have
no producer, and their `middleware` is `null` — unknown, never `[]`, which would
claim the route has none. `framework` is `null` only on a route recovered from
an edge with no route node. `capabilities` carries `route_nodes`,
`routes_without_a_route_node`, `routes_with_middleware` and
`routes_without_middleware_producer` beside the availability flags, so a null
can be told apart from an empty one.

Go routes are recorded under their own path: a gin `Group("/v1")` or chi
`Route("/api", ...)` prefix is not applied, as an Express route on a mounted
router is not. Middleware applied by wrapping a handler in a call
(`mux.Handle("/x", auth(h))`) has no registration to read and is not reported.

### See

```bash
devmap html .                          # files and their imports → .devmap/graph.html
devmap html . --level symbols          # symbols and their calls
devmap html . --max-nodes 4000         # widen the cap
devmap map-html .                      # subsystems, coloured by language
```

`html` draws the code graph; `map-html` draws the subsystem map from
`repo_map.json`, colouring each node by its dominant language in GitHub
Linguist's own palette and carrying the coverage the map does *not* have —
subsystems are a selected set, not a partition. Both use the shared code-map
renderer (below), so they look and behave like Waylode's Map section.

`map-html` reads the resolved state directory's `repo_map.json` and writes
`map.html` beside it, honoring `.devmap/`, legacy `.devcouncil/`, and
`DEVMAP_HOME` consistently with the builder. Explicit `--input` and `--output`
paths remain relative to the selected repository root unless absolute.
Input uses the host artifact reader: it must be a regular, non-symlink file,
valid repository-map JSON, and at most 128 MiB. Refused input never creates
or replaces the preview.

Both HTML views offer **Hide notes & Markdown**. The code graph hides note and
document nodes (including symbols owned by Markdown files) and their edges.
The subsystem map hides an area only when all its attributed files are
documentation; mixed areas and areas without indexed files stay visible. The
control is off by default and filters only the loaded view, preserving index
coverage and cap counts. Regenerate existing HTML to get the new control; use
`devmap map-html . --force` to replace a preview whose map fingerprint is unchanged.

One self-contained HTML file. It opens from a `file://` URL on a machine with no
network and no package manager, because the page script and styles are
embedded. The page never makes a request of its own.

The view is capped — a layout over 12,000 nodes is a hairball — so nodes are
ranked by degree and the most connected survive. The cap is
never silent: the page header reads `1,000 of 12,103 nodes`, and the same two
numbers ride in `--json`.

### The shared code-map package

Both pages are one TypeScript package, `rust/devmap-query/assets/code-map/`,
which DevCouncil owns and Waylode (formerly GitPulse) vendors (its `scripts/vendor-crates.mjs`
copies `src`, `build.rs` and `assets`, so the same files appear under
`src-tauri/vendored/devmap-query/assets/code-map/`). The modules under `src/`
(layout, filtering, trace, globe, area tree, canvas renderer) take no DOM and no
Bun API, use extensionless relative imports, and take their theme and language
palette as injected values, so Waylode imports them as they are. `src/page/` is
the DOM shell (vanilla TypeScript, no framework) and is the only part that
touches `document`.

- **Build.** `npm run build:code-map` bundles `src/page/entry.ts` with Bun's
  built-in bundler into `rust/devmap-query/assets/code-map.js.bundle`, which
  `viz::render_html` and `map_preview::render_map_preview_html` inline through
  one entry point (`page.rs`). The `.bundle` suffix keeps DevMap from parsing
  the minified file. There are no npm dependencies.
- **Drift.** `npm run check:code-map` rebuilds to a temp path and byte-compares
  with the checked-in bundle, and refuses to run on a Bun other than the one in
  `.bun-version`. CI runs it, installing Bun with `oven-sh/setup-bun` pinned to a
  commit; `npm run ci:local` runs it too.
- **Tests.** `npm run test:code-map` runs `bun test` over `tests/`.
- **Types.** Bun does not type-check. The gate is Waylode's `svelte-check` /
  `tsc` over its vendored copy. The test files import `bun:test`, so a consumer's
  tsconfig should include `assets/code-map/src` and not `assets/code-map/tests`
  (or map `bun:test` to its own runner, as the tests use only `describe`, `it`
  and `expect`).
- **Pages.** The Rust side only embeds the payload (escaped for a raw-text
  script: `<`, `>` and `&` as `\u` escapes) and the bundle. Every name from the
  repository reaches the DOM as a text node, so a file called
  `<img onerror=...>` is inert; a real-browser test
  (`tests/support/page_probe.cjs`, run by the ignored
  `repository_labels_stay_inert_in_a_real_browser`) pins that.

### Structural search

```bash
devmap ast handler --kind Function --language rust
devmap ast --facets              # the kinds and languages this index holds
```

`search` ranks by name relevance and budgets its answer; `ast` enumerates
everything matching a filter and reports the **exact** total, so a page of 3 out
of 309 says so. A filter naming a kind or language the generation does not hold
is reported by name rather than answered as zero — a typo and a genuine
no-match need different reactions.

Every hit carries the extraction that produced it —
`TreeSitter { grammar: "rust", grammar_version: 14 }`, `RegexFallback`,
`Unavailable { requested_language: "powershell" }` — because a pattern-matched
symbol and a parsed one are different claims.

### Export

`--out -` writes only GraphML. Combining it with `--json` is rejected before
export work; use an output file when requesting a JSON receipt.

```bash
devmap export .                 # -> .devmap/graph.graphml
devmap export . --out -         # stdout
```

Attributed GraphML: node kind, path, area, community, language, line and the
dead/unwired/unreachable flags; edge kind and confidence. Two repairs are
counted and reported rather than made silently — an edge whose endpoint is not
a declared node (GraphML cannot express one) and a character XML 1.0 forbids.
On this repository: 17,130 nodes, 94,350 edges, 370 edges omitted.

`liveness_reliable` rides on the graph element: when the liveness pass withdrew
its answer, every `unreachable` flag is false because nothing was established,
not because every file is reached.

### Serve

```bash
devmap serve .    # index over IPC, watching the tree for changes
devmap mcp        # speak MCP on stdin/stdout, for an agent host
```

`devmap mcp` has 39 read-only tools in its catalog. It serves the 11-tool core
set by default and all 39 with `--tools all`; the
[CLI reference](../cli-reference.md#complete-devmap-mcp-tool-reference) lists
every one. They include `devmap_status`, `devmap_search`,
`devmap_ask`, `devmap_ask_evidence`, `devmap_dependencies`, `devmap_impact`,
`devmap_trace`, `devmap_neighbors`, `devmap_dead_symbols`, `devmap_skeleton`,
`devmap_clones`, `devmap_preview`, `devmap_explore`, `devmap_literals`,
`devmap_doc_drift`, `devmap_affected_tests`, `devmap_blast`, `devmap_suspects`, `devmap_routes`, `devmap_api_impact` and
`devmap_cypher`, plus the three workspace tools below. Every one declares an `outputSchema`, and the
server validates its own answers against the schema it published before emitting them.
`devmap_dependencies`, `devmap_impact`, `devmap_trace` and `devmap_neighbors` take
`min_rung` (`deterministic`, `high`, `speculative`) to keep weaker rungs — an
`AmbiguousGlobal` fan-out — out of the walk; an unknown rung is refused.
`devmap_dead_symbols` carries `dead_clusters`, the component pass that finds
subsystems whose functions only call each other.

An MCP answer is shaped for a model, which pays for every byte, so it is not the
CLI's JSON row for row:

- Caller rows carry the line their symbol starts on (`source_line` on an edge,
  `line` on a `devmap_blast` row) and leave out unset fields. A row has no line
  when the file changed since it was indexed.
- `budget` counts what an edge really costs, at four bytes a token, so
  `devmap_impact`, `devmap_trace`, `devmap_explore`, `devmap_dependencies` and
  `devmap_neighbors` list fewer edges for the same `budget` than the CLI does.
  Every list keeps its first row, and `hidden` and `truncated` count the rest.
  `devmap_trace` with `to` is the exception: its path is whole or, under a budget
  too small for it, absent with `truncated` set. `tokens_used` says what it cost.
- `devmap_blast` lists the 50 nearest `files` and `tests`, fewer under a small
  `budget`; `files_total` and `tests_total` count them all. A revision git cannot
  resolve is an error, not an empty report.
- `devmap_ask_evidence` lists ten `ranked_files` and counts them in
  `ranked_files_total`.
- A caveat that `walk_incomplete` already spells out, and an inner envelope's
  index health equal to the answer's own, are not repeated. A stale index is still
  marked on every part.

A program that decides from these lists should start the server with
`devmap mcp --answers full` (or `DEVMAP_MCP_ANSWERS=full`), which sends what the
CLI prints. DevCouncil's own gates do.

`degraded` without a `recovery_action` means files this build of `devmap` cannot
read in full: another build would say the same, so none is suggested.

`devmap_workspace_search`, `devmap_workspace_links` and `devmap_federate_impact`
answer across the repositories the calling repository's own registry declares
(`devmap workspace add` writes it). They are the only tools that read outside the
calling repository, and they take no manifest path and no `allow_external_roots`:
the registry is the call's own, every store is opened read-only by the guarded
loader `devmap federate` uses, and a registry Git tracks has its roots confined to
the repository's directory. One runs at a time per server, each stops starting
repositories 20 s in, and whatever was not examined is listed in `unavailable`
with the reason (`complete` is false). `queued_ms` says how much of that budget
went to waiting for another workspace call. Every row carries the repository root
it came from, and `evidence_tiers` names what each hit kind proves.

A server pinned with `--root` answers these three only when started with
`devmap mcp --root <repo> --workspace-tools`; otherwise it refuses them with
`refused_by_pin`, because a pinned registration answers for its one repository.

A Python import is credited to another repository through a package directory
(`pkg/__init__.py`, or `src/pkg/__init__.py`), never through a top-level module
file such as `lib.py`: names like `utils`, `config` and `conftest` exist in most
repositories, so a file name would claim imports for whichever registered
repository happens to have one. `from lib import f` against a top-level `lib.py`
is therefore reported as a namesake, or at the 0.6 `defining_repo_*` tier when
the file also imports one of that repository's packages, and the evidence says
why. A package the importing repository declares itself is its own, so two
repositories that each have a `scripts/` package never claim each other's
imports.

### Reading a dead answer

- **The confident tier (0.9) is earned per language.** A row reaches it only
  when nothing names the symbol *and* its language is in
  `devmap_analyze::CONFIDENT_TIER_ELIGIBLE` — a table a test binds to the
  labelled fixtures under `rust/testdata/accuracy/` and to the labelled corpus
  record beside them (`record.json`, 21 corpora), so a language is listed
  exactly when its fixture shows no confident-tier false positive with every
  truly-dead marker in that tier, and the record holds labelled rows for it with
  at most 5% false on every corpus. Today that is Go, Rust, TypeScript and TSX
  (`CONFIDENT_TIER_ELIGIBLE`, `liveness.rs:1291`). Kotlin was delisted on
  2026-10-16 (`88902fe4`): its nine labelled rows lost their dead labels, so they
  no longer count. Python came off on 2026-10-10 (17 of 58 corpus rows false); Swift is
  off because ten corpora measured gave it no confident row to label, so only
  its fixture had ever tested it. Kotlin's nine corpus rows are all
  coverage-capped at 0.66. Any other language's
  would-be confident row is published at 0.4 with a reason starting
  `confident_tier_unproven`, naming the language.
- **0.4 is unconfirmed by contract**: `only_ambiguous_callers`, an unresolved
  namesake, `confident_tier_unproven`, `external_supertype` (a Python or
  TypeScript method on a class whose supertype chain reaches a library type,
  which may call it by name — unless the wiring registry knows that base's
  contract, as it does `torch.autograd.Function`, `torch.nn.Module`,
  `HTMLElement` and React's `Component`/`PureComponent` — matched on the base
  as the file's imports name it, so a `Component` from another library is not
  React's), `object_literal_member` (a method of a
  TypeScript/JavaScript object literal, reached through the object), or
  `exported_unreferenced` — an export the manifest or the language proves
  module-private, with nothing reaching it: Go `internal/` packages and
  `package main`; a TS/JS package whose `package.json` publishes no entry
  point; a Gradle module applying `com.android.application` (components the
  `AndroidManifest.xml` registers are entry points); a Rust `pub(crate)` /
  `pub(super)` / `pub(in …)` item or a package with no library target; a Swift
  `executableTarget` or an app-only Xcode project (members of a type that
  conforms to a framework protocol are withheld as possible witnesses). Every such row carries `evidence`: how many
  unbound sites name the symbol and the first one as `first_path` /
  `first_line`, so it can be checked in one jump.
- **Scripts and namespaces.** A script's entry claim spares the functions,
  methods and classes of a Python, JavaScript or TypeScript file, but not its
  module-level variables: an uncalled constant in a script is reported like one
  anywhere else. That is a scope decision rather than a proof the callables are
  live. An unreferenced, unexported TypeScript/JavaScript `namespace` or `module`
  is held at 0.4 (`namespace member reads at module scope are not extracted`)
  until extraction stops shadowing its name, because a file-scope `NS.a` read
  emits no reference (DIVERGENCES X63, X64).
- **`excluded` says what was never examined.** Per language, the uncalled
  symbols spared for their visibility (`not_examined`) and those spared by a
  recorded reason (`exempt`, broken down by token in `by_reason`). A short or
  empty list over a corpus whose symbols are mostly exported is not a clean
  bill of health, and `excluded` is how to tell the two apart.

Two CLI views stay CLI-only, by decision rather than omission: `devmap pdg`
reads one Python file from disk rather than the index, and its sinks are a
heuristic list — a security review's question, not graph navigation; and
`devmap shape-check` sweeps every route, which is an audit pass, while the
per-route mismatches an agent changing a route needs are in `devmap_api_impact`.
`devmap session-report` lists what is missing under `missing_capabilities`, each
entry naming the tool it would be, and a test fails if one of them is served.

`devmap_ask_evidence` (CLI: `devmap ask --evidence`) is `devmap_ask` shaped for
reading. Three quarters of the budget go to the hits, in `devmap_ask`'s order and
grouped into files in rank order; a hit whose lines an earlier hit already prints
costs only its lead, so the pack holds every hit `devmap_ask` would at that budget
and sometimes more. Like `search`, it materialises at most 200 hits whatever the
budget, since each one is a verified file read. Each hit carries its
verbatim source, a `role` (`test` when its file is a test path or a test runner
invokes it — `#[test]`, pytest `test_*`, JUnit `@Test` — else `implementation`), the
other hits it `calls` or is `called_by` over admitted call edges, and `contained_in`
when an enclosing hit already prints its lines. The last quarter goes to
`related_tests`: tests that reach the implementation hits over inbound call edges
(depth 3), including `#[test]` functions beside the code, nearest first. It reads no
file beyond what `devmap_ask` reads, and `tokens_used` never exceeds the budget.
The repository-wide attribution gap, which bounds how complete the call edges and
related tests can be, is stated once as `coverage_gap`; `related_tests.walk_incomplete`
says only where that walk stopped. A nested symbol's hit carries `source_indent`,
the whitespace its first line had before the span began, so the source reads as
the file has it.

`devmap_ask`, `devmap_ask_evidence` and `devmap_search` with `semantic: true` take an
optional scope (CLI: repeatable `--path` and `--language` on `ask` and
`search --semantic`): `paths`, repository-relative prefixes matched at a path
segment, and `languages`, as the index labels them (`.tsx` is `tsx`, not
`typescript`). The scope is applied before ranking — term weights are computed
over the scoped symbols, and the PageRank walk uses only call edges with both ends
in scope — so an audit of `frontend/` is not answered with backend names. A prefix
or language that matches no indexed file is refused with what is there, never
answered empty. A scoped answer carries `scope`: the prefixes and languages
applied, `files` and `symbols` in scope, and the whole index's `corpus_files` and
`corpus_symbols`; an evidence pack's `related_tests` is restricted to the scope and
`scope.related_tests_outside_scope` counts what that left out. Keyword `search` is
refused a scope, because it ranks a page the full-text index has already cut from
the whole repository.

The last two join the graph to git and run in opposite directions.
`devmap_blast` goes **forward** — these lines changed, what depends on them —
walking inbound call edges to the symbols, files, modules and tests downstream
of a change. `devmap_suspects` goes **backward** — this is broken, which commit
did it — walking outbound edges, because a symptom is caused by its own body or
by what it calls and never by its callers. Both pin their post-image to the
revision the index was built at, since that is the only content the graph's byte
offsets describe; any other revision would pair spans from one revision with
lines from another, which the join refuses rather than clamping past. A `blast`
report's `unattributed` list is read before its `impacted` one: changed lines
that land inside no symbol — imports, top-level constants, attributes, macro
invocations — have no inbound edges to walk, so the impact is a lower bound and
`complete` is false.

A `suspects` answer is not always ranked from the cone alone. An ambiguous
symptom unions the cones of up to 32 matches, and says so. When the symptom is
ambiguous, its cone holds 8 symbols or fewer, or no commit touched the cone, the
`git blame` recency of the symptom's own file is fused into the ranking: such a
commit can have no `touched` symbol and then carries no `nearest_distance`.

```mermaid
flowchart LR
    subgraph BlastZone["FORWARD ANALYSIS: devmap blast"]
        GitCommit["Committed Lines / Revision Window"] --> WalkInbound["Walk INBOUND Call Edges<br/>(Who depends on these lines?)"]
        WalkInbound --> Downstream["Impacted Symbols, Subsystems & Tests<br/>(Potential breakage downstream)"]
    end

    subgraph SuspectsZone["BACKWARD REGRESSION: devmap suspects"]
        Symptom["Failing Symbol / Test Symptom"] --> WalkOutbound["Walk OUTBOUND Call Edges<br/>(Transitive dependency cone)"]
        WalkOutbound --> BlamedCommits["Blamed Historical Commits<br/>(Touching spans of cone in git window)"]
    end
```

### Claude Code

```bash
devmap claude plugin            # write the plugin bundle
devmap claude hooks             # print a hooks block for settings.json
devmap claude validate <path>   # check a hooks/plugin/marketplace file
```

`claude plugin` writes an installable bundle to `.devmap/devmap-plugin` (or
`.devcouncil/devmap-plugin` in a DevCouncil repo): a single-repo marketplace,
the MCP server, agent skills that prefer DevMap over GitNexus, a `PostToolUse`
hook that re-indexes after an edit, SessionStart status + last-session insights,
and a SessionEnd `session-report` that writes query-log honesty flags (truncated,
walk_incomplete, empty, errors) plus recorded capability gaps. Install it with:

```
/plugin marketplace add <path-to-repo>/.devmap/devmap-plugin
/plugin install devmap@devmap-local
```

The emitted config names `devmap` when that name on your `PATH` resolves to the
same binary, and the absolute path when it does not — so a bundle you commit
does not name a path that exists on one machine. `--binary` overrides both, for
packaging.

`claude validate` exists because Claude Code drops a hook it cannot parse
*quietly*: an unknown event name is ignored at runtime, a matcher on an event
without matcher support is ignored, an `if` outside a tool event means the
handler never runs. A writer that only serializes reports the same success for a
dead install as for a working one.

Known limits of the shell-call refresh (`PostToolUse` / `PostToolUseFailure`
on `Bash`):

- It rebuilds the tree named by the payload's `cwd`. A shell call that edits
  *another* tree (`cd ../wt && sed -i ...`, `sed -i ../wt/x`) refreshes the
  `cwd` tree, not the touched one; the other tree's index catches up on its
  own next build. The hook does not parse path operands out of the command.
- Shell calls are rate-limited to one build start per 2 s window per tree. On
  unix a call inside the window is held back until the window ends; Windows has
  no shell to wait in, so such a call starts a build at once (still coalesced
  onto a running one) and does not open a new window. Windows also has no
  trailing rerun: a write that coalesces onto a build already running there is
  not rerun after it (the dirty marker is only read by the unix shell wrapper),
  so it is indexed by the next build.
- A command is skipped only when the whole line provably cannot change the
  tree. A leading `VAR=value` other than `LANG`/`LC_*` (`GIT_PAGER`,
  `LD_PRELOAD`, ...), `bat --pager`, `file -C` and `git --exec-path=` count as
  possible writes.
- Codex documents no failure event, so its `hooks.json` carries no
  `PostToolUseFailure`; its `PostToolUse` for Bash also runs after a non-zero
  exit, so a failed shell write is still refreshed. Codex also re-trusts hooks
  by hash (`/hooks`) after a reinstall.
- Cursor documents "postToolUseFailure" (matcher `Shell`) and fires
  `postToolUse` after a successful execution. Whether a non-zero exit counts as
  one is undocumented, so no "postToolUseFailure" entry is installed and a
  failed shell write may not be refreshed under Cursor.

The `PreToolUse` context (the index directive or a file's signature list)
is returned when the store is `query_ready`. A store that is query-ready but
carries a `degraded_reason` still gets it, led by one line naming the reason
and saying its answers are a lower bound; a store that is not query-ready gets
nothing.

### Agent guides

Codex discovers repository skills in `.agents/skills/<name>/SKILL.md`. The five
DevMap skills also ship in the existing DevCouncil registry; install them with
`dev skills scaffold --destination .agents/skills` and repeat `--skill` for the
desired names. This does not install MCP settings or hooks. See the exact
[installation and verification commands](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/DEVMAP_SKILL_DELIVERY.md).
The Claude plugin and registry distributions have a content-parity regression
test. Both prefer DevMap while allowing capability-based fallback and explicit
user/repository instructions.

```bash
devmap manifest . --guides
```

Writes `AGENTS.md` and `CLAUDE.md` pointing agents at the map. Opt-in, because
creating files in somebody's repository is not a thing an index should do
unasked. What DevMap may rewrite depends on the markers the file carries
(`rust/devmap-query/src/guides.rs`, `agent_guides`):

| The guide file | What `--guides` does |
|---|---|
| absent | creates it, wholly DevMap's (`Managed by devmap` marker) |
| carries the `Managed by devmap` marker | rewrites the whole file |
| carries one `<!-- devmap:begin … -->` line followed by one `<!-- devmap:end -->` line | rewrites only the lines between them; every byte outside is kept |
| carries block lines in any other count or order | leaves it alone and reports `malformed_block` with the reason; `integrate --check` fails on it |
| carries no marker | hand-written: left alone (`not_ours`), unless `--adopt-guides` is given, which appends a block after the existing text (`adopted`) |

So a person can keep their own notes in `CLAUDE.md` and still have a current
DevMap section: put the two block lines where the section should go, or run
`devmap manifest . --guides --adopt-guides` once. Later runs refresh the block
without the flag. Marker lines — the whole-file marker too — count only where
CommonMark would not read them as code: not inside a fence (closed only by the
same character, at least as many of them), not indented four columns or more,
not inside an HTML comment or a `pre`/`script`/`style`/`textarea` block.
So a guide that quotes the markers as an example is never taken over, and
`--adopt-guides` refuses a file that ends inside a fence it never closes rather
than appending a block that would be code. The JSON report carries
`disposition`, `block`, `changed`, `needs_attention` and, for `malformed_block`
or `refused`, `reason`. `refused` is what a plan (`integrate --check` /
`--dry-run`) reports for a guide it cannot read — a symlink, a file over the read
limit — where a write would fail. A guide that is a symlink to its sibling guide
(`CLAUDE.md -> AGENTS.md`) is `linked`: the sibling is handled as itself and
nothing is written through the link. `devmap integrate <host>` plans and writes
through the same code and takes the same `--adopt-guides` flag.

The guide states which fields this map actually *computed*. An agent told to use
`role_files` when the producer left it empty reads the emptiness as "this
subsystem has no roles" rather than "no answer was given" — so when a field was
not computed, the guide says so and names what to use instead.

## Where state lives

Resolved per repository, in this order:

1. `$DEVMAP_HOME` — an explicit answer always wins, and is the only way to put
   state outside the repository.
2. `<repo>/.devmap/` when it already exists.
3. `<repo>/.devcouncil/` when it already exists — a repository shared with
   [DevCouncil](https://github.com/bharathvbcr/DevCouncil) keeps its layout, so
   both tools keep agreeing about one file.
4. `<repo>/.devmap/` otherwise.

`--db` overrides the store path directly; a relative value is resolved against
the invoking directory. A relative `DEVMAP_HOME` is resolved against the
repository root. The state directory holds
`codeintel/devmap.sqlite` (canonical), `repo_map.json`, `graph/code_graph.json`
and `workspace.json`. `devmap paths` prints the resolved layout and whether
the state directory and database exist, without opening the store, so a wrapper can ask instead of
re-deriving the rule.

## Across repositories

"Who calls this?" does not stop at a repository boundary when the caller is a
sibling service.

```bash
devmap workspace add ../other-service
devmap workspace search Handler     # every registered repository at once
devmap workspace links              # cross-repo import and kernel-name candidates
```

Cross-repository edges are *candidates with evidence*, never name matches. Two
repositories routinely declare the same `New`, `Client` or `get`, and joining on
the name would manufacture edges at a scale that makes the graph worse rather
than larger. Two relations qualify: an import of a module another repository
declares (`kind: import`), and a string naming a Metal entry point exactly one
file in another repository declares (`kind: entry_name`, with `from_symbol` and
`to_symbol`) — a host dispatching a sibling crate's kernel, as ojas and
qd-metal do with tessl's.

## Languages

35 languages carry a full grammar and extraction spec:

> ArkTS, Astro, C, C#, C++, CFML, COBOL, CUDA, Dart, Erlang, Go, Java,
> JavaScript, Kotlin, Liquid, Lua, Luau, Metal, Nix, Objective-C, PHP,
> Pascal/Delphi, Python, R, Ruby, Rust, Scala, Solidity, Svelte, Swift, TSX,
> Terraform/OpenTofu, TypeScript, VB.NET, Vue

Shell, SQL, Protobuf, PowerShell, HTML, CSS and Jupyter notebooks are discovered
by extension and recovered by a pattern tier rather than a full spec.

### The markup half of a component

A template file has two halves. The `<script>` half is routed back through a real
grammar under the outer file's own path, so its functions, imports and calls are
indexed as code. The **markup and `<style>` halves** are read by a scanner, and
contribute two declaration kinds and one reference kind:

| kind | what it is | named as |
|------|-----------|----------|
| `MarkupAnchor` | an identity markup declares: `id`, or a `data-*` hook | `#repo-heading`, `[data-add-repo]` |
| `StyleRule` | a name a stylesheet declares: a selector, `@keyframes`, a custom property | `.nav-heading`, `@keyframes pulse`, `--gap-x` |
| `Selector` reference | a *use*: a `class` attribute, a Svelte `class:` directive, an IDREF attribute (`for`, `aria-controls`, …), a `var(--x)` read, or a selector string in a script | — |

Named in CSS-selector form because that is the form everything targeting the
identity is written in, so it is the form a search for it uses:
`devmap search data-add-repo` finds the element that declares it and
`devmap explore` names the script that queries it. The same reader serves
`.svelte`, `.vue`, `.astro`, `.liquid`, standalone `.html`, and
`.css`/`.scss`/`.less`.

Three limits, stated because each is a place the reader abstains rather than
guesses:

- **A selector string in a script counts only when the file it sits in declares
  what it names.** Otherwise the only thing it could join to is a same-named
  class in an unrelated component.
- **A component's `<style>` is scoped**, so a class it declares never answers
  another file. Only a standalone stylesheet, a page, or an `id` — which is
  unique per *document* — crosses files. A `:global(.x)` class is not detected
  and answers its own file only.
- **Unused CSS is not reported.** A class reaches an element through
  `class={expr}`, `classList.add(name)` or a template string, none of which this
  reader follows, so it can prove a name is used and cannot prove one is not.
  Both kinds are therefore exempt from dead-symbol analysis; Svelte's own
  compiler reports unused selectors from inside the compilation that knows.

### GPU kernels and the hosts that name them

A Metal kernel has no call site: the host looks it up by name —
`rt.pipeline("mlp_silu")`, `makeFunction(name:)`, `newFunctionWithName:` — so its
blast radius is only graphable through that string.

- **Every kernel is a symbol.** A `kernel`, `vertex` or `fragment` function is a
  `Function` with a runtime-entry annotation, including one stamped by a macro
  the same file defines: `ROWS_KERNEL(flash_attn_rows_h256_r16_g32, 256, 16, 32)`
  is expanded the way the preprocessor does it and indexed at the invocation's
  line, calling the macro, so a macro edit reaches every kernel it stamps.
- **A host's name string is an `EntryName` reference.** Any identifier-shaped
  string literal in Rust, Swift, Objective-C, C, C++, CUDA or Python, owned by
  its function — or, at the top level, by whatever reads the constant it
  initializes. It resolves only against Metal entry points, never against an
  ordinary function of the same name, and only when exactly one file declares
  that name.
- **Metal is reported as Metal.** It is parsed by the C++ grammar, and
  `resolution_rate` gives it its own row rather than folding it into `cpp`.

Limits, stated because each is a place the extractor abstains:

- A macro defined in an included header is not expanded, so a kernel it stamps
  stays unnamed. None of tessl, ojas or Lappi-decision does this; MLX does, and
  also names its kernels through `[[host_name("…")]]`, which is not read.
- A name assembled at run time (`format!("rows_h{d}")`) names nothing, and a
  name declared by two shader files links to neither.

A file whose language has no grammar still contributes a node, plus any symbols
that tier can recover — labelled `RegexFallback` and never mixed in with parsed
output, because a pattern-matched symbol and a parsed one are different claims.
Prose and data formats are excluded from scanning entirely: unlabelled, the tier
once attributed Go and TypeScript types written inside fenced code blocks in
design documents to the `.md` files describing them.

## Development

```bash
cd rust
cargo test --workspace --exclude dc-glob --exclude dc-grep --exclude dc-store --exclude dc-verify --exclude dc-evidence
cargo clippy --workspace --exclude dc-glob --exclude dc-grep --exclude dc-store --exclude dc-verify --exclude dc-evidence --all-targets
./verify.sh                # the full gate: parity, growth, incremental equivalence
```

`DIVERGENCES.md` in this folder is the live divergence ledger. Port history
(`AGENT_PLAN.md`, `STATUS.md`, `PLAN.md`) is under [archive/devmap/](https://github.com/bharathvbcr/DevCouncil/tree/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap).

## License

Dual-licensed under `MIT OR Apache-2.0`, per `LICENSE`, `LICENSE-MIT`, and
`LICENSE-APACHE` at the repository root, with Developer Certificate of Origin 1.1
(`DCO.txt`). `Cargo.toml`, the plugin manifest, and `LICENSE` agree, and CI
checks that they match.

## Repository hygiene policy

`devmap-query::hygiene` supplies portable output eligibility, preservation rules,
retention validation and agent guidance, including in no-parser builds. See the
[host contract](../repository-hygiene.md). Hosts own authorization, activity
checks, scheduling and execution; the policy module never deletes files.
