# Graph-Guided Context Packing (`devmap_context_pack`) — Research & Benchmark Report

**Status:** Experimental (`DEVMAP_EXP_CONTEXT_PACK=1`) — **Refuted on 2026-12-18 release eval**
**Date:** 2026-12-18 (updated from 2026-12-15 initial debug trial)
**Recommendation:** **Drop in follow-up cleanup PR** (keep behind `DEVMAP_EXP_CONTEXT_PACK=1` / `status: iterate` in `ledger.json` until the experimental surface and flag are deleted together). Replacing `<store>.body_fts.sqlite` with `ask_body_fts` inside `devmap.sqlite` eliminated sidecar overhead and cut DevCouncil latency ~8.1× (4,433 ms debug → 544.2 ms release mean, 732.8 ms p95), but **both pre-stated refutation gates failed**: (1) release p95 on DevCouncil (3,295 files) is **732.8 ms > 250 ms**, and (2) once schema v45 added `ask_body_fts` to `devmap ask` and `devmap ask --evidence`, `context-pack` no longer clears zero against `devmap ask` on DevCouncil (`W-stranger-nodocs` +0.034 `[-0.095, +0.159]`, `W-stranger-all` +0.011 `[-0.115, +0.130]`) and trails `devmap ask --evidence` on **11 of 14** evaluated slices across DevCouncil, `goreleaser`, `starship`, `hono`, and `pdm`.

---

## 1. Motivation & Architecture

Baseline `devmap ask` originally seeded solely over symbol names and docstrings (FTS5) before running personalized PageRank over the call graph. Schema v45 subsequently added `ask_body_fts` directly inside `devmap.sqlite`, giving `devmap ask` and `devmap ask --evidence` bounded symbol-body seeding with secret-path exclusion.

`devmap_context_pack` (MCP) and `devmap context-pack` (CLI) test a **deterministic, zero-vector-DB, graph-guided context packer**:

1. **Feature Flag & Zero Default Prompt Overhead**
   - Gated behind `DEVMAP_EXP_CONTEXT_PACK=1` (`1|true|yes|on`).
   - When unset: `tools/list` in `rust/devmap-serve/src/mcp.rs` omits `devmap_context_pack`; `CORE_TOOL_NAMES`, `TOOLS`, `TOOL_NAMES`, and `protocols/devmap/tools.v1.json` are untouched; `devmap context-pack` refuses with a clear message.
   - No `code_graph.json` or `devmap.sqlite` schema changes and zero `.body_fts.sqlite` sidecar files on disk.

2. **Two-Channel Deterministic Seeding (RRF Fusion)**
   - **Channel A (`symbol_fts`):** Existing DevMap FTS5 retrieval (`Store::ask_fts_candidates`, top 64 candidates).
   - **Channel B (`body_bm25`):** Fast file-level lexical pre-filter via `Store::ask_body_fts_file_candidates` over `ask_body_fts` and active non-secret `paths` in `devmap.sqlite` (top 24 candidate files, inheriting secret-path exclusion), followed by exact deterministic BM25 over those candidate file bodies and paths (2.5x path boost, light test/benchmark/vendor downweighting), mapped to the best concrete enclosing symbol (`!matches!(kind, "module" | "file" | "namespace" | "package")`) per file.
   - Channels are fused with Reciprocal Rank Fusion (`k = 60`, `1.0` FTS + `1.5` body BM25, `1.15x` agreement boost) with deterministic tie-breaking `(score desc, file_path asc, span_start asc, qualified_name asc)`.

3. **Bounded Deterministic CSR Ego-Graph Expansion**
   - Uses `CsrGraphReader` (`rust/devmap-store/src/csr/graph.rs`, mmap on the CSR sidecar when present with fallback to `GenerationEdges::to_csr_reader()`) for outgoing callees and `GenerationEdges::into_target_symbol` for inbound callers.
   - Enforces configurable `max_hops` (default `2`, ceiling `3`), `max_nodes` (default `64`, ceiling `256`), and `min_confidence` (default `1.0`, deterministic rung).
   - Ranks candidate neighbors per hop deterministically by `(query_lexical_relevance desc, qualified_name asc)`.

