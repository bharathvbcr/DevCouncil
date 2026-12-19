# Graph-Guided Context Packing (`devmap_context_pack`) — Research & Benchmark Report

**Status:** Dropped (2026-12-18; previously experimental behind `DEVMAP_EXP_CONTEXT_PACK=1`)
**Date:** 2026-12-15 (initial debug trial); **2026-12-18 (Stage 1 release & 5-repo gate -> DROP)**
**Recommendation:** **DROP (`docs/research/ledger.json` status = `drop`, experimental surface removed)** — After wiring `<store>.body_fts.sqlite` into `devmap build` and running release (`opt-level=3`) `rank-eval` benchmarks across DevCouncil and four pinned third-party repositories (`goreleaser`, `starship`, `hono`, `pdm`), `context-pack` failed **both** Stage 1 gates: p95 latency at 3,295 files is **772.7 ms** (vs `< 250 ms` gate) and paired MRR 95% bootstrap CIs fail to clear zero on DevCouncil (`W-stranger-nodocs`, `W-stranger-all`, `commit`) and across external repos (negative on `pdm` on all 3 slices). Moreover, `devmap ask --evidence` (which now ships v45 `ask_body_fts` in `devmap.sqlite`) already reaches **0.272 MRR** on DevCouncil `W-stranger-nodocs` vs **0.227** for `context-pack`. Stage 2 paid agent A/B runs were skipped at **$0 API spend** per the preregistered refutation gate.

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

## 5. Stage 1 Release & Five-Repo External Evaluation (2026-12-18, $0 API Spend)

To close the study against the pre-stated Stage 1 gates in [context-pack.md](context-pack.md), `StoreQueryEngine::build_body_fts_index` was wired into `devmap build` behind `DEVMAP_EXP_CONTEXT_PACK=1`, release binaries (`opt-level=3`, `CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`) were built for `devmap` and `rank-eval`, and all five repositories pinned in `benchmarks/retrieval-eval/repos.json` (plus DevCouncil `HEAD` at 3,295 files for the ~3,000-file latency gate) were indexed and evaluated offline.

### 5.1 Reproducible Commands

```bash
# 1. Build release binaries (with build_body_fts_index wired behind DEVMAP_EXP_CONTEXT_PACK=1)
cd rust && CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  cargo build --release --locked -p devmap-cli --bin devmap
cd rust/rank-eval && CARGO_INCREMENTAL=0 cargo build --release --locked

# 2. Build DevMap + <store>.body_fts.sqlite indexes (pinned commits from benchmarks/retrieval-eval/repos.json)
DEVMAP_EXP_CONTEXT_PACK=1 devmap --root <tree> --db <db>.sqlite --no-daemon --progress never build --json
# Verified: omitting DEVMAP_EXP_CONTEXT_PACK does not create <db>.sqlite.body_fts.sqlite.

# 3. Run release context-pack and devmap-ask arms
rank-eval context-pack --bin devmap --db <db>.sqlite \
  --budget 4000 --max-hops 2 --max-nodes 64 --focal-count 5 --min-confidence 1.0 \
  --queries <queries>.jsonl --out <out>.jsonl

# 4. Score against devmap-ask and committed baselines (5,000 bootstrap resamples, seed 20261029)
rank-eval score --queries <queries>.jsonl --corpus <corpus>.txt [--exclude-prefix docs/ --exclude-suffix .md] \
  --label <label> --baseline <baseline> --arm ... --resamples 5000
```

### 5.2 Release-Build Latency & Sidecar Telemetry (Gate: p95 < 250 ms at ~3,000 files)

