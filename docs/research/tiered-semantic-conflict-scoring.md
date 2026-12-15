# Tiered Semantic Conflict Severity Scoring (Research & Calibration Report)

## 1. Motivation & Context

`devmap-query`'s baseline `query_semantic_conflicts` (`rust/devmap-query/src/stacked.rs`) intersects `git diff --unified=0` hunks with indexed symbol spans and checks direct RoaringBitmap overlap plus 1-hop CSR outgoing edges (`rust/devmap-query/src/overlay.rs`). While fast, it returns only a flat binary conflict flag (`has_conflicts`) with no severity ranking, no refactoring filter, and no empirical precision/recall calibration.

Extending RefFilter (*arXiv:2510.01960*) with deterministic fixed-point severity scoring, this experiment gates tiered semantic conflict scoring behind `DEVMAP_EXP_CONFLICT_SCORING=1` so parallel agent orchestrators and merge queues can separate high-risk API/signature breaks and removals from body edits, distant 2-hop interactions, and behavior-preserving `MovedOnly` refactors.

When `DEVMAP_EXP_CONFLICT_SCORING` is unset or `0`, `query_semantic_conflicts` preserves baseline behavior and JSON wire output byte-for-byte.

## 2. Scoring Model & Calibrated Weights

### 2.1 Symbol Change Classification

Only CSR nodes participating in candidate conflict pairs are lazily classified against the merge-base snapshot (avoiding AST extraction on non-conflicting files). Reusing `declaration_hash` vs. `body_signature.exact` (`diff_check.rs`) and `EvidenceClass` ordering (`dc-regress/src/rank.rs`):

| `ConflictChangeClass` | Band Base (`u64`) | Secondary Bonus (`u64`) | Trigger Condition |
|---|---:|---:|---|
| `removed` | `8_000` | `100` | File deleted or symbol absent in target snapshot |
| `signature_changed` | `6_000` | `80` | `declaration_hash` differs (or `signature` text differs when hashes are absent) |
| `body_changed` | `4_000` | `50` | Declaration unchanged, `body_signature.exact` (or whitespace-normalized span fallback) differs |
| `unknown` | `2_000` | `20` | Parse skipped/failed/partial, or `--no-default-features` build without tree-sitter |
| `moved_only` | `0` | `0` | Declaration and AST body (or whitespace-normalized span) are identical |

### 2.2 Fixed-Point Distance Decay & Tier Thresholds

Using `CONFLICT_SCORE_SCALE = 1_000` (matching `dc-regress/src/rank.rs`) and saturating integer arithmetic:

```text
primary        = max(class_a, class_b)
secondary      = min(class_a, class_b)
distance_decay = 1_000 / (1 + distance)     // d=0 -> 1000, d=1 -> 500, d=2 -> 333
score          = band_base(primary) + distance_decay + secondary_bonus(secondary)
```

Because band bases are spaced by `2_000` and `distance_decay + secondary_bonus <= 1_100 < 2_000`, primary change class strictly dominates hop distance (`MovedOnly` never outranks `Unknown`/`BodyChanged`/`SignatureChanged`/`Removed`), and because `secondary_bonus <= 100 < (500 - 333) = 167`, closer hops strictly outrank farther hops within the same primary change class.

Ties break deterministically by `(score DESC, primary_change_class DESC, distance ASC, symbol_a ASC, symbol_b ASC, via_symbol ASC)`.

| Severity Tier | Score Threshold | Typical Conflict Shapes |
|---|---:|---|
| `critical` | `>= 6_500` | `removed` at distance 0/1/2 (`8_333..9_100`); `signature_changed` at distance 0/1 (`6_500..7_080`) |
| `high` | `5_000..6_499` | `signature_changed` at distance 2 (`6_333..6_413`); `body_changed` direct overlap at distance 0 (`5_000..5_050`) |
| `medium` | `4_500..4_999` | `body_changed` 1-hop caller-callee link (`4_500..4_550`) |
| `low` | `< 4_500` | `body_changed` 2-hop link (`4_333..4_383`); `unknown` at any hop (`2_333..3_020`); `moved_only` at any hop (`333..1_000`) |

