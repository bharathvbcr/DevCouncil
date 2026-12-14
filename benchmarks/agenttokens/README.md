# agenttokens: does DevCouncil save an agent tokens?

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
GATE_FLAGS="-devcouncil /path/to/devcouncil -devcouncil-sha256 <sha> \
  -dcverify /path/to/dcverify -dcverify-sha256 <sha> \
  -dcstore /path/to/dcstore -dcstore-sha256 <sha>"
$B prepare -arms VDAG $GATE_FLAGS       # sealed V/D/A/G trees per task, DevCouncil install, leak check
$B validate -times 3                    # hidden tests: fail before, pass after, 3/3
$B smoke -arms VDAG -model claude-haiku-5-5 $GATE_FLAGS # wiring: V has no MCP, D has devmap, A/G have devmap+devcouncil
$B run -tag pilot -arms VDAG -tasks <ids> -reps 1 $GATE_FLAGS # pilot: per-run cost
$B run -tag main -arms VDAG -reps 5 -jobs 2 -cap-usd 75 $GATE_FLAGS
$B analyze -tag main                    # results/main/REPORT.md and summary.json
```

Arms:
- `V`: vanilla Claude Code (no DevCouncil binaries, MCP entries, or instruction files)
- `D` / `P`: DevMap base build (quickstart / plugin)
- `E` / `F`: DevMap agent build (quickstart / plugin)
- `A` / `G`: exploratory native verification-gate arms (`devmap` + `devcouncil integrate claude --apply` + `dcverify` + `dcstore`) in `advisory` (`A`) or `enforce` (`G`) gate mode (pass the same `GATE_FLAGS` to `prepare`, `smoke`, and `run`; record a dated amendment in `PREREG.md` before running a confirmatory gate study)

Work trees, snapshots, raw transcripts and the spend ledger live under
`~/.local/share/dc-agent-bench`, outside every repository, so no parent
`CLAUDE.md` can reach a run. `-cap-usd` is enforced across every tag through
the ledger, and a run that the remaining cap cannot cover at the per-run ceiling
(`-run-cap-usd`, default $4) is refused.

The tasks come from the owner's repositories at the commits pinned in
`tasks.json`. Each edit task is a real fix, reversed in a fresh one-commit
repository so its history cannot leak the answer.
