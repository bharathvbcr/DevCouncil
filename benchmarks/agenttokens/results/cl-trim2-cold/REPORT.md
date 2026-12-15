# Agent token study: cl-trim2-cold

- **Date:** 2026-11-30 (completed `2026-11-30T01:06:00Z`)
- **Binaries:**
  - Arm P (previous trim, not release): `NB/bin/devmap-agent-trim` (`sha256: 6815f367ed6d156b0230affc25f09dccfa13613b78a9b0770a30a19bc267631d`)
  - Arm F (MCP + skills trim): `NB/bin/devmap-agent-trim2` (`sha256: 2f680bcc5194a9eadca1867894dd680abae589cab961c1bd9b4d89fe414ed400`)
- **Runs:** 162/162 valid (9 tasks × 3 arms [V, P, F] × 6 reps), 162/162 pass
- **Cold-cache gates:** Passed — all 135 same-task/arm gaps in `639–701 s` (0 under 300 s); cache writes flat by rep (V 7,887–9,386, mean 8,308; P 9,814–11,479, mean 10,334; F 9,324–10,047, mean 9,668).
- **Source provenance:** Recorded in [`PREREG.md`](../../PREREG.md#mcp-and-skills-trim-result-tag-cl-trim2-cold-completed-2026-11-30-0106z).

## Verdicts (preregistered primaries)

- **all F/P cost (primary for this round):** **No detectable effect** (`0.963`, Bonferroni CI `[0.828, 1.100]`).
- **all F/V tokens:** **No detectable difference** (`0.870`, Bonferroni CI `[0.727, 1.008]`).
- **all F/V cost:** **No cost saving vs vanilla** (`1.035`, Bonferroni CI `[0.921, 1.140]`; remaining fixed overhead ~1,360 cache-write tokens/run).

## Was DevCouncil used?

- arm P: 41 / 54
- arm F: 41 / 54

## Pooled ratios (Bonferroni CI)

| estimate | tasks | ratio | Bonferroni CI |
|---|---|---|---|
| F/P cost (primary) | 9 | 0.963 | [0.828, 1.100] |
| F/P tokens | 9 | 1.010 | [0.765, 1.274] |
| F/P uncached tokens | 9 | 0.942 | [0.856, 1.032] |
| F/V cost | 9 | 1.035 | [0.921, 1.140] |
| F/V tokens | 9 | 0.870 | [0.727, 1.008] |
| P/V cost (P = previous trim build) | 9 | 1.075 | [1.018, 1.131] |
| P/V tokens | 9 | 0.862 | [0.756, 0.992] |
| callers F/V cost | 8 | 1.044 | [0.919, 1.157] |
| callers F/V tokens | 8 | 0.870 | [0.712, 1.022] |
| callers P/V tokens | 8 | 0.835 | [0.740, 0.967] |

## Per-arm means (all tasks)

| arm | mean cache write | mean turns | mean cost |
|---|---|---|---|
| V | 8,308 | 3.57 | $0.0351 |
| P | 10,334 | 2.98 | $0.0379 |
| F | 9,668 | 3.33 | $0.0362 |

## Interpretation

- Trimming duplicate project skills and switching the plugin MCP server to the 7 core tools removed ~749 prompt tokens/session (`F - P = -666` mean cache-write tokens, ~$0.002–$0.003/session), which is smaller than replicate drift and per-task adoption flips.
- **No cost saving vs vanilla Claude Code on caller questions.**