4. **Token-Budgeted Packing & Explicit Omission Accounting**
   - Allocates up to 70% of `token_budget` (default `4,000`) to `focal` verbatim bodies (with fair per-focal caps and clean line-boundary truncation so one large symbol cannot starve others), and the remainder to compact `neighbors` skeletons (signature + optional single-line docstring).
   - Emits explicit `omissions` metadata: `budget_exhausted`, `focal_omitted`, `neighbors_truncated_by_node_cap`, `neighbors_truncated_by_budget`, `neighbors_omitted_by_hop_cap`, `low_confidence_edges_dropped`, `missing_source_files`, `csr_used`.

---

## 2. Release-Build Retrieval & Latency Benchmark (`rust/rank-eval`, 2026-12-18)

All runs below use **release binaries** (`devmap`, `dcgrep`, `rank-eval`), schema v45 `devmap.sqlite` (`ask_body_fts`, **0 `.body_fts.sqlite` sidecar files on disk**), cold `--no-daemon --no-freshness-walk` CLI invocations, and **5,000 bootstrap resamples** (seed `20261029`).

### 2.1 DevCouncil HEAD (`3,295` indexed files, `63,212` symbols, `258,315` edges, n = 50)

#### `W-stranger-nodocs` (baseline `devmap-ask`)

| Arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff (95% CI) |
|---|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.227 | 0.257 | 0.180 | [0.094, 0.275] | — | — |
| **`devmap-ask-evidence`** | **0.140** | 0.267 | 0.347 | **0.270** | **[0.168, 0.383]** | **28/0/22** | **+0.091 [+0.046, +0.144]** |
| `context-pack` | 0.100 | **0.297** | 0.347 | 0.214 | [0.125, 0.310] | 16/10/24 | +0.034 [-0.095, +0.159] |
| `dcgrep` (BM25 `code-v1`) | 0.080 | 0.280 | **0.410** | 0.217 | [0.140, 0.304] | 38/9/3 | +0.038 [-0.071, +0.145] |

#### `W-stranger-all` (baseline `devmap-ask`)

| Arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff (95% CI) |
|---|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.227 | 0.257 | 0.180 | [0.094, 0.275] | — | — |
| **`devmap-ask-evidence`** | **0.140** | **0.267** | 0.347 | **0.270** | **[0.168, 0.382]** | **28/0/22** | **+0.091 [+0.046, +0.144]** |
| `context-pack` | 0.090 | **0.267** | 0.347 | 0.190 | [0.108, 0.279] | 16/10/24 | +0.011 [-0.115, +0.130] |
| `dcgrep` (BM25 `code-v1`) | 0.060 | 0.250 | **0.350** | 0.194 | [0.119, 0.274] | 38/9/3 | +0.014 [-0.092, +0.115] |

#### DevCouncil pinned `dbd0193a` (`1,894` indexed files, `128,508` edges, n = 50)

| Slice | `devmap-ask` MRR | `devmap-ask-evidence` MRR | `context-pack` MRR | `context-pack - devmap-ask` [95% CI] | `dcgrep` MRR |
|---|---:|---:|---:|---|---:|
| `W-stranger-nodocs` | 0.173 | **0.287** (+0.114 [+0.070, +0.168]) | 0.264 | +0.090 [-0.016, +0.196] | 0.214 |
| `W-stranger-all` | 0.173 | **0.277** (+0.103 [+0.060, +0.157]) | 0.247 | +0.074 [-0.026, +0.172] | 0.196 |

### 2.2 Release Latency, Token Budget & CSR Utilization

