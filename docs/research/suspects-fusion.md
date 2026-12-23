# Study: regression suspects multi-target union & blame-recency rank fusion (`DEVMAP_EXP_SUSPECTS_FUSION`)

- **Study ID**: `suspects-fusion`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_SUSPECTS_FUSION` (environment variable; `1` enables it, off by default)
- **Code references**: `rust/dc-regress/src/suspects.rs`, `rust/dc-regress/src/rank.rs`, `benchmarks/accuracy/run_accuracy.py`
- **Status**: `active` (study passed; awaiting follow-up graduation PR to promote to default-on and remove the flag)
- **Owning loop**: `dc-regress`
- **Measurements**: [20261222-exp-receiver-suspects-fusion/REPORT.md](../../benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md)

## Pre-stated hypothesis

Replacing hard `SymptomAmbiguous` zero-candidate refusals with a bounded multi-target cone union (capped at 32 targets, while preserving `Unavailable::SymptomAmbiguous` as an honesty caveat) and applying a deterministic integer (`u64`) Reciprocal Rank Fusion pass combining static cone rank, `EvidenceClass` body-change evidence, and symptom-file `git blame` recency (when the static cone is small or yields zero blamed commits, reusing the distance-0 blame pass with zero extra git subprocesses) will beat the symptom-file `git blame` recency baseline on Hit@5 and MRR across the pinned 8-repository external corpus within a 1.0 s median wall-time budget.

## Refuting result

The hypothesis is refuted if, on the 40 `git bisect`-verified regression cases across the 8 external repositories (3 deterministic offline repeats), `DEVMAP_EXP_SUSPECTS_FUSION=1` fails to beat `git blame` recency on Hit@5 (`90.0%`) or MRR (`0.660`), leaves non-zero `symptom_ambiguous` zero-candidate refusals, or exceeds a 1.0 s median wall time.

## Baseline comparison

Across 40 `git bisect`-verified regressions in 8 external repositories (3 repeats, `benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md`):

| Arm | Hit@1 | Hit@5 | MRR | `symptom_ambiguous` zero-candidate refusals | Median Wall (s) |
|---|---:|---:|---:|---:|---:|
| `devmap suspects` (default) | 52.5% (21/40) | 72.5% (29/40) | 0.606 | 6 | 0.651 |
| `git blame` recency (symptom file) | 50.0% (20/40) | 90.0% (36/40) | 0.660 | 0 | 0.065 |
| `devmap suspects` (`DEVMAP_EXP_SUSPECTS_FUSION=1`) | **62.5% (25/40)** | **95.0% (38/40)** | **0.752** | **0** | **0.847** |

Default behavior with `DEVMAP_EXP_SUSPECTS_FUSION` unset reproduced the exact `20261221-multirepo` baseline (`72.5%` Hit@5, `0.606` MRR).

## Decision

**Study verdict: PASSED (recommended for adoption). Ledger status: `active` pending graduation PR.** Keep the behavior strictly opt-in behind `DEVMAP_EXP_SUSPECTS_FUSION=1` in this study PR so default CLI/MCP output has zero drift. In a dedicated follow-up graduation PR, promote the multi-target union and RRF rank fusion to default-on, remove `DEVMAP_EXP_SUSPECTS_FUSION` from code, and set the ledger entry status to `adopt`.

## Owning-loop handover spec

- **Owner**: `dc-regress` maintainers.
- **Next step**: Open a focused graduation PR promoting bounded multi-target union and deterministic integer RRF fusion to default in `rust/dc-regress/src/suspects.rs` and `rust/dc-regress/src/rank.rs`, removing `DEVMAP_EXP_SUSPECTS_FUSION`, and updating `docs/research/ledger.json` status to `adopt`.
- **Guardrails**: Preserve the `Unavailable::SymptomAmbiguous` honesty caveat on ambiguous symptom resolution and keep integer-only deterministic ranking with zero extra `git blame` subprocesses.