| Repository (pin) | Indexed Files | Symbols | Edges | `body_fts.sqlite` | Query Set (n) | Mean (ms) | p50 (ms) | **p95 (ms)** | CSR Used | Gate (< 250 ms @ ~3k files) |
|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---|
| **DevCouncil (`HEAD` `358514d78`)** | **3,295** | **63,212** | **258,315** | **39.80 MB** | `stranger-labeled` (50) | **557.8** | **549.9** | **772.7** | 50/50 | **FAIL (3.09x over)** |
| DevCouncil (`dbd0193a`, cold) | 1,894 | 32,495 | 128,508 | 23.83 MB | `stranger-labeled` (50) | 337.5 | 336.4 | **456.6** | 50/50 | **FAIL (1.83x over)** |
| DevCouncil (`dbd0193a`, warm det2) | 1,894 | 32,495 | 128,508 | 23.83 MB | `stranger-labeled` (50) | 324.7 | 329.5 | **421.4** | 50/50 | **FAIL (1.69x over)** |
| DevCouncil (`dbd0193a`) | 1,894 | 32,495 | 128,508 | 23.83 MB | `commit-subjects` (337) | 372.6 | 366.5 | **491.5** | 337/337 | **FAIL (1.97x over)** |
| `goreleaser` (`6c40150d`, Go) | 727 | 7,249 | 37,456 | 4.21 MB | `stranger` (15) / `commit` (148) | 130.8 / 123.3 | 131.6 / 122.5 | 147.8 / 152.7 | 100% | < 250 ms (small repo) |
| `starship` (`ebcaaecd`, Rust) | 769 | 5,097 | 14,833 | 3.60 MB | `stranger` (15) / `commit` (41) | 109.7 / 106.8 | 110.4 / 106.1 | 125.0 / 123.4 | 100% | < 250 ms (small repo) |
| `hono` (`f6e5ce14`, TS) | 508 | 5,407 | 12,396 | 2.69 MB | `stranger` (15) / `commit` (232) | 89.3 / 95.4 | 89.7 / 92.7 | 103.6 / 130.1 | 100% | < 250 ms (small repo) |
| `pdm` (`944a6f8f`, Python) | 351 | 4,024 | 13,480 | 2.06 MB | `stranger` (15) / `commit` (203) | 104.2 / 103.9 | 99.4 / 102.3 | 121.7 / 124.9 | 100% | < 250 ms (small repo) |

- **Determinism:** Byte-identical JSONL output verified across repeated release runs on DevCouncil (`diff -u` = 0 differences).
- **Flag gating:** Verified `body_fts.sqlite` is created only when `DEVMAP_EXP_CONTEXT_PACK=1` and omitted when unset.
- **Note on `devmap-ask` latency:** Release `devmap-ask` (plain) on DevCouncil `dbd0193a` measured mean 921.1 ms / p95 1,225.9 ms (`--evidence`: mean 1,147.1 ms / p95 1,217.9 ms), so `context-pack` with `body_fts.sqlite` is faster than `devmap-ask` per spawn but still misses the 250 ms p95 release gate by 3.09x at ~3,000 files.

### 5.3 Five-Repo Retrieval Results (5,000 Bootstrap Resamples, Seed `20261029`)

#### DevCouncil (`dbd0193a` and `HEAD`, `stranger-labeled.jsonl`, n = 50, baseline = fresh release `devmap-ask`)

| Slice | Arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff [95% CI] | Gate |
|---|---|---:|---:|---:|---:|---|---|---|:-:|
| `W-stranger-nodocs` | `devmap-ask` (release, v45 `ask_body_fts`) | 0.080 | 0.210 | 0.297 | 0.174 | [0.089, 0.268] | — | — | baseline |
| `W-stranger-nodocs` | `devmap-ask --evidence` (release) | 0.130 | 0.317 | 0.403 | **0.272** | [0.173, 0.384] | 30/1/19 | **+0.098 [+0.050, +0.157]** | — |
| `W-stranger-nodocs` | `dcgrep` (`committed-A`) | 0.070 | 0.310 | 0.390 | 0.215 | [0.142, 0.296] | 29/10/11 | +0.041 [-0.057, +0.139] | — |
| `W-stranger-nodocs` | `context-pack` (`dbd0193a`) | 0.130 | 0.250 | 0.320 | 0.227 | [0.130, 0.333] | 15/9/26 | +0.053 [-0.063, +0.169] | **FAIL** |
| `W-stranger-nodocs` | `context-pack` (`HEAD`, 3,295 files) | 0.130 | 0.220 | 0.250 | 0.186 | [0.093, 0.285] | 12/11/27 | +0.012 [-0.124, +0.143] | **FAIL** |
| `W-stranger-all` | `devmap-ask` (release, v45 `ask_body_fts`) | 0.080 | 0.210 | 0.297 | 0.174 | [0.089, 0.268] | — | — | baseline |
| `W-stranger-all` | `devmap-ask --evidence` (release) | 0.130 | 0.297 | 0.393 | **0.271** | [0.172, 0.383] | 30/1/19 | **+0.097 [+0.049, +0.156]** | — |
| `W-stranger-all` | `context-pack` (`dbd0193a`) | 0.110 | 0.240 | 0.310 | 0.205 | [0.114, 0.309] | 15/9/26 | +0.031 [-0.081, +0.139] | **FAIL** |
| `W-stranger-all` | `context-pack` (`HEAD`, 3,295 files) | 0.090 | 0.200 | 0.250 | 0.158 | [0.077, 0.249] | 12/11/27 | -0.016 [-0.142, +0.105] | **FAIL** |

#### Five-Repo Multi-Language Summary (vs committed `ask` baseline; `A` = committed `dcgrep rank`)

