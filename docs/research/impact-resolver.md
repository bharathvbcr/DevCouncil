# Study: extended receiver resolution & ranked namesake promotion (`DEVMAP_EXP_IMPACT_RESOLVER`)

- **Study ID**: `impact-resolver`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_IMPACT_RESOLVER` (environment variable, removed; companion knob `DEVMAP_EXP_IMPACT_MAX_DEPTH`, default `6`, clamped `1..=12`, also removed)
- **Code references**: none on `main`; the measured implementation is commit `b6d6c4b70` (`rust/devmap-resolve`, `rust/devmap-query/src/engine.rs`)
- **Status**: `drop` (study refuted; the code and both variables were removed before merging)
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

**Study verdict: REFUTED. Ledger status: `drop`.** The flag also changed the edges stored at build time without being part of the reuse key, so an index built with it could have kept those edges in later default builds. Remaining recall misses are predominantly non-call references (types, imports, constructors, decorators, macros) that require extractor reference-edge coverage rather than deeper call walks or broader namesake promotion.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` and `devmap-query` maintainers.
- **Next step**: Any new attempt should separate the receiver inference from the speculative namesake promotion, and pair it with extractor coverage of non-call references.
- **Guardrails**: A new flag that changes stored edges must be part of the reuse key.
