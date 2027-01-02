# Study: regression suspects multi-target union & blame-recency rank fusion (`DEVMAP_EXP_SUSPECTS_FUSION`)

- **Study ID**: `suspects-fusion`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_SUSPECTS_FUSION` (removed: fusion is the default and no binary reads the variable any more)
- **Code references**: `rust/dc-regress/src/suspects.rs`, `rust/dc-regress/src/rank.rs`, `benchmarks/accuracy/run_accuracy.py`
- **Status**: `adopt` (graduated to default-on in `dc-regress`; `DEVMAP_EXP_SUSPECTS_FUSION` removed from production code)
- **Owning loop**: `dc-regress`
- **Measurements**: [20261222-exp-receiver-suspects-fusion/REPORT.md](../../benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md) (flag-gated pre-graduation study); [20270102-post-graduation/REPORT.md](../../benchmarks/results/accuracy/20270102-post-graduation/REPORT.md) (shipped default post-graduation verification)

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

The fused row above was measured on the flag-gated binary. The code that shipped as the default differs slightly: it fuses symptom-file blame only inside `Attribution::Attributed(rows)` after `Attribution::BasisMismatch` skips mismatched files (`rust/dc-regress/src/suspects.rs`).

### Post-graduation verification (2027-01-02)

Re-benchmarked offline against current `HEAD` (`aa5cb13e4d16`, default flags, `--cases-dir benchmarks/results/accuracy/20261225-peer-impact --repeats 3 --skip-lsp`, [`benchmarks/results/accuracy/20270102-post-graduation/REPORT.md`](../../benchmarks/results/accuracy/20270102-post-graduation/REPORT.md)):

| Arm | Hit@1 | Hit@5 | MRR | `symptom_ambiguous` zero-candidate refusals | Median Wall (s) |
|---|---:|---:|---:|---:|---:|
| `devmap suspects` (shipped default, `aa5cb13e4d16`) | **62.5% (25/40)** | **95.0% (38/40)** | **0.752** | **0** | **0.376** |
| `git blame` recency (symptom file) | 50.0% (20/40) | 90.0% (36/40) | 0.660 | 0 | 0.039 |

Shipped default `devmap suspects` reproduced exact per-case rank parity with the flag-gated `20261222-exp-receiver-suspects-fusion` arm across all 40 cases (`0` per-case rank diffs, `0` `BasisMismatch` / `BlobMismatch` skips, `0.0%` fatal refusal, `82.5%` `complete: false`), well within the `1.0 s` median wall-time budget (**verdict: PASSED**).

Default behavior with `DEVMAP_EXP_SUSPECTS_FUSION` unset reproduced the exact `20261221-multirepo` baseline (`72.5%` Hit@5, `0.606` MRR).

## Decision

**Study verdict: PASSED. Ledger status: `adopt`.** Bounded multi-target cone union (capped at 32 targets) and deterministic integer RRF rank fusion have been promoted to default-on in `dc-regress`, `DEVMAP_EXP_SUSPECTS_FUSION` has been removed from Rust production code, and the ledger entry is closed as `adopt`.

## Owning-loop handover spec

- **Owner**: `dc-regress` maintainers.
- **Graduation**: Completed — bounded multi-target union (`MAX_AMBIGUOUS_TARGETS = 32`) and deterministic integer RRF fusion (`rank_fused`, `SMALL_CONE_THRESHOLD = 8`) are enabled by default in `rust/dc-regress/src/suspects.rs` and `rust/dc-regress/src/rank.rs`, `DEVMAP_EXP_SUSPECTS_FUSION` is removed, and `docs/research/ledger.json` records `adopt`.
- **Guardrails**: Preserve the `Unavailable::SymptomAmbiguous` honesty caveat on ambiguous symptom resolution and keep integer-only deterministic ranking with zero extra `git blame` subprocesses.