Measured sequentially across all queries (release binary, cold process spawn per query, `--no-daemon --no-freshness-walk`, zero `.body_fts.sqlite` sidecar files):

| Repository (files) | Query set (n) | `context-pack` mean / p50 / **p95** (ms) | `devmap-ask` mean / p50 / p95 (ms) | `devmap-ask-evidence` mean / p50 / p95 (ms) | `context-pack` tokens / CSR |
|---|---:|---:|---:|---:|---|
| DevCouncil HEAD (3,295) | stranger (50) | 544.2 / 529.5 / **732.8** | 1,022.0 / 1,016.2 / 1,065.6 | 1,449.7 / 1,438.5 / 1,502.2 | 3,987 / 50/50 |
| DevCouncil `dbd0193a` (1,894) | stranger (50) | 354.7 / 327.4 / **604.8** | 626.1 / 621.9 / 660.8 | 821.9 / 816.4 / 873.5 | 3,989 / 50/50 |
| `goreleaser` (727, Go) | stranger (15) | 119.8 / 118.6 / **133.8** | 158.1 / 161.9 / 175.9 | 169.9 / 172.8 / 188.9 | 3,987 / 15/15 |
| `starship` (769, Rust) | stranger (15) | 102.3 / 104.2 / **114.7** | 131.2 / 130.7 / 152.6 | 187.2 / 177.2 / 259.3 | 3,974 / 15/15 |
| `hono` (508, TS) | stranger (15) | 79.2 / 79.2 / **84.7** | 96.4 / 95.9 / 108.5 | 118.4 / 117.7 / 129.3 | 3,783 / 15/15 |
| `pdm` (351, Python) | stranger (15) | 94.1 / 92.5 / **105.1** | 109.1 / 102.0 / 133.2 | 134.5 / 131.7 / 157.2 | 3,989 / 15/15 |

### 2.3 External Multi-Language Retrieval Benchmark (`benchmarks/retrieval-eval/repos.json`)

Evaluated on the four pinned third-party repositories (`goreleaser@6c40150d`, `starship@ebcaaecd`, `hono@f6e5ce14`, `pdm@944a6f8f`), 5,000 bootstrap resamples, seed `20261029`, baseline `devmap-ask`:

#### Stranger queries (`stranger-nodocs` and `stranger-all`, n = 15 per repo)

| Repo (lang) | Slice | `devmap-ask` MRR | `devmap-ask-evidence` MRR | `context-pack` MRR | `context-pack - devmap-ask` [95% CI] | `dcgrep` MRR |
|---|---|---:|---:|---:|---|---:|
| `goreleaser` (Go) | stranger-nodocs | 0.256 | 0.396 | 0.491 | **+0.236 [+0.004, +0.478]** | **0.559** |
| `goreleaser` (Go) | stranger-all | 0.106 | 0.156 | **0.289** | **+0.184 [+0.033, +0.350]** | 0.090 |
| `starship` (Rust) | stranger-nodocs | 0.522 | **0.595** | 0.449 | -0.073 [-0.211, +0.044] | 0.512 |
| `starship` (Rust) | stranger-all | 0.475 | **0.524** | 0.449 | -0.026 [-0.142, +0.073] | 0.401 |
| `hono` (TS) | stranger-nodocs | 0.367 | **0.489** | 0.461 | +0.094 [-0.130, +0.311] | 0.387 |
| `hono` (TS) | stranger-all | 0.367 | **0.482** | 0.461 | +0.094 [-0.130, +0.311] | 0.379 |
| `pdm` (Python) | stranger-nodocs | 0.233 | **0.440** | 0.402 | +0.168 [-0.005, +0.368] | 0.294 |
| `pdm` (Python) | stranger-all | 0.200 | 0.334 | **0.387** | **+0.187 [+0.047, +0.372]** | 0.139 |

#### Commit-subject queries (`commit-subjects.jsonl`)

