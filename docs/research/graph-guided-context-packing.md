# Graph-Guided Context Packing (`devmap_context_pack`) — Research & Benchmark Report

**Status:** Experimental (`DEVMAP_EXP_CONTEXT_PACK=1`) — **Refuted on release offline eval; recommend `drop`**
**Date:** 2026-12-18 (updated from 2026-12-15 #567 debug trial)
**Recommendation:** **Refuted — recommend `drop` in a dedicated cleanup PR** (keep behind `DEVMAP_EXP_CONTEXT_PACK=1` until removed; do not promote to `CORE_TOOL_NAMES` / `protocols/devmap/tools.v1.json` and do not spend paid API budget on live agent arms). Wiring `<store>.body_fts.sqlite` behind `DEVMAP_EXP_CONTEXT_PACK=1` and benchmarking a `--release` build cut DevCouncil cold-CLI query latency ~8.9x (4,433.2 ms debug mean → 500.2 ms release mean, p95 687.3 ms on 3,296 files), but still misses the pre-stated `< 250 ms` p95 gate at ~3,000 files. More importantly, paired MRR against `devmap-ask` fails to clear zero on both DevCouncil stranger slices (`W-stranger-nodocs`: +0.006 [-0.132, +0.150]; `W-stranger-all`: -0.022 [-0.150, +0.106]), and `devmap ask --evidence` (which now uses `ask_body_fts` v45 natively in `devmap.sqlite`) outperforms `context-pack` on DevCouncil (`0.270` vs `0.186` MRR) and on `pdm`, while `dcgrep` outperforms `context-pack` on `hono-commit`, `pdm-commit`, and `starship-stranger-nodocs`.

---

## 1. Motivation & Architecture

Baseline `devmap ask` originally seeded solely over symbol names and docstrings (FTS5) before running personalized PageRank over the call graph. `devmap_context_pack` (MCP) and `devmap context-pack` (CLI) tested a **deterministic, zero-vector-DB, graph-guided context packer**:

1. **Feature Flag & Zero Default Prompt Overhead**
   - Gated behind `DEVMAP_EXP_CONTEXT_PACK=1` (`1|true|yes|on`).
   - When unset: `tools/list` in `rust/devmap-serve/src/mcp.rs` omits `devmap_context_pack`; `CORE_TOOL_NAMES`, `TOOLS`, `TOOL_NAMES`, and `protocols/devmap/tools.v1.json` are untouched; `devmap build` does not create `<store>.body_fts.sqlite`; `devmap context-pack` refuses with a clear message.
   - No `code_graph.json` schema changes and no persistent vector database.

2. **Two-Channel Deterministic Seeding with `<store>.body_fts.sqlite` Pre-Filter (RRF Fusion)**
   - **Channel A (`symbol_fts`):** Existing DevMap FTS5 symbol-name and docstring retrieval (`ask_fts`, top 64 candidates).
   - **Channel B (`body_bm25`):** `<store>.body_fts.sqlite` SQLite FTS5 sidecar (built and incrementally refreshed by `StoreQueryEngine::build_body_fts_index` during `DEVMAP_EXP_CONTEXT_PACK=1 devmap build`, or lazily on first `devmap context-pack` when missing) pre-filters via `query_body_fts_candidates` (`BODY_FTS_PREFILTER_LIMIT = 24`) before exact deterministic BM25 scoring over candidate file bodies and paths (2.5x path boost, light test/benchmark/vendor downweighting), mapped to the best concrete enclosing symbol per file.
   - Channels are fused with Reciprocal Rank Fusion (`k = 60`, `1.0` FTS + `1.5` body BM25, `1.15x` agreement boost) with deterministic tie-breaking `(score desc, file_path asc, span_start asc, qualified_name asc)`.

3. **Bounded Deterministic CSR Ego-Graph Expansion**
   - Uses `CsrGraphReader` (`rust/devmap-store/src/csr/graph.rs`, mmap on the CSR sidecar when present with fallback to `GenerationEdges::to_csr_reader()`) for outgoing callees and `GenerationEdges::into_target_symbol` for inbound callers.
   - Enforces configurable `max_hops` (default `2`, ceiling `3`), `max_nodes` (default `64`, ceiling `256`), and `min_confidence` (default `1.0`, deterministic rung).

4. **Token-Budgeted Packing & Explicit Omission Accounting**
   - Allocates up to 70% of `token_budget` (default `4,000`) to `focal` verbatim bodies and the remainder to compact `neighbors` skeletons (signature + optional single-line docstring).
   - Emits explicit `omissions` metadata including `budget_exhausted`, `focal_omitted`, and `csr_used`.

---

## 2. Release-Build Offline Evaluation (2026-12-18, Post-FTS5 Sidecar)

### 2.1 Reproducible Commands (`--release`, seed `20261029`)

```bash
# 1. Build release binaries
(cd rust && cargo build --release --locked -p devmap-cli --bin devmap)
(cd rust/rank-eval && cargo build --release --locked)

DEVMAP=rust/target/release/devmap
RE=rust/rank-eval/target/release/rank-eval
WORK=/tmp/cp-eval

# 2. Build DevMap store + <store>.body_fts.sqlite sidecar (DevCouncil HEAD: 3,296 files)
DEVMAP_EXP_CONTEXT_PACK=1 "$DEVMAP" --no-daemon --progress never \
  --db "$WORK/dbs/devcouncil-head.sqlite" build . --json

# 3. Run release context-pack and devmap-ask baselines on DevCouncil stranger queries
"$RE" context-pack --bin "$DEVMAP" --db "$WORK/dbs/devcouncil-head.sqlite" \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --top-k 100 \
  --out "$WORK/runs/devcouncil-head.stranger.context-pack.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --db "$WORK/dbs/devcouncil-head.sqlite" --evidence 0 \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --top-k 100 \
  --out "$WORK/runs/devcouncil-head.stranger.devmap-ask.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --db "$WORK/dbs/devcouncil-head.sqlite" --evidence 1 \
  --queries benchmarks/retrieval-eval/stranger-labeled.jsonl --top-k 100 \
  --out "$WORK/runs/devcouncil-head.stranger.ask-evidence.jsonl"

# 4. Score DevCouncil HEAD against devmap-ask, devmap-ask-evidence, and committed dcgrep (seed 20261029)
"$RE" score --queries benchmarks/retrieval-eval/stranger-labeled.jsonl \
  --corpus benchmarks/retrieval-eval/corpus-W.txt \
  --exclude-prefix docs/ --exclude-suffix .md \
  --label "devcouncil-head W-stranger-nodocs" --baseline devmap-ask \
  --arm "devmap-ask=$WORK/runs/devcouncil-head.stranger.devmap-ask.jsonl" \
  --arm "devmap-ask-evidence=$WORK/runs/devcouncil-head.stranger.ask-evidence.jsonl" \
  --arm "context-pack=$WORK/runs/devcouncil-head.stranger.context-pack.jsonl" \
  --arm "dcgrep=benchmarks/retrieval-eval/runs/stranger.A.W.jsonl" \
  --seed 20261029 --resamples 2000

# 5. End-to-end pinned multi-repo reproduction (DevCouncil@dbd0193a + goreleaser, starship, hono, pdm)
WITH_CONTEXT_PACK=1 RE="$RE" DCGREP=path/to/dcgrep DEVMAP="$DEVMAP" \
  WORK="$WORK" benchmarks/retrieval-eval/reproduce.sh

# Or score opt-in context-pack runs against committed baseline A/ask runs without touching frozen baselines:
WITH_CONTEXT_PACK=1 CP_RUNS="$WORK/runs" OUT="$WORK/results" RE="$RE" \
  benchmarks/retrieval-eval/score.sh
```

### 2.2 Gate Summary (`< 250 ms` p95 & Paired MRR CI `> 0`)

| Gate | Requirement | Measured Result | Verdict |
|---|---|---|---|
| **Latency gate** | Release p95 `< 250 ms` on ~3,000-file repo (`body_fts.sqlite` populated) | DevCouncil HEAD (3,296 files, 3,285 FTS rows / 37.98 MiB): mean **500.2 ms**, p50 **485.2 ms**, **p95 687.3 ms** (DevCouncil@`dbd0193a`, 1,894 files: p95 **393.7 ms**) | **FAIL** |
| **DevCouncil `W-stranger-nodocs` MRR** | 95% bootstrap CI strictly `> 0` vs `devmap-ask` (seed `20261029`) | HEAD: **+0.006 [-0.132, +0.150]** (`0.186` vs `0.180`); pin `dbd0193a`: **+0.053 [-0.063, +0.169]** (`0.227` vs `0.174`) | **FAIL** |
| **DevCouncil `W-stranger-all` MRR** | 95% bootstrap CI strictly `> 0` vs `devmap-ask` (seed `20261029`) | HEAD: **-0.022 [-0.150, +0.106]** (`0.158` vs `0.180`); pin `dbd0193a`: **+0.031 [-0.081, +0.139]** (`0.205` vs `0.174`) | **FAIL** |
| **External multi-language MRR** | Consistent positive paired MRR CIs across `goreleaser`, `starship`, `hono`, `pdm` | Clears zero on `hono` stranger (+0.157/+0.158) and `goreleaser`/`pdm` commit (+0.116/+0.090); includes zero on `goreleaser`/`pdm`/`starship` stranger; **significant regression** on `starship-commit` (-0.099 [-0.191, -0.015] vs `devmap-ask`) and vs `dcgrep` on `hono-commit` (-0.147), `pdm-commit` (-0.093), and `starship-stranger-nodocs` (-0.209) | **FAIL** |

### 2.3 Release Latency, Token Budget, CSR Utilization & Determinism

All runs used the `--release` `devmap` binary (`--no-daemon --no-freshness-walk --progress never`), cold CLI process spawn per query, with `<store>.body_fts.sqlite` built via `DEVMAP_EXP_CONTEXT_PACK=1 devmap build`. Determinism was verified on every repository via repeated runs (`diff -u run1.jsonl run2.jsonl` = 0 diffs).

| Repository (pin) | Indexed files (`body_fts` rows / size) | Slice (n) | `context-pack` mean / p50 / p95 (ms) | `devmap-ask` mean / p50 / p95 (ms) | Tokens mean / 4,000 | Focal / Neighbors mean | Budget exhausted | CSR used | Determinism |
|---|---:|---|---:|---:|---:|---:|---:|---:|---|
| **DevCouncil HEAD** | 3,296 (3,285 / 37.98 MiB) | `stranger` (50) | **500.2 / 485.2 / 687.3** | 953.1 / 951.2 / 987.5 | 3,980 | 5.0 / 26.5 | 50/50 | 50/50 | PASS (0 diffs) |
| **DevCouncil (`dbd0193a`)** | 1,894 (1,891 / 22.73 MiB) | `stranger` (50) | **302.6 / 309.3 / 393.7** | 770.3 / 766.6 / 809.7 | 3,992 | 5.0 / 27.3 | 50/50 | 50/50 | PASS (0 diffs) |
| **DevCouncil (`dbd0193a`)** | 1,894 (1,891 / 22.73 MiB) | `commit` (337) | **347.6 / 342.5 / 468.6** | 787.2 / 765.2 / 881.9 | 3,985 | 5.0 / 28.1 | 337/337 | 337/337 | — |
| **`goreleaser` (`6c40150d`, Go)** | 727 (727 / 4.02 MiB) | `stranger` (15) | **112.6 / 108.2 / 132.6** | 341.0 / 337.6 / 365.3 | 3,982 | 5.0 / 35.5 | 15/15 | 15/15 | PASS (0 diffs) |
| **`goreleaser` (`6c40150d`, Go)** | 727 (727 / 4.02 MiB) | `commit` (148) | **111.4 / 109.4 / 142.8** | 344.4 / 334.4 / 377.5 | 3,941 | 5.0 / 38.5 | 135/148 | 148/148 | — |
| **`starship` (`ebcaaecd`, Rust)** | 769 (747 / 3.44 MiB) | `stranger` (15) | **97.1 / 95.9 / 107.0** | 384.5 / 380.0 / 413.9 | 3,958 | 5.0 / 32.6 | 13/15 | 15/15 | PASS (0 diffs) |
| **`starship` (`ebcaaecd`, Rust)** | 769 (747 / 3.44 MiB) | `commit` (41) | **94.3 / 93.3 / 111.4** | 366.4 / 362.2 / 407.8 | 3,836 | 5.0 / 42.6 | 34/41 | 41/41 | — |
| **`hono` (`f6e5ce14`, TS)** | 508 (507 / 2.56 MiB) | `stranger` (15) | **76.7 / 76.7 / 83.3** | 210.2 / 206.7 / 228.9 | 3,767 | 5.0 / 46.7 | 11/15 | 15/15 | PASS (0 diffs) |
| **`hono` (`f6e5ce14`, TS)** | 508 (507 / 2.56 MiB) | `commit` (232) | **80.4 / 80.3 / 92.0** | 210.0 / 207.5 / 229.4 | 3,751 | 5.0 / 50.6 | 177/232 | 232/232 | — |
| **`pdm` (`944a6f8f`, Python)** | 351 (351 / 1.96 MiB) | `stranger` (15) | **91.6 / 89.5 / 101.6** | 167.8 / 161.0 / 180.1 | 3,983 | 5.0 / 28.9 | 15/15 | 15/15 | PASS (0 diffs) |
| **`pdm` (`944a6f8f`, Python)** | 351 (351 / 1.96 MiB) | `commit` (203) | **104.0 / 94.8 / 164.3** | 164.0 / 162.1 / 181.0 | 3,973 | 5.0 / 33.8 | 198/203 | 203/203 | — |

*Note:* On DevCouncil HEAD, release `devmap-ask --evidence` averaged **1,379.3 ms** (p50 1,342.8 ms, p95 1,420.6 ms). Thus `<store>.body_fts.sqlite` made `context-pack` ~1.9x faster than `devmap-ask` and ~2.8x faster than `devmap-ask --evidence`, yet cold-CLI execution on 3,296 files still exceeds 250 ms p95 (p95 = 687.3 ms).

### 2.4 DevCouncil HEAD (`3,296` files, `stranger-labeled.jsonl`, n = 50, 2,000 resamples, seed `20261029`)

#### `W-stranger-nodocs` (n = 50)

| Arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff vs `devmap-ask` (95% CI) |
|---|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.227 | 0.257 | 0.180 | [0.094, 0.272] | — | — |
| `devmap-ask-evidence` | 0.140 | 0.267 | 0.347 | **0.270** | [0.167, 0.384] | 28/0/22 | **+0.091 [+0.048, +0.144]** |
| `context-pack` | 0.130 | 0.220 | 0.250 | 0.186 | [0.091, 0.289] | 12/10/28 | +0.006 [-0.132, +0.150] |
| `dcgrep` (committed `A`) | 0.070 | 0.310 | 0.390 | 0.215 | [0.143, 0.297] | 30/9/11 | +0.036 [-0.063, +0.135] |

Paired `context-pack` vs `devmap-ask-evidence`: 9/26/15, **-0.084 [-0.214, +0.047]**. Paired `context-pack` vs `dcgrep`: 6/30/14, **-0.029 [-0.106, +0.057]**.

#### `W-stranger-all` (n = 50)

| Arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs `devmap-ask` (W/L/T) | MRR diff vs `devmap-ask` (95% CI) |
|---|---:|---:|---:|---:|---|---|---|
| `devmap-ask` | 0.080 | 0.227 | 0.257 | 0.180 | [0.094, 0.272] | — | — |
| `devmap-ask-evidence` | 0.140 | 0.267 | 0.347 | **0.270** | [0.167, 0.384] | 28/0/22 | **+0.091 [+0.048, +0.144]** |
| `context-pack` | 0.090 | 0.200 | 0.250 | 0.158 | [0.076, 0.251] | 12/10/28 | -0.022 [-0.150, +0.106] |
| `dcgrep` (committed `A`) | 0.050 | 0.290 | 0.370 | 0.188 | [0.121, 0.261] | 30/9/11 | +0.008 [-0.089, +0.104] |

Paired `context-pack` vs `devmap-ask-evidence`: 9/26/15, **-0.112 [-0.231, +0.009]**. Paired `context-pack` vs `dcgrep`: 6/30/14, **-0.030 [-0.087, +0.037]**.

### 2.5 Pinned Multi-Repository Retrieval Results (5,000 resamples, seed `20261029`)

Scored with `benchmarks/retrieval-eval/score.sh` (`WITH_CONTEXT_PACK=1`) against freshly generated release `devmap-ask` (`--evidence 0`) and committed baseline `ask` (`devmap-ask --evidence`) and `A` (`dcgrep rank`) runs.

| Repository & Slice | n | `context-pack` R@1 / R@5 / R@10 | `context-pack` MRR [95% CI] | vs `devmap-ask` MRR diff [95% CI] | vs `ask` (`--evidence`) MRR diff [95% CI] | vs `A` (`dcgrep`) MRR diff [95% CI] |
|---|---:|---:|---|---|---|---|
| **DevCouncil (`dbd0193a`) `commit`** | 337 | 0.238 / 0.531 / 0.597 | 0.467 [0.424, 0.512] | **+0.134 [+0.087, +0.181]** | +0.017 [-0.034, +0.070] | **+0.074 [+0.028, +0.120]** |
| **DevCouncil (`dbd0193a`) `stranger-nodocs`** | 50 | 0.130 / 0.250 / 0.320 | 0.227 [0.130, 0.333] | +0.053 [-0.063, +0.169] | +0.091 [-0.017, +0.205] | +0.012 [-0.063, +0.095] |
| **DevCouncil (`dbd0193a`) `stranger-all`** | 50 | 0.110 / 0.240 / 0.310 | 0.205 [0.114, 0.309] | +0.031 [-0.081, +0.139] | +0.070 [-0.033, +0.179] | +0.018 [-0.047, +0.090] |
| **`goreleaser` (Go) `commit`** | 148 | 0.209 / 0.532 / 0.625 | 0.385 [0.325, 0.448] | **+0.116 [+0.055, +0.177]** | +0.057 [-0.010, +0.124] | +0.029 [-0.039, +0.097] |
| **`goreleaser` (Go) `stranger-nodocs`** | 15 | 0.300 / 0.367 / 0.467 | 0.476 [0.219, 0.733] | +0.260 [-0.051, +0.551] | +0.236 [-0.043, +0.501] | -0.090 [-0.290, +0.098] |
| **`goreleaser` (Go) `stranger-all`** | 15 | 0.100 / 0.333 / 0.433 | 0.262 [0.109, 0.447] | +0.062 [-0.148, +0.256] | +0.022 [-0.171, +0.191] | **+0.166 [+0.042, +0.320]** |
| **`starship` (Rust) `commit`** | 41 | 0.443 / 0.736 / 0.862 | 0.721 [0.603, 0.831] | **-0.099 [-0.191, -0.015]** | **+0.301 [+0.157, +0.441]** | -0.026 [-0.109, +0.060] |
| **`starship` (Rust) `stranger-nodocs`** | 15 | 0.233 / 0.533 / 0.533 | 0.394 [0.199, 0.610] | -0.142 [-0.368, +0.101] | +0.017 [-0.222, +0.256] | **-0.209 [-0.365, -0.082]** |
| **`starship` (Rust) `stranger-all`** | 15 | 0.233 / 0.500 / 0.533 | 0.394 [0.199, 0.610] | -0.142 [-0.368, +0.101] | +0.017 [-0.222, +0.256] | -0.021 [-0.149, +0.135] |
| **`hono` (TS) `commit`** | 232 | 0.204 / 0.552 / 0.614 | 0.544 [0.494, 0.593] | +0.022 [-0.027, +0.073] | **+0.113 [+0.060, +0.167]** | **-0.147 [-0.200, -0.094]** |
| **`hono` (TS) `stranger-nodocs`** | 15 | 0.267 / 0.500 / 0.633 | 0.442 [0.242, 0.655] | **+0.157 [+0.042, +0.295]** | **+0.148 [+0.001, +0.322]** | +0.065 [-0.148, +0.271] |
| **`hono` (TS) `stranger-all`** | 15 | 0.267 / 0.467 / 0.633 | 0.439 [0.239, 0.653] | **+0.158 [+0.044, +0.295]** | +0.145 [-0.003, +0.321] | +0.068 [-0.147, +0.278] |
| **`pdm` (Python) `commit`** | 203 | 0.189 / 0.604 / 0.713 | 0.405 [0.357, 0.455] | **+0.090 [+0.044, +0.137]** | -0.039 [-0.097, +0.018] | **-0.093 [-0.146, -0.041]** |
| **`pdm` (Python) `stranger-nodocs`** | 15 | 0.233 / 0.400 / 0.467 | 0.406 [0.193, 0.640] | +0.053 [-0.110, +0.240] | -0.066 [-0.249, +0.137] | +0.100 [-0.128, +0.315] |
| **`pdm` (Python) `stranger-all`** | 15 | 0.233 / 0.300 / 0.467 | 0.391 [0.173, 0.626] | +0.043 [-0.117, +0.228] | -0.081 [-0.266, +0.126] | **+0.241 [+0.055, +0.452]** |

---

## 3. Historical Trial (#567, 2026-12-15, Debug Build, Pre-FTS5)

For provenance, the initial #567 trial ran an unoptimized debug build over DevCouncil (3,052 files, 57,438 symbols, 222,177 edges) using a full working-tree body scan (no `<store>.body_fts.sqlite` pre-filter) and before `ask_body_fts` (v45) landed in `devmap ask`:
- `W-stranger-nodocs` (n = 50): `context-pack` MRR `0.240` vs `devmap-ask` `0.142` (+0.097 [+0.010, +0.194]) and `dcgrep` `0.201`.
- `W-stranger-all` (n = 50): `context-pack` MRR `0.229` vs `devmap-ask` `0.142` (+0.087 [-0.000, +0.183]).
- Debug latency: mean **4,433.2 ms** (p50 4,353.7 ms, p95 5,158.8 ms).

---

## 4. Why the Release Run Refuted the Hypothesis

1. **The baseline (`devmap ask` + `ask_body_fts` v45) caught up and surpassed `context-pack`:** Since #567, `devmap.sqlite` gained native body-token indexing (`ask_body_fts`). On DevCouncil HEAD, `devmap-ask` rose from `0.142` → `0.180` MRR, and `devmap-ask --evidence` rose from `0.187` → `0.270` MRR (+0.091 [+0.048, +0.144] over plain `devmap-ask`), eliminating the retrieval advantage that motivated a separate experimental tool.
2. **FTS5 pre-filter truncation (`BODY_FTS_PREFILTER_LIMIT = 24`) trades recall for speed:** Capping Channel B to 24 IDF-prefiltered files cut DevCouncil latency ~8.9x (4.43 s → 0.50 s), but reduced DevCouncil `W-stranger-nodocs` MRR from `0.240` (full scan in #567) to `0.186` on HEAD (`0.227` on `dbd0193a`) and still left cold-CLI p95 at 687.3 ms (2.7x over the 250 ms gate).
3. **Mixed external generalization:** Across the four pinned third-party repos, `context-pack` only clears zero vs `devmap-ask` on both stranger slices in `hono` (TypeScript), regresses on `starship` (Rust), and trails `dcgrep` on `hono-commit`, `pdm-commit`, and `starship-stranger-nodocs`.

---

## 5. Ship / Drop Recommendation

**Recommendation: Refuted — recommend `drop` (delete `DEVMAP_EXP_CONTEXT_PACK`, `devmap context-pack`, `devmap_context_pack`, and `<store>.body_fts.sqlite` in a dedicated follow-up cleanup PR).**

- Both pre-stated refutation thresholds fired on the release offline evaluation (`p95 = 687.3 ms >= 250 ms` on DevCouncil HEAD; paired MRR 95% CIs vs `devmap-ask` include zero on both `W-stranger-nodocs` and `W-stranger-all`).
- Do **not** spend paid LLM API dollars running `agenttokens` Arm G or `manvibench --retrieval-arm context_pack`.
- Keep `DEVMAP_EXP_CONTEXT_PACK` gated and off by default in this study PR (with zero changes to `CORE_TOOL_NAMES`, default MCP `tools/list`, or `protocols/devmap/tools.v1.json`), then set `status: "drop"` in `docs/research/ledger.json` in the same PR that removes the experimental flag and code surface.
