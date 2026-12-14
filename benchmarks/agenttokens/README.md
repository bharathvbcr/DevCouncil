# agenttokens: native paired A/B/C effectiveness and token harness

A native Go paired benchmark harness that runs headless Claude Code sessions on
real multi-language repositories (Go, TypeScript, Rust) with clean sealed
workspaces, interleaved rotated Latin-square arm order, hidden-test grading,
spend caps, and bootstrap confidence intervals.

It supports two paired study modes:
- **Native A/B/C effectiveness (`-arms A,B,C -reps 3`)**: replaces the retired
  Python `run_bench.py` harness.
  - **Arm A:** raw agent with terse prompt (no DevCouncil binaries or MCP).
  - **Arm B:** native `devmap` + `devcouncil verify` + `dcverify` loop (shipped
    Go/Rust binaries only; fatal CLI crashes invalidate the run and never count
    as a clean pass).
  - **Arm C:** raw agent with elaborated prompt control (`elaborated_prompt`).
  - Aggregates pass-rate lift with paired bootstrap 95% CIs (`B vs A`, `B vs C`),
    leave-one-repo-out sensitivity checks, Arm B verdict calibration (precision,
    recall, decisive accuracy, incomplete rate, fatal crash count), wall-clock
    seconds, tokens, and cost.
  - Publishable campaigns enforce `-reps >= 3`.
- **Token study (`-arms V,D,P` / `-arms V,E,F`)**: compares vanilla Claude Code
  (arm V) against DevMap quickstart/plugin builds (arms D/P/E/F); protocol fixed
  in [PREREG.md](PREREG.md).

Run from this directory (the module is outside `go.work`, so `GOWORK=off`):

```bash
GOWORK=off go test ./...
GOWORK=off go build -o ~/.local/share/dc-agent-bench/agenttokens .
B=~/.local/share/dc-agent-bench/agenttokens

# Native multi-repeat A/B/C effectiveness sweep:
$B prepare  -arms A,B,C
$B validate -times 3
$B smoke    -arms A,B,C -model claude-haiku-5-5
$B run      -tag native-abc-v1 -arms A,B,C -reps 3 -jobs 1 -cap-usd 75 -run-cap-usd 4
$B analyze  -tag native-abc-v1   # writes summary.json and REPORT.md
```

Work trees, snapshots, raw transcripts and the spend ledger live under
`~/.local/share/dc-agent-bench`, outside every repository, so no parent
`CLAUDE.md` can reach a run. `-cap-usd` is enforced across every tag through
the ledger, and a run that the remaining cap cannot cover at the per-run ceiling
(`-run-cap-usd`, default $4) is refused.

The tasks come from real repositories at the commits pinned in `tasks.json`
(spanning Go, TypeScript, and Rust). Each edit task is a real fix, reversed in
a fresh one-commit repository so its history cannot leak the answer.