### 2.3 Bounded 2-Hop CSR Traversal Guardrails

To prevent quadratic blowups on high-fanout hub symbols during 2-hop expansion (`A -> mid -> B` and `B -> mid -> A`), traversal enforces explicit defaults (`ConflictTraversalBudget::default()`):

- `DEFAULT_CONFLICT_PER_NODE_FANOUT_CAP = 64` outgoing edges inspected per node
- `DEFAULT_CONFLICT_MAX_EDGE_VISITS = 16_384` total 2-hop edge visits
- `DEFAULT_CONFLICT_MAX_CANDIDATES = 2_048` candidate pairs accumulated before capping

When any bound is reached, `SemanticConflictsReport.traversal_budget_exhausted` is set to `true` and traversal stops cleanly.

## 3. Historical Merge-Commit Replay Benchmark

### 3.1 Methodology

Evaluated using `benchmarks/semantic_conflict_replay.py` and `rust/devmap-query/examples/conflict_replay_bench.rs` on `20` recent two-parent merge commits of `bharathvbcr/DevCouncil` (`HEAD` at `cc203919b`, scanning recent merges with both parents touching indexed code files):

1. For each two-parent merge commit `M` with parents `P1`, `P2` and merge-base `B = git merge-base P1 P2`:
   - Ground-truth `merge_break` is computed via `git merge-tree --write-tree P1 P2`: `textual_conflict` when exit code != 0, or `semantic_resolution` when exit code == 0 and the auto-merged tree differs from `M^{tree}`.
   - A scratch DevMap store and CSR sidecar are built at commit `B` covering the touched files.
   - `query_semantic_conflicts_with_scoring` is executed twice on `(P1, P2, Some(B))` — once with `scoring_enabled = false` (baseline 1-hop) and once with `scoring_enabled = true` (tiered 2-hop) — timing each in microseconds.

Reproduction command:

```bash
python3 benchmarks/semantic_conflict_replay.py \
  --repo . \
  --limit 20 \
  --scan 250 \
  --max-files 15 \
  --raw-out /tmp/conflict_replay_raw.json \
  --summary-out /tmp/conflict_replay_summary.json
```

### 3.2 Dataset Summary & Ranking Quality

- **Commits evaluated**: `20` historical two-parent merge commits
- **Ground-truth merge breaks**: `13` (`13` textual conflicts, `0` silent semantic resolutions; `7` clean merges)
- **AUROC**: **`0.9341`**
- **PR-AUC (Average Precision)**: **`0.9423`**
- **Top-k Precision**: **P@5 = `1.000`**, **P@10 = `0.900`**, **P@20 = `0.650`** (base rate `0.650`)

### 3.3 Tier-Level & Hop-Distance Break Rates

| Max Severity Tier | Commits | Merge Breaks | Observed Break Rate |
|---|---:|---:|---:|
| `critical` | 9 | 9 | **100.0%** |
| `high` | 7 | 4 | **57.1%** |
| `medium` | 0 | 0 | 0.0% |
| `low` | 0 | 0 | 0.0% |
| `none` | 4 | 0 | **0.0%** |

| Minimum Conflict Hop Distance | Commits | Merge Breaks | Observed Break Rate |
|---|---:|---:|---:|
| `0` (direct overlap) | 16 | 13 | **81.2%** |
| `1` (1-hop only) | 0 | 0 | 0.0% |
| `2` (2-hop only) | 0 | 0 | 0.0% |
| `none` | 4 | 0 | **0.0%** |

*(Note: 6 of the 20 merge commits also surfaced 2-hop links alongside closer 0/1-hop links — up to 32 2-hop pairs on a single commit — while `min_distance` records the closest link per commit.)*

### 3.4 Precision-Recall Curve & Operating Points

