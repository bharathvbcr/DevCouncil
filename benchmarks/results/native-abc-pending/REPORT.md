# Native Multi-Repeat A/B/C Effectiveness Study — Pending First Live Run

> **Status: PENDING** — The retired Python-CLI `+0.14` lift figure
> (`benchmarks/results/20260706T182554Z.md`, `repeats=1`, 3 toy Python tasks,
> 3/3 Arm B CLI crashes) has been retired. This directory holds the committed
> native study scaffold (`repeats=3`, zero Arm B fatal crashes, Arm A/B/C
> paired design) awaiting the first live LLM sweep with operator API
> credentials. Live LLM sweeps are intentionally excluded from pull-request CI.

## Study Protocol

- **Harness:** `benchmarks/agenttokens/` (native Go)
- **Shipped native binaries (Arm B):** `devmap`, `devcouncil verify`, `dcverify` (no Python CLI)
- **Arms:**
  - **Arm A:** Raw coding agent with terse prompt (baseline)
  - **Arm B:** Native DevCouncil loop (`devmap`, `devcouncil verify`, `dcverify`)
  - **Arm C:** Raw coding agent with elaborated prompt control
- **Repeats:** `repeats >= 3` (`-reps 3`, enforced for all publishable campaigns), interleaved via rotated Latin square on clean sealed workspaces
- **Languages covered in `tasks.json`:** Go, TypeScript, Rust (real multi-file repositories)
- **Budget guardrails:** `-cap-usd 75` cumulative ledger cap, `-run-cap-usd 4` per-run ceiling
- **Statistics:** Paired bootstrap 95% confidence intervals for `B vs A` and `B vs C`, leave-one-repo-out sensitivity checks, Arm B verdict calibration (precision, recall, incomplete rate, fatal crash count), token cost, and wall-clock overhead

## Running the First Live Sweep

```bash
cd benchmarks/agenttokens
GOWORK=off go build -o ~/.local/share/dc-agent-bench/agenttokens .
B=~/.local/share/dc-agent-bench/agenttokens

$B prepare  -arms A,B,C
$B validate -times 3
$B smoke    -arms A,B,C -model claude-haiku-5-5
$B run      -tag native-abc-v1 -arms A,B,C -reps 3 -jobs 1 -cap-usd 75 -run-cap-usd 4
$B analyze  -tag native-abc-v1
```

Copy `summary.json`, `REPORT.md`, and run metadata into
`benchmarks/results/native-abc-v1/` and regenerate plots:

```bash
GOWORK=off go run -C benchmarks/plots . -root "$(git rev-parse --show-toplevel)"
```
