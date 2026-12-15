# Agent token study: cl-main

- **Date:** 2026-11-29
- **Model / CLI:** Sonnet 5.5, Claude Code 2.1.332
- **Runs:** 162 valid (9 tasks × 3 arms [V, P, F] × 6 reps), 0 censored, 0 invalid; 100% pass after alias regrade
- **Spend:** ~$7.00 this tag; $23.92 cumulative ledger
- **Source provenance:** Recorded in [`PREREG.md`](../../PREREG.md#caller-study-results-tag-cl-main-2026-11-29). Raw per-run transcripts and `runs.jsonl` stay outside git under `~/.local/share/dc-agent-bench` per [`README.md`](../../README.md).

## Verdicts (preregistered primaries)

- **callers F/V (agent build vs vanilla):** **No detectable token difference** (ratio `0.917`, 95% CI `[0.797, 1.073]`, Bonferroni CI `[0.784, 1.096]`; F lower on 5/8 tasks; leave-one-repo-out `0.85–0.95`, every interval includes 1). Dollar cost is **15.6% higher** (`1.156`, 95% CI `[1.08, 1.23]`).
- **callers P/V (current release vs vanilla):** **Cost and token increase** — tokens `1.259` `[1.15, 1.37]`, cost `1.487` `[1.37, 1.61]`, with **0/54** DevMap adoption.
- **callers F/P (agent build vs current release):** **Improvement over release** — tokens `0.728` `[0.63, 0.85]`, cost `0.777` `[0.72, 0.84]`.

## Was DevCouncil used? (runs that called it / valid runs)

- arm P: 0 / 54
- arm F: 33 / 54

## Runs per arm

| arm | graded (valid) | censored | invalid |
|---|---|---|---|
| V | 54 | 0 | 0 |
| P | 54 | 0 | 0 |
| F | 54 | 0 | 0 |

## Pooled ratios (8 caller tasks, both-pass pairs)

| comparison | tokens | 95% CI | cost | 95% CI |
|---|---|---|---|---|
| F/V (agent build vs vanilla) | 0.917 | [0.797, 1.073] | **1.156** | [1.08, 1.23] |
| P/V (current release vs vanilla) | **1.259** | [1.15, 1.37] | **1.487** | [1.37, 1.61] |
| F/P (agent build vs current release) | **0.728** | [0.63, 0.85] | **0.777** | [0.72, 0.84] |

## Per task (F/V)

| task | stratum | tokens ratio | cost ratio | F used DevMap |
|---|---|---|---|---|
| manvi-callers-pathisinside | callers | 0.77 | 0.97 | 6/6 |
| manvi-callers-parseplacement | callers | 0.78 | 1.18 | 6/6 |
| dc-callers-newgitsession | callers | 0.74 | 1.13 | 6/6 |
| dc-rust-callers-worktreeroot | callers | 0.74 | 1.02 | 2/6 |
| jarvis-callers-readbounded | callers | 0.91 | 1.23 | 6/6 |
| gitpulse-rust-callers-gitobserved | callers | 1.03 | 1.15 | 0/6 |
| gitpulse-callers-withdeadline | callers | 1.18 | 1.25 | 1/6 |
| manvi-callers-truncaterunes | callers | 1.35 | 1.27 | 6/6 |
| manvi-neutral-maxsteps | neutral | 0.77 | 0.93 | 0/6 |

## Interpretation

- **Not supported:** "DevCouncil saves tokens or cost on caller questions" versus vanilla Claude Code.
- **Cause of higher dollar cost despite slightly lower total tokens:** F writes more to the prompt cache (9.7–13.7k cache-write tokens vs 6.9–9.6k for V) from the always-loaded guide and plugin surface.
