# DevCouncil Research Ledger

Every experimental code path in DevCouncil must be bound to a tracked research
study in this directory and registered in [`ledger.json`](ledger.json), which
conforms to [`protocols/research-ledger/v1.schema.json`](../../protocols/research-ledger/v1.schema.json).

## Reserved experimental namespaces

- **Environment variables**: `DEVMAP_EXP_<TOPIC>` (all new runtime experimental toggles in Go or Rust).
- **Cargo features**: `exp-<topic>` in `rust/*/Cargo.toml` manifests. All `exp-*` features **must remain disabled** in `default` features so release builds never activate unverified prototypes.

Legacy opt-in hooks introduced before this contract (`devmap build --lsp`,
`DEVCOUNCIL_LAPPI_ASK`) are tracked with retroactive baseline studies and
migration notes (`devmap-build-lsp` has been evaluated and transitioned to
`iterate`; `lappi-verify-advisory` remains `grandfathered` pending owner
decision).

## Lifecycle

1. **Add an experiment**: Create `docs/research/<topic>.md` with the five required sections below, register it in `docs/research/ledger.json` (`status: "proposed"` or `"active"`), and gate the code behind `DEVMAP_EXP_<TOPIC>` or Cargo feature `exp-<topic>`.
2. **Evaluate**: Record baseline comparisons and refuting results in the study file.
3. **Graduate or retire**: Update `status` to `"adopt"` or `"drop"`, remove the `DEVMAP_EXP_*` / `exp-*` flag from code, and run `npm run check:research-ledger` to verify no dangling flags remain.

## Required study sections

Every `docs/research/<topic>.md` file must include these headings:

- `## Pre-stated hypothesis`
- `## Refuting result`
- `## Baseline comparison`
- `## Decision`
- `## Owning-loop handover spec`

## Registered studies

| Study ID | Flag | Kind | Status | Owning loop | Study |
|---|---|---|---|---|---|
| `devmap-build-lsp` | `devmap build --lsp` | `cli_flag` | `iterate` | `devmap-resolve` | [devmap-build-lsp.md](devmap-build-lsp.md) |
| `lappi-verify-advisory` | `DEVCOUNCIL_LAPPI_ASK` | `env` | `grandfathered` | `devcouncil-verify` | [lappi-verify-advisory.md](lappi-verify-advisory.md) |
| `context-pack` | `DEVMAP_EXP_CONTEXT_PACK` | `env` | `iterate` | `devmap-query` | [context-pack.md](context-pack.md) |
| `change-risk-scoring` | `DEVMAP_EXP_CHANGE_RISK` | `env` | `drop` | `devmap-query` | [change-risk-scoring.md](change-risk-scoring.md) |
| `semantic-conflict-prediction` | `DEVMAP_EXP_SEMANTIC_CONFLICT` | `env` | `drop` | `devmap-query` | [semantic-conflict-prediction.md](semantic-conflict-prediction.md) |
| `hybrid-enrich` | `DEVMAP_EXP_HYBRID_ENRICH` | `env` | `iterate` | `devmap-resolve` | [hybrid-enrich.md](hybrid-enrich.md) |
| `suspects-fusion` | `DEVMAP_EXP_SUSPECTS_FUSION` | `env` | `active` | `dc-regress` | [suspects-fusion.md](suspects-fusion.md) |
| `impact-resolver` | `DEVMAP_EXP_IMPACT_RESOLVER` | `env` | `drop` | `devmap-resolve` | [impact-resolver.md](impact-resolver.md) |
| `test-selection` | `DEVMAP_EXP_TEST_SELECTION` | `env` | `active` | `dc-regress` | [test-selection.md](test-selection.md) |
