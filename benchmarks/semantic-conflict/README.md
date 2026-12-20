# Offline Semantic Conflict Benchmark (`DEVMAP_EXP_SEMANTIC_CONFLICT`)

Deterministic, zero-network benchmark evaluating static semantic-conflict prediction in `rust/devmap-query/src/merge_queue.rs` against:

1. `corpus.json` (`devmap-semantic-conflict-v1`): 30 synthetic multi-language labeled merge-commit cases (10 Rust, 10 Go, 10 TypeScript) preserved as an immutable Trial 1 baseline.
2. `corpus_v2_historical.json` (`devmap-semantic-conflict-v2-historical`): 25 historical open-source merge commits mined from 6 pinned non-owner repositories across Rust (`serde-rs/json`), Go (`stretchr/testify`, `hashicorp/hcl`, `prometheus/client_golang`), and TypeScript (`immerjs/immer`, `gvergnaud/ts-pattern`) where `git merge-tree --write-tree` succeeds cleanly and test/compiler execution supplies ground-truth labels.
3. `report_v2_historical.json`: reproducible 5-repeat release-build benchmark report comparing all five arms on `corpus_v2_historical.json` (`$0.00` spend).

**Study outcome (`drop`)**: Trial 2 on `corpus_v2_historical.json` refuted `exp_hybrid` (`F1 gain = -0.0202 < +0.05`, `FPR delta = +16.66 pp > +15.0 pp`). See [`../../docs/research/semantic-conflict-prediction.md`](../../docs/research/semantic-conflict-prediction.md) for the full audit. Both corpora and the benchmark report are preserved for reproducibility and future baseline comparisons.

## Running

```bash
# Build devmap CLI (once)
(cd rust && cargo build --release -p devmap-cli)

# Run offline benchmark (uses scratch SQLite DBs in /tmp; never mutates .devcouncil/)
python3 benchmarks/semantic-conflict/run_benchmark.py \
  --devmap rust/target/release/devmap \
  --repeats 5

# Run corpus & metric unit tests
python3 -m unittest benchmarks/semantic-conflict/test_semantic_conflict.py
```

## Arms

| Arm | `DEVMAP_EXP_SEMANTIC_CONFLICT` | Description |
|---|---|---|
| `git_merge_tree` | *(n/a)* | Textual 3-way merge baseline (`git merge-tree --write-tree`) |
| `baseline` | `0` | Existing `merge_queue.rs` CSR dirty-bitmap + 1-hop baseline |
| `exp_callgraph` | `callgraph` | Ablation (`arXiv:2310.04269`): 2-hop call-graph + unaliased override assignments |
| `exp_alias` | `alias` | Ablation (`arXiv:2507.20081`): scoped alias-filtered override assignments + signature drift |
| `exp_hybrid` | `1` | Combined 2-hop call-graph + signature drift + scoped alias-filtered override assignments |
