# Six-Tool Noise-Gated Latency Run (`20261221-sixtool-latency`)

- **Date:** 2026-12-21
- **Mode:** `benchmarks/competition_bench.py --mode latency --repeat 6 --aa-rounds 4 --max-load 8.0 --cbm-persistence`
- **Host:** Linux 6.18.65 x86_64, 4 cores, 7.8 GiB RAM
- **Corpus:** `devcouncil_scripts` (commit `e5219b5764fd`)
- **Arms (all SHA-256 verified before and after run, zero paid API usage):** `devmap`, `codegraph`, `cbm`, `gitnexus`, `graphify`, `gortex`
- **A/A Calibration Noise Floor:** `status: calibrated`, `aa_n: [4, 4]`, `mde_ms: 87.181 ms`, `mde_pct: 20.49%`, `ci95_diff_ms: [-11.13, 94.07] ms` (2000 bootstrap resamples)
- **Host Load Gate:** `max_load: 8.0`, `rounds_rejected: 0`, `passed: true`

## Pairwise Comparisons (6 counterbalanced rounds)

| Comparison | Scenario | Baseline median (ms) | Candidate median (ms) | Delta (ms) | 95% CI (ms) | MDE (ms) | Load gate | Verdict |
|---|---|---:|---:|---:|---:|---:|---|---|
| `cbm vs devmap` | `edit` | 405.9 | 9636.7 | +9230.8 | [9085.0, 9473.1] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `cbm vs devmap` | `restore` | 311.0 | 9592.5 | +9281.4 | [9074.9, 9333.4] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `codegraph vs devmap` | `edit` | 405.9 | 880.3 | +474.4 | [429.3, 488.2] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `codegraph vs devmap` | `restore` | 311.0 | 865.8 | +554.8 | [529.1, 579.0] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `gitnexus vs devmap` | `edit` | 405.9 | 14952.8 | +14546.9 | [14441.6, 15466.6] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `gitnexus vs devmap` | `restore` | — | — | — | — | 87.2 | passed | `unverified` (`insufficient_samples`) |
| `gortex vs devmap` | `edit` | — | — | — | — | 87.2 | passed | `unverified` (`insufficient_samples`) |
| `gortex vs devmap` | `restore` | — | — | — | — | 87.2 | passed | `unverified` (`insufficient_samples`) |
| `graphify vs devmap` | `edit` | 405.9 | 2262.0 | +1856.1 | [1800.5, 1928.3] | 87.2 | passed | `slower` (`exceeds_noise_floor_and_ci`) |
| `graphify vs devmap` | `restore` | — | — | — | — | 87.2 | passed | `unverified` (`insufficient_samples`) |

## Notes

- `codebase-memory-mcp` (`cbm`) ran with `--persistence true`; persistent store size on `devcouncil_scripts` was 14,730,243 bytes (14.0 MiB).
- `gitnexus` and `graphify` `restore` cells are `unverified` because neither passed post-revert absence verification (GitNexus retained the reverted symbol; Graphify exited non-zero on missing symbol lookup).
- `gortex` requires a running resident daemon; in isolated per-arm `GORTEX_HOME`, cold reindex exited non-zero and its cells are recorded as `unverified` (`insufficient_samples`).

## Artifacts

- `summary.json`, `latency.json`, `provenance.json`, `samples.json`, `aa-samples.json`, `measurements.jsonl`, `binaries.json`, `binaries-after.json`, `config.json`
