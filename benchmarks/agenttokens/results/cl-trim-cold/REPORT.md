# Agent token study: cl-trim-cold

- **Date:** 2026-11-29 (completed `2026-11-29T23:08:00Z`)
- **Binary (F):** `NB/bin/devmap-agent-trim` (`sha256: 6815f367ed6d156b0230affc25f09dccfa13613b78a9b0770a30a19bc267631d`, 1,680-byte trimmed guide)
- **Runs:** 108/108 valid (9 tasks × 2 arms [V, F] × 6 reps), 108/108 pass
- **Spend:** $30.28 cumulative ledger across all tags
- **Cold-cache gates:** Passed — all 90 same-task/arm gaps > 300 s (p10 612 s, median 703 s, 0 under 300 s); cache writes flat by rep (V 7,929–9,540, mean 8,740; F 9,856–11,530, mean 10,660).
- **Source provenance:** Recorded in [`PREREG.md`](../../PREREG.md#cold-cache-rerun-result-tag-cl-trim-cold-completed-2026-11-29-2308z).

## Verdicts (preregistered primaries)

- **all F/V tokens:** **No detectable difference** (`0.846`, Bonferroni CI `[0.686, 1.031]`; every leave-one-repo-out CI crosses 1).
- **all F/V cost:** **Parity / no saving** (`1.046`, Bonferroni CI `[0.948, 1.148]`). Note: `cl-trim2-cold` later re-measured this same binary as arm P at `1.075 [1.018, 1.131]` vs V, so cost parity did not replicate.

## Was DevCouncil used?

- arm F: 43 / 54 (up from 33 / 54 in `cl-main`)

## Pooled ratios (Bonferroni CI)

| estimate | tasks | ratio | Bonferroni CI |
|---|---|---|---|
| all F/V cost | 9 | 1.046 | [0.948, 1.148] |
| all F/V tokens | 9 | 0.846 | [0.686, 1.031] |
| callers F/V cost | 8 | 1.027 | [0.927, 1.136] |
| callers F/V tokens | 8 | 0.808 | [0.657, 0.990] |
| neutral (maxsteps) F/V cost | 1 | 1.211 | — |
| all F/V uncached tokens | 9 | 1.188 | [1.105, 1.261] |

## Interpretation

- A cost-saving claim vs vanilla Claude Code is **not supported**.
- On caller questions F used fewer turns (2 vs 3) and paid them back in a larger cold cache write (+1.9k tokens over V). On the neutral task where DevMap was not used, F cost `1.211×` V.
