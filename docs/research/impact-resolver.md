# Study: extended receiver resolution & ranked namesake promotion (`DEVMAP_EXP_IMPACT_RESOLVER`)

- **Study ID**: `impact-resolver`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_IMPACT_RESOLVER` (environment variable; `1` enables it, off by default; companion knob `DEVMAP_EXP_IMPACT_MAX_DEPTH`, default `6`, clamped `1..=12`, only active when `DEVMAP_EXP_IMPACT_RESOLVER=1`)
- **Code references**: `rust/devmap-resolve/src/lib.rs`, `rust/devmap-resolve/src/resolver/receiver_types.rs`, `rust/devmap-resolve/src/resolver/unresolved.rs`, `rust/devmap-query/src/engine.rs`, `benchmarks/accuracy/run_accuracy.py`
- **Status**: `iterate` (study refuted; kept flag-gated off-by-default for reproducibility pending follow-up removal/pivot PR)
- **Owning loop**: `devmap-resolve`
- **Measurements**: [20261222-exp-receiver-suspects-fusion/REPORT.md](../../benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md)

## Pre-stated hypothesis

Extending tree-sitter receiver inference for chained builder calls, imported module attributes/barrel re-exports (`__init__.py`, `index.ts`, `mod.rs`), and same-file class/struct receivers, paired with ranked namesake promotion and a configurable walk depth ceiling (`DEVMAP_EXP_IMPACT_MAX_DEPTH`), will raise `devmap impact` micro recall across the pinned 8-repository external corpus to at least `80.0%` while keeping `walk_incomplete` at or below `50.0%` and micro precision at or above `rg` (`15.1%`).

## Refuting result

The hypothesis is refuted if, on the 80 breaking-PR blast-radius cases across the 8 external repositories (3 deterministic offline repeats), `DEVMAP_EXP_IMPACT_RESOLVER=1` stays below `80.0%` micro recall (or triggers the `< 70.0%` refutation threshold), leaves `walk_incomplete > 50.0%`, or drops micro precision below `rg` (`15.1%`).

## Baseline comparison

Across 80 breaking-PR cases in 8 external repositories (3 repeats, `benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md`):

| Arm | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | Median Wall (s) |
|---|---:|---:|---:|---:|---:|---:|
| `devmap impact` (default) | 17.2% | 43.2% | 24.6% | 51.9% | 82.5% (66/80) | 0.243 |
| `rg` (literal) | 15.1% | 82.4% | 25.5% | 84.4% | — | 0.046 |
| `devmap impact` (`DEVMAP_EXP_IMPACT_RESOLVER=1`) | 10.5% | 54.0% | 17.6% | 63.8% | 80.0% (64/80) | 0.244 |

While micro recall rose +10.8 pp (`43.2% -> 54.0%`, with strong gains on `swift-argument-parser`, `kotlinpoet`, and `click`), all three refutation triggers fired: micro recall remained below `80.0%`, `walk_incomplete` stayed at `80.0%` (64/80), and micro precision fell from `17.2%` to `10.5%`. Default behavior with `DEVMAP_EXP_IMPACT_RESOLVER` unset reproduced the exact `20261221-multirepo` baseline (`43.2%` micro recall, `17.2%` micro precision).

## Decision

**Study verdict: REFUTED (do not promote to default). Ledger status: `iterate` while flag-gated code remains committed for reproducibility.** Do not enable `DEVMAP_EXP_IMPACT_RESOLVER` or `DEVMAP_EXP_IMPACT_MAX_DEPTH` by default. Remaining recall misses are predominantly non-call references (types, imports, constructors, decorators, macros) that require extractor reference-edge coverage rather than deeper call walks or broader namesake promotion.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` and `devmap-query` maintainers.
- **Next step**: Either retire `DEVMAP_EXP_IMPACT_RESOLVER` / `DEVMAP_EXP_IMPACT_MAX_DEPTH` in a follow-up cleanup PR (setting ledger status to `drop` and deleting the flag-gated code) or isolate the high-precision receiver-inference improvements separately from speculative namesake promotion and pair them with extractor reference-edge coverage.
- **Guardrails**: Keep both environment variables strictly opt-in and off by default until retired or replaced.
