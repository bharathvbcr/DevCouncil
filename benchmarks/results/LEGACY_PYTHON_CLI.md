# Archived Historical Python-CLI Effectiveness Runs

All `2026*.json` and `2026*.md` files directly under `benchmarks/results/` and
`benchmarks/results/diag/` are **archived historical records** produced by the
retired Python `dev` CLI effectiveness harness (`run_bench.py`, `tasks.py`,
`analyze.py`, `_validate.py`, `calibration_dashboard.py`), which has been
removed from this repository.

## Why these runs are not native DevCouncil evidence

- They drove the retired Python `dev e2e` CLI on single-file toy Python
  functions (`median`, `chunk`, `roman`, etc.), not the shipped native Go and
  Rust binaries (`devmap`, `devcouncil`, `dcverify`).
- Every committed run used `repeats = 1` (zero multi-repeat variance estimates).
- The `20260706T182554Z` run that previously backed the `+0.14` lift claim had
  all 3 Arm B runs crash with
  `AttributeError: 'OptionInfo' object has no attribute 'expanduser'`, yielding
  0% decisive-verdict accuracy (0/1), 0% verdict calibration including
  incomplete (0/3), 61× wall-time overhead, and no Arm C control.

## Current native harness

Current effectiveness evaluation uses the native Go multi-repeat paired A/B/C
harness in [`benchmarks/agenttokens/`](../agenttokens/README.md) with
`-arms A,B,C -reps 3` on real multi-language repositories (Go, TypeScript,
Rust). Native study outputs live in `benchmarks/results/native-abc-*/`.
