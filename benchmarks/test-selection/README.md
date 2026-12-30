# Test selection against executed ground truth

Does the set of tests DevMap selects for a change contain one that fails? The
protocol, thresholds and results are in
[`docs/research/test-selection.md`](../../docs/research/test-selection.md).

```bash
export RTS_WORK=/path/to/workdir          # repos/NAME at the pins in corpus.json; venv-click, venv-werkzeug
python3 oracle.py prepare --repo click    # three clean runs, then samples the faults
python3 oracle.py run --repo click        # runs the full suite on every fault, confirms every failure
python3 arms.py --repo click --devmap ../../rust/target/release/devmap   # --prototype-devmap OLD adds the prototype arm
python3 analyze.py                        # tables, intervals and the pre-stated verdicts
```

The `prototype` arm needs a build from before the rule shipped, which still
reads `DEVMAP_EXP_TEST_SELECTION`. `compare_shipped.py` compares what that build
and the current one list, without executing a test; see
[`results/2026-12-30-shipped-selection.md`](results/2026-12-30-shipped-selection.md).

`oracle.py` never sees a selector and `arms.py` never sees the ground truth.
Mutants run only in throwaway copies under `RTS_WORK/copies`.
