# Graph-Guided Context Packing (`devmap_context_pack`) — Research & Benchmark Report

**Status:** Experimental (`DEVMAP_EXP_CONTEXT_PACK=1`)
**Date:** 2026-12-15
**Recommendation:** **Keep behind `DEVMAP_EXP_CONTEXT_PACK=1` (iterate on latency, then promote)** — strong statistically significant recall/MRR lift over `devmap ask` (+0.097 MRR, +0.203 R@7) and competitive with/above `dcgrep` on natural-language retrieval, but cold file-body scan latency (~4.4 s in unoptimized debug builds over 3,052 files) should be indexed before promoting into `CORE_TOOL_NAMES` / `protocols/devmap/tools.v1.json`.

---

## 1. Motivation & Architecture

Baseline `devmap ask` seeds solely over symbol names and docstrings (FTS5) before running personalized PageRank over the call graph. On "stranger" natural-language queries where the user does not know internal symbol names, symbol-name-only seeding misses relevant files whose domain concepts live in function bodies, comments, or module paths.

`devmap_context_pack` (MCP) and `devmap context-pack` (CLI) test a **deterministic, zero-vector-DB, graph-guided context packer**:

1. **Feature Flag & Zero Default Prompt Overhead**
   - Gated behind `DEVMAP_EXP_CONTEXT_PACK=1` (`1|true|yes|on`).
   - When unset: `tools/list` in `rust/devmap-serve/src/mcp.rs` omits `devmap_context_pack`; `CORE_TOOL_NAMES`, `TOOLS`, `TOOL_NAMES`, and `protocols/devmap/tools.v1.json` are untouched; `devmap context-pack` refuses with a clear message.
   - No `code_graph.json` schema changes and no persistent vector database.

2. **Two-Channel Deterministic Seeding (RRF Fusion)**
   - **Channel A (`symbol_fts`):** Existing DevMap FTS5 symbol-name and docstring retrieval (`ask_fts`, top 64 candidates).
   - **Channel B (`body_bm25`):** Zero-allocation deterministic BM25 over indexed file bodies and paths (2.5x path boost, light test/benchmark/vendor downweighting), mapped to the best concrete enclosing symbol (`!matches!(kind, "module" | "file" | "namespace" | "package")`) per file.
   - Channels are fused with Reciprocal Rank Fusion (`k = 60`, `1.0` FTS + `1.5` body BM25, `1.15x` agreement boost) with deterministic tie-breaking `(score desc, file_path asc, span_start asc, qualified_name asc)`.

3. **Bounded Deterministic CSR Ego-Graph Expansion**
   - Uses `CsrGraphReader` (`rust/devmap-store/src/csr/graph.rs`, mmap on the CSR sidecar when present with fallback to `GenerationEdges::to_csr_reader()`) for outgoing callees and `GenerationEdges::into_target_symbol` for inbound callers.
   - Enforces configurable `max_hops` (default `2`, ceiling `3`), `max_nodes` (default `64`, ceiling `256`), and `min_confidence` (default `1.0`, deterministic rung).
   - Ranks candidate neighbors per hop deterministically by `(query_lexical_relevance desc, qualified_name asc)`.

4. **Token-Budgeted Packing & Explicit Omission Accounting**
   - Allocates up to 70% of `token_budget` (default `4,000`) to `focal` verbatim bodies (with fair per-focal caps and clean line-boundary truncation so one large symbol cannot starve others), and the remainder to compact `neighbors` skeletons (signature + optional single-line docstring).
   - Emits explicit `omissions` metadata: `budget_exhausted`, `focal_omitted`, `neighbors_truncated_by_node_cap`, `neighbors_truncated_by_budget`, `neighbors_omitted_by_hop_cap`, `low_confidence_edges_dropped`, `missing_source_files`, `csr_used`.

---

## 2. Retrieval Benchmark (`rust/rank-eval` on `stranger-labeled.jsonl`)

### 2.1 Corpus & Reproducible Commands

Evaluated on the DevCouncil repository itself (**3,052 indexed files, 57,438 symbols, 222,177 edges**) against `benchmarks/retrieval-eval/stranger-labeled.jsonl` (**n = 50 labeled natural-language queries**, 0 dropped, 2,000 bootstrap resamples, seed `20261029`):

