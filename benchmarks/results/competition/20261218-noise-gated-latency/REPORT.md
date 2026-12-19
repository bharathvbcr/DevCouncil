# Noise-Gated Latency Run (`20261218-noise-gated-latency`)

- **Date:** 2026-12-18
- **Mode:** `benchmarks/competition_bench.py --mode latency`
- **Corpus:** `devcouncil_scripts` (git corpus of DevCouncil `benchmarks/*.py` and `scripts/*.mjs`, commit `62a18e15d58c`)
- **Arms:** `devmap` vs `devmap_b` (identical binary self-control — `devmap 0.2.5`, build `358514d789fa`, SHA-256 `4eccc551cdaf13e3078ed571a79e3415a3bec8eb0d4f058ac1a7511f47406e7e`, verified before and after run)
- **Skipped edit-capable peers (not installed on host):** `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`
- **Schedule:** Counterbalanced ABBA blocks, 2 blocks (4 samples per arm/scenario)
- **A/A Calibration Noise Floor:** `status: calibrated`, `aa_n: [4, 4]`, `mde_ms: 21.883 ms`, `mde_pct: 5.99%`, `ci95_diff_ms: [-14.89, 23.96] ms` (2,000 bootstrap resamples)
- **Host Load Gate:** `max_load: 8.0`, `rounds_rejected: 0`, `passed: true`

## Pairwise Comparisons

| Comparison | Scenario | Baseline median (ms) | Candidate median (ms) | Delta (ms) | 95% CI (ms) | MDE (ms) | Load gate | Verdict |
|---|---|---:|---:|---:|---:|---:|---|---|
| `devmap_b` vs `devmap` | `edit` | 368.2 | 362.1 | -6.1 | [-26.4, 9.4] | 21.9 | passed | `indistinguishable` (`ci_crosses_zero`) |
| `devmap_b` vs `devmap` | `restore` | 355.1 | 337.3 | -17.8 | [-42.7, 16.6] | 21.9 | passed | `indistinguishable` (`ci_crosses_zero`) |

## Artifacts

- `summary.json` — cell medians, min/med/max spreads, 95% bootstrapped CIs, A/A noise floor, load gate status, and pairwise verdicts
- `latency.json` — full latency summary payload
- `samples.json`, `aa-samples.json` — per-round counterbalanced and A/A calibration samples
- `measurements.jsonl` — raw invocation timing log
- `binaries.json`, `binaries-after.json` — before/after executable SHA-256 verification
- `config.json` — exact run configuration