| Score Threshold | TP | FP | Precision | Recall |
|---|---:|---:|---:|---:|
| `>= 9_100` (`removed` + `removed` d=0) | 2 | 0 | **1.0000** | 0.1538 |
| `>= 8_580` (`removed` + `signature_changed` d=1) | 3 | 0 | **1.0000** | 0.2308 |
| `>= 8_550` (`removed` + `body_changed` d=1) | 6 | 0 | **1.0000** | 0.4615 |
| `>= 7_050` (`signature_changed` + `body_changed` d=0) | 8 | 0 | **1.0000** | 0.6154 |
| `>= 7_000` (`signature_changed` + `moved_only` d=0) | 9 | 0 | **1.0000** | 0.6923 |
| `>= 5_050` (`body_changed` + `body_changed` d=0) | 13 | 3 | 0.8125 | **1.0000** |
| `>= 0` (all commits) | 13 | 7 | 0.6500 | 1.0000 |

| Operating Point | TP | FP | FN | TN | Precision | Recall | F1 | FPR |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Baseline (1-hop binary)** | 13 | 3 | 0 | 4 | 0.812 | 1.000 | 0.897 | 0.429 |
| **Tiered (`>= critical`)** | 9 | 0 | 4 | 7 | **1.000** | 0.692 | 0.818 | **0.000** |
| **Tiered (`>= high`)** | 13 | 3 | 0 | 4 | 0.812 | 1.000 | 0.897 | 0.429 |
| **Tiered (`>= medium`)** | 13 | 3 | 0 | 4 | 0.812 | 1.000 | 0.897 | 0.429 |
| **Tiered (`>= low`)** | 13 | 3 | 0 | 4 | 0.812 | 1.000 | 0.897 | 0.429 |

**Recommended policy operating points:**
- **Auto-block / hard merge gate**: `>= critical` achieves **100% precision and 0% false-positive rate** on the replayed corpus while catching 69.2% of true merge breaks.
- **Advisory / triage warning**: `>= high` preserves **100% recall** (matching baseline F1 = 0.897) while cleanly separating the 100%-break `critical` queue from the 57.1%-break `high` queue.

### 3.5 Latency Overhead & Budget Exhaustion

| Metric | Baseline (1-hop binary) | Tiered (`DEVMAP_EXP_CONFLICT_SCORING=1`) | Ratio |
|---|---:|---:|---:|
| Min latency | 584.0 ms (`583_960 us`) | 593.3 ms (`593_308 us`) | 1.02x |
| Median latency | 2,476.8 ms (`2_476_793.5 us`) | 7,554.8 ms (`7_554_762.5 us`) | **3.05x** |
| p95 latency | 19,245.9 ms (`19_245_947.5 us`) | 56,301.0 ms (`56_301_004.7 us`) | 2.93x |
| Commits hitting traversal budget | n/a | **15 / 20** (75%) | — |

The ~3.05x median overhead comes from spawning `git show` and running tree-sitter extraction on the base and head revisions of conflicting files (whereas clean merges with 0 candidate conflicts incur near-zero overhead: 584.0 ms vs. 593.3 ms). The 15/20 budget exhaustion rate on multi-lane integration merges confirms that the per-node fanout cap and edge-visit budget are actively preventing super-linear blowups.

## 4. Guardrails & Rollout Criteria

1. **Opt-in flag remains default-off**: Keep `DEVMAP_EXP_CONFLICT_SCORING=1` opt-in until file-content fetching (`git show` batching via `git cat-file --batch`) and AST extraction caching reduce median overhead below `1.5x` baseline.
2. **Additive wire compatibility**: New fields on `SemanticConflictsReport` (`scoring_enabled`, `caller_callee_2hop_linked_nodes`, `ranked_conflicts`, `tier_summary`, `traversal_budget_exhausted`) use `#[serde(default, skip_serializing_if = ...)]` so daemon clients (`devmap-serve/src/protocol.rs`) and baseline consumers remain unaffected.
3. **Graceful `--no-default-features` fallback**: When tree-sitter parsing is disabled at compile time, modified non-deleted symbols degrade deterministically to `ConflictChangeClass::Unknown` without compile errors or warnings.