| Repo (lang) | Queries (n) | `devmap-ask` MRR | `devmap-ask-evidence` MRR | `context-pack` MRR | `context-pack - devmap-ask` [95% CI] | `dcgrep` MRR |
|---|---:|---:|---:|---:|---|---:|
| `goreleaser` (Go) | 148 | 0.326 | **0.517** | 0.380 | +0.054 [-0.014, +0.124] | 0.365 |
| `starship` (Rust) | 41 | 0.707 | **0.774** | 0.739 | +0.032 [-0.083, +0.147] | 0.678 |
| `hono` (TS) | 232 | 0.646 | 0.631 | 0.548 | **-0.098 [-0.155, -0.044]** | **0.694** |
| `pdm` (Python) | 203 | 0.368 | **0.596** | 0.413 | +0.045 [-0.013, +0.101] | 0.489 |

### 2.4 Historical Debug-Build Trial (2026-12-15, PR #567, pre-v45 `devmap-ask`)

For provenance, the initial PR #567 debug trial on DevCouncil (3,052 files, pre-v45 `devmap-ask` without `ask_body_fts`, 2,000 resamples) measured `context-pack` MRR `0.240` vs `devmap-ask` `0.142` (`+0.097 [+0.010, +0.194]`) on `W-stranger-nodocs` and `0.229` vs `0.142` (`+0.087 [-0.000, +0.183]`) on `W-stranger-all`, at debug mean latency **4,433.2 ms** (p50 4,353.7 ms, p95 5,158.8 ms). Schema v45 lifted `devmap-ask` from `0.142` → `0.180` and `devmap-ask-evidence` from `0.187` → `0.270`, erasing `context-pack`'s retrieval advantage.

---

## 3. Paired Agent Benchmark Arms (`agenttokens` & `manvibench`)

Live LLM agent runs were **not** executed in this sandbox (no `claude` binary or live LLM API credentials are provisioned here). Instead, both harnesses now ship with reproducible paired arm definitions and unit tests so operators can run the live token-efficiency & pass-rate study directly:

### 3.1 `DevCouncil/benchmarks/agenttokens` (`ArmG`)
- **Arm `V`:** Vanilla Claude Code (grep/read baseline, no DevCouncil).
- **Arm `F`:** Agent build + Dev Map Claude plugin (`devmap ask` / default MCP surface, `DEVMAP_EXP_CONTEXT_PACK` unset).
- **Arm `G` (new):** Identical to `F`, plus `DEVMAP_EXP_CONTEXT_PACK=1` injected in `armEnv`, exposing `devmap_context_pack` and `devmap context-pack`.
- **Paired comparisons in `analyze.go`:** `{ArmG, ArmV}` (`G/V`) and `{ArmG, ArmF}` (`G/F`) are computed automatically when `G` rows exist.
- **Reproducible command:**
  ```bash
  cd benchmarks/agenttokens
  go run . prepare -arms VFG -tag exp-context-pack
  go run . run     -arms VFG -tag exp-context-pack -reps 6
  go run . analyze -tag exp-context-pack
  ```

### 3.2 `Manvi/manvi/cmd/manvibench` (`--retrieval-arm`)
- Added `--retrieval-arm` supporting `grep`, `ask`, and `context_pack`:
  - `grep`: unsets `DEVMAP_EXP_CONTEXT_PACK`, instructs agent to use standard grep/file reads.
  - `ask`: unsets `DEVMAP_EXP_CONTEXT_PACK`, instructs agent to prefer `devmap_ask` / `devmap ask`.
  - `context_pack`: sets `DEVMAP_EXP_CONTEXT_PACK=1` (restored on exit), instructs agent to prefer `devmap_context_pack` / `devmap context-pack`.
