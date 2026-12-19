# Offline Semantic Conflict Benchmark (`DEVMAP_EXP_SEMANTIC_CONFLICT`)

Deterministic, zero-network benchmark evaluating static semantic-conflict prediction in `rust/devmap-query/src/merge_queue.rs` and `rust/devmap-query/src/semantic_conflict.rs` against a 30-case multi-language labeled merge-commit corpus (`corpus.json`: 10 Rust, 10 Go, 10 TypeScript).

Every corpus case merges cleanly under textual `git merge-tree --write-tree` (zero textual conflicts). Positive cases (`semantic_conflict`) represent behavioral interference across branches (caller-callee mutations, 2-hop transitive mutations, shared-state override assignments, signature/contract drift, and implicit wire-format drift); negative cases (`clean_merge`) include hard negatives (non-aliasing struct fields with identical leaf names, local variable reassignments, disjoint sibling functions, and benign comments/2-hop logging).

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
