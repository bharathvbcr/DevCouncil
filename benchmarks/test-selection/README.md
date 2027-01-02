# Test selection against executed ground truth

Does the set of tests DevMap selects for a change contain one that fails? The
protocol, thresholds and results are in
[`docs/research/test-selection.md`](../../docs/research/test-selection.md).

```bash
export RTS_WORK=/path/to/workdir          # repos/NAME at the pins in corpus.json; venv-click, venv-werkzeug
python3 oracle.py prepare --repo click    # three clean runs, then samples the faults
python3 oracle.py run --repo click        # runs the full suite on every fault, confirms every failure
python3 arms.py --repo click --devmap ../../rust/target/release/devmap
python3 analyze.py                        # tables, intervals and the pre-stated verdicts
```

`oracle.py` never sees a selector and `arms.py` never sees the ground truth.
The rule the study adopted is on in every build, so `blast` measures it. To compare
with the prototype it came from, pass `--prototype` a `devmap` built at `5c946751`;
`analyze.py --subject prototype` needs that arm. `compare_shipped.py` takes the same
two builds and compares what they list for each fault, without executing a test; the
2027-01-02 post-graduation comparison across all nine repositories is recorded in
[`results/2027-01-02-compare-shipped.md`](results/2027-01-02-compare-shipped.md).
Mutants run only in throwaway copies under `RTS_WORK/copies`.