```bash
# 1. Build DevMap index and dcgrep index
devmap --db /tmp/devcouncil-eval/devmap.sqlite build /app/DevCouncil --no-daemon
echo '{"root":"/app/DevCouncil"}' | dcgrep index

# 2. Generate ranked runs for all 4 arms
rank-eval devmap-ask   --bin devmap --db /tmp/devcouncil-eval/devmap.sqlite \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --out run-ask.jsonl
rank-eval devmap-ask   --bin devmap --db /tmp/devcouncil-eval/devmap.sqlite --evidence 1 \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --out run-ask-evidence.jsonl
rank-eval context-pack --bin devmap --db /tmp/devcouncil-eval/devmap.sqlite \
  --budget 4000 --max-hops 2 --max-nodes 64 --focal-count 5 --min-confidence 1.0 \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --out run-context-pack.jsonl
rank-eval dcgrep       --bin dcgrep --root /app/DevCouncil \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --out run-dcgrep.jsonl

# 3. Score (both W-stranger-nodocs and W-stranger-all)
rank-eval score --queries benchmarks/retrieval-eval/stranger-labeled.jsonl \
  --corpus benchmarks/retrieval-eval/corpus-W.txt \
  --exclude-prefix docs/ --exclude-suffix .md \
  --label "W-stranger-nodocs" --baseline devmap-ask \
  --arm "devmap-ask=run-ask.jsonl" \
  --arm "devmap-ask-evidence=run-ask-evidence.jsonl" \
  --arm "context-pack=run-context-pack.jsonl" \
  --arm "dcgrep=run-dcgrep.jsonl" --resamples 2000
```

### 2.2 Measured Results (`W-stranger-nodocs`, n = 50)

| Arm | R@1 | R@5 | R@7 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff (95% CI) |
|---|---:|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.147 | 0.147 | 0.177 | 0.142 | [0.062, 0.237] | — | — |
| `devmap-ask-evidence` | 0.090 | 0.227 | 0.247 | 0.247 | 0.187 | [0.098, 0.291] | 9/0/41 | +0.044 [+0.014, +0.088] |
| **`context-pack`** | **0.130** | **0.290** | **0.350** | **0.390** | **0.240** | **[0.140, 0.349]** | **16/6/28** | **+0.097 [+0.010, +0.194]** |
| `dcgrep` (BM25 `code-v1`) | 0.080 | 0.270 | 0.360 | 0.380 | 0.201 | [0.124, 0.292] | 33/8/9 | +0.059 [-0.031, +0.150] |

### 2.3 Measured Results (`W-stranger-all`, n = 50)

| Arm | R@1 | R@5 | R@7 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff (95% CI) |
|---|---:|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.147 | 0.147 | 0.177 | 0.142 | [0.062, 0.237] | — | — |
| `devmap-ask-evidence` | 0.090 | 0.227 | 0.247 | 0.247 | 0.187 | [0.098, 0.291] | 9/0/41 | +0.044 [+0.013, +0.088] |
| **`context-pack`** | **0.130** | **0.260** | **0.330** | **0.370** | **0.229** | **[0.130, 0.338]** | **16/6/28** | **+0.087 [-0.000, +0.183]** |
| `dcgrep` (BM25 `code-v1`) | 0.060 | 0.250 | 0.310 | 0.380 | 0.174 | [0.104, 0.257] | 33/8/9 | +0.031 [-0.056, +0.120] |

### 2.4 Latency, Token Budget, CSR Utilization & Determinism

Measured across all 50 queries (unoptimized debug `devmap` binary, cold process spawn per query, `--no-daemon`):
- **Tokens used:** mean **3,986 / 4,000** (`focal_mean = 5.0`, `neighbors_mean = 28.0`, `budget_exhausted = 50/50`, `focal_omitted = 0/50`).
- **CSR graph usage:** **50/50** queries expanded over `CsrGraphReader`.
- **Latency (debug build):** `context-pack` mean **4,433.2 ms** (p50 **4,353.7 ms**, p95 **5,158.8 ms**), vs `devmap-ask` ~607 ms single-query debug.
- **Determinism:** Verified byte-identical JSONL output across repeated runs (`diff -u det1.jsonl det2.jsonl` returned 0 differences).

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
3. **Cold file-body scan latency:**
   - Reading and scanning all 3,052 indexed files on disk per query takes ~4.4 s in debug builds (and scales linearly with repo size). Because `devmap.sqlite` stores symbols/docstrings/signatures rather than full file bodies, body BM25 currently reads from the working tree.

---

## 5. Ship / Drop Recommendation

**Recommendation: Keep experimental behind `DEVMAP_EXP_CONTEXT_PACK=1` (do not drop; do not promote to `CORE_TOOL_NAMES` yet).**

- **Why keep:** `devmap_context_pack` delivers a **statistically significant +0.097 MRR lift** (`95% CI [+0.010, +0.194]`) and **+138% relative R@7 gain** (`0.350` vs `0.147`) over `devmap ask` on `W-stranger-nodocs`, while also outperforming `dcgrep` on R@1 (`0.130` vs `0.080`), R@5 (`0.290` vs `0.270`), R@10 (`0.390` vs `0.380`), and MRR (`0.240` vs `0.201`), with 100% deterministic output, zero vector-DB dependencies, and zero default MCP prompt overhead.
- **Conditions to promote to default MCP surface:**
  1. Replace the per-query filesystem body scan with an indexed lexical posting source (e.g., reusing `dcgrep`'s already-built `code-v1` lexical index when present) to bring p95 latency under 250 ms on 3k+ file repos.
  2. Run the paired live LLM studies in `agenttokens` (`G` vs `F` and `V`) and `manvibench` (`context_pack` vs `ask` and `grep`) to confirm net token savings and non-regressing task pass rates.