- Records `config.retrieval_arm` in every episode and `summary.json` for `bench/compare.py`.
- **Reproducible commands:**
  ```bash
  cd manvi
  go run ./cmd/manvibench --provider anthropic --model claude-sonnet-5-5 --retrieval-arm grep         --config manvi-grep         --tag exp-cp
  go run ./cmd/manvibench --provider anthropic --model claude-sonnet-5-5 --retrieval-arm ask          --config manvi-ask          --tag exp-cp
  go run ./cmd/manvibench --provider anthropic --model claude-sonnet-5-5 --retrieval-arm context_pack --config manvi-context-pack --tag exp-cp
  ```

---

## 4. Observed Failure Modes

1. **Vocabulary gap on natural-language "stranger" queries (30/50 zero-hit@7 on `W-stranger-nodocs`):**
   - Example `s01` (*"how does the tool stop two agents from working on the same task at once"*): expected `dc-store/src/lib.rs` and `lease.go`, but neither the query nor the code share the word `"lease"`/`"mutex"`, so lexical BM25 matched `flags/catalog.go` and `.codex/agents/*.toml`.
   - Example `s06` (*"how are functions that nobody calls found"*): expected `liveness.rs` / `dead_tier.rs`; lexical matching lacks synonymy between `"nobody calls"` and `"dead"`/`"liveness"`.
2. **Sibling-module / cross-language near-misses:**
   - Example `s03` (*"password or API key accidentally added"*): ranked `dc-redact/src/lib.rs` #1 instead of `dc-verify/src/rigor.rs` (`scan_secrets`).
   - Example `s05` (*"which changed lines are not covered by tests"*): ranked `verify/rigor.go` and `dc-verify/src/lib.rs` ahead of `dc-verify/src/rigor.rs` and `coverage.rs`.
3. **Cold graph-load latency at ~3k files:**
   - Replacing `<store>.body_fts.sqlite` / working-tree scanning with `ask_body_fts` inside `devmap.sqlite` eliminated sidecar overhead and cut latency ~8.1× (4,433 ms debug → 544.2 ms release mean, 529.5 ms p50, 732.8 ms p95 on 3,295 files), but cold `--no-daemon` process spawns still spend most of their time loading `GenerationEdges` (258,315 edges) and building the CSR reader, keeping p95 above the 250 ms gate.

---

## 5. Ship / Drop Recommendation

**Recommendation: Drop `DEVMAP_EXP_CONTEXT_PACK` in a follow-up cleanup PR** (keep `DEVMAP_EXP_CONTEXT_PACK` off by default and `status: "iterate"` in `docs/research/ledger.json` until the experimental surface and flag are removed together, per `scripts/check-research-ledger.mjs`).

- **Why drop:** Both pre-stated refutation conditions triggered on the 2026-12-18 release evaluation:
  1. **Latency gate failed:** DevCouncil HEAD (3,295 files) release p95 is **732.8 ms** (p50 **529.5 ms**), above the 250 ms p95 ceiling.
  2. **Retrieval gate failed against v45 `devmap ask`:** Once schema v45 added `ask_body_fts` inside `devmap.sqlite`, `devmap ask` and `devmap ask --evidence` gained direct symbol-body seeding. `context-pack`'s paired MRR 95% CI vs `devmap ask` now includes zero on both DevCouncil slices (`W-stranger-nodocs` `[-0.095, +0.159]`, `W-stranger-all` `[-0.115, +0.130]`), on 3 of 4 external `stranger-nodocs` slices (`starship`, `hono`, `pdm`), and on all 4 external `commit` slices (with `hono-commit` significantly negative at `-0.098 [-0.155, -0.044]`). Moreover, `devmap ask --evidence` outperforms `context-pack` on **11 of 14** evaluated slices.
- **Follow-up action:** Do not promote `devmap_context_pack` to `CORE_TOOL_NAMES` / `protocols/devmap/tools.v1.json` and do not spend paid LLM agent-benchmark dollars on `ArmG`. Open a dedicated cleanup PR that sets `status: "drop"` in `docs/research/ledger.json` and deletes `DEVMAP_EXP_CONTEXT_PACK` and the experimental surface in the same change.
