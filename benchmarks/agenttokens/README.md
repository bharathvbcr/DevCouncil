# agenttokens: does DevCouncil save an agent tokens?

> **DEPRECATED:** This standalone harness is deprecated. DevMap lift evaluation
> has been unified into `bharathvbcr/Manvi`'s multi-provider, OS-contained
> `manvibench` harness (`manvi/cmd/manvibench/` with `--devmap-mode=off|on`,
> `--devmap-bin`, and `--devmap-sha256`), using multi-language external
> repository fixtures in `bench/tasks-devmap/`, repository regression
> verification in `python3 -m mh.bench verify`, and bootstrapped `wall_s`,
> token, cost, and pass-rate lift reporting with an identical-repeat
> noise-floor gate in `bench/compare.py`.
>
> See `bharathvbcr/Manvi: docs/research/devmap-agent-lift.md` for the unified
> protocol and refuting study results. [PREREG.md](PREREG.md) is preserved here
> as the historical record of the `cl-main` study.

A paired A/B harness: the same headless Claude Code session, same model, prompt
and toolchain, on the same task tree, with (arm D) and without (arm V)
DevCouncil installed. It measures total tokens (every model, cache included) and
dollars from Claude Code's own result event, and grades each run (hidden tests
for edit tasks, a verified key for read-only tasks). The protocol, strata, gates
and the rule for when a saving may be claimed are fixed in [PREREG.md](PREREG.md).

Run from this directory (the module is outside go.work, so GOWORK=off):

```bash
GOWORK=off go test ./...
GOWORK=off go build -o ~/.local/share/dc-agent-bench/agenttokens .
B=~/.local/share/dc-agent-bench/agenttokens
$B prepare                              # sealed V/D trees per task, DevCouncil install, leak check
$B validate -times 3                    # hidden tests: fail before, pass after, 3/3
$B smoke -model claude-haiku-5-5        # wiring: V has no MCP, D has devmap connected
$B run -tag pilot -tasks <ids> -reps 1  # pilot: per-run cost
$B run -tag main -reps 3 -jobs 2 -cap-usd 75
$B analyze -tag main                    # results/main/REPORT.md and summary.json
```

Work trees, snapshots, raw transcripts and the spend ledger live under
`~/.local/share/dc-agent-bench`, outside every repository, so no parent
`CLAUDE.md` can reach a run. `-cap-usd` is enforced across every tag through
the ledger, and a run that the remaining cap cannot cover at the per-run ceiling
(`-run-cap-usd`, default $4) is refused.

The tasks come from the owner's repositories at the commits pinned in
`tasks.json`. Each edit task is a real fix, reversed in a fresh one-commit
repository so its history cannot leak the answer.