| Repo (Lang) | Slice (n) | `ask` MRR | `A` (`dcgrep`) MRR | `context-pack` MRR | `cp - ask` [95% CI] | Gate |
|---|---|---:|---:|---:|---|:-:|
| `DevCouncil` (multi) | `commit` (337) | 0.450 | 0.393 | 0.467 | +0.017 [-0.034, +0.070] | **FAIL** |
| `goreleaser` (Go) | `stranger-nodocs` (15) | 0.240 | **0.566** | 0.476 | +0.236 [-0.043, +0.501] | **FAIL** |
| `goreleaser` (Go) | `stranger-all` (15) | 0.240 | 0.096 | 0.262 | +0.022 [-0.171, +0.191] | **FAIL** |
| `goreleaser` (Go) | `commit` (148) | 0.328 | 0.356 | 0.385 | +0.057 [-0.010, +0.124] | **FAIL** |
| `starship` (Rust) | `stranger-nodocs` (15) | 0.377 | **0.603** | 0.394 | +0.017 [-0.222, +0.256] | **FAIL** |
| `starship` (Rust) | `stranger-all` (15) | 0.377 | **0.415** | 0.394 | +0.017 [-0.222, +0.256] | **FAIL** |
| `starship` (Rust) | `commit` (41) | 0.420 | **0.747** | 0.721 | +0.301 [+0.157, +0.441] | PASS (trails `A`) |
| `hono` (TS) | `stranger-nodocs` (15) | 0.294 | 0.377 | **0.442** | +0.148 [+0.001, +0.322] | PASS |
| `hono` (TS) | `stranger-all` (15) | 0.294 | 0.371 | **0.439** | +0.145 [-0.003, +0.321] | **FAIL** |
| `hono` (TS) | `commit` (232) | 0.432 | **0.691** | 0.544 | +0.113 [+0.060, +0.167] | PASS (trails `A`) |
| `pdm` (Python) | `stranger-nodocs` (15) | **0.472** | 0.306 | 0.406 | -0.066 [-0.249, +0.137] | **FAIL (neg)** |
| `pdm` (Python) | `stranger-all` (15) | **0.472** | 0.151 | 0.391 | -0.081 [-0.266, +0.126] | **FAIL (neg)** |
| `pdm` (Python) | `commit` (203) | 0.444 | **0.498** | 0.405 | -0.039 [-0.097, +0.018] | **FAIL (neg)** |

### 5.4 Why the Hypothesis Was Refuted

1. **`devmap ask --evidence` already absorbed the body-lexical win:** Since PR #567, schema v45 added `ask_body_fts` directly inside `devmap.sqlite`. On DevCouncil `dbd0193a`, release `devmap ask --evidence` now reaches **0.272 MRR** (`+0.098 [+0.050, +0.157]` over plain `devmap-ask`), beating `context-pack` (`0.227`) by **+0.045 MRR** without maintaining a 39.8 MB external sidecar.
2. **External generalization failed:** Across the 12 external slices, `context-pack` cleared zero against `ask` on only 3/12 slices (`starship` commit, `hono` stranger-nodocs, `hono` commit), regressed negatively on all 3 `pdm` (Python) slices, and trailed `dcgrep` (`A`) on 7/12 slices.
3. **Latency remained 3.1x over budget at ~3,000 files:** Even with `<store>.body_fts.sqlite` wired and `opt-level=3`, per-query p95 latency on DevCouncil HEAD (3,295 files) was **772.7 ms** (and 456.6 ms cold / 421.4 ms warm on `dbd0193a` at 1,894 files) vs the `< 250 ms` release gate.

---

## 6. Final Verdict (`drop`)

**Verdict: `drop` (Stage 2 skipped at $0 API spend).**

Both Stage 1 gates failed, triggering the pre-stated refutation threshold in [context-pack.md](context-pack.md). Per the graduation/refutation contract and `scripts/check-research-ledger.mjs`:
- `docs/research/ledger.json` transitions `context-pack` from `iterate` to `drop`.
- The experimental surface (`DEVMAP_EXP_CONTEXT_PACK`, `devmap context-pack`, `devmap_context_pack`, `IpcCommand::ContextPack`, `rust/devmap-query/src/engine/context_pack.rs`, and `rank-eval context-pack`) is deleted in the same change.
- `CORE_TOOL_NAMES`, `protocols/devmap/tools.v1.json`, and all frozen benchmark records remain untouched.
- Future retrieval improvements should invest directly in `devmap ask --evidence` (and `ask_body_fts` + `dcgrep` RRF) rather than a separate graph-packing sidecar tool.
