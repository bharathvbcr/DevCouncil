# Retroactive Baseline Study: `devmap build --lsp`

- **Study ID**: `devmap-build-lsp`
- **Repository**: `DevCouncil`
- **Flag**: `devmap build --lsp` (grandfathered CLI flag; optional future alias `DEVMAP_EXP_LSP`)
- **Code references**: `rust/devmap-cli/src/commands/build.rs` (`--lsp`, `--lsp-timeout`, `--lsp-memory-mb`, `--lsp-max-files`)
- **Status**: `grandfathered`
- **Owning loop**: `devmap-resolve`

## Pre-stated hypothesis

Running an opt-in language-server enrichment pass (`rust-analyzer`, `gopls`,
`pyright`, `typescript-language-server`) over call sites that the tree-sitter
syntax resolver left unresolved will improve cross-file call-graph recall while
keeping wall-clock build time within `--lsp-timeout` (90s default) and RSS
within `--lsp-memory-mb` (2048 MiB default).

## Refuting result

This study would be refuted (triggering `drop` or further scoping) if, on the
committed accuracy corpus (`rust/testdata/accuracy/`):

- precision on newly added `LanguageServer` / `LanguageServerDispatch` edges
  falls below the syntax resolver baseline, or
- median build latency or memory overhead exceeds the budget without a
  measurable recall gain on unresolved sites.

## Baseline comparison

No committed precision, recall, or cost evaluation currently exists in
`benchmarks/` for `--lsp` versus the default tree-sitter-only `devmap build`
pipeline. Default `devmap build` leaves `--lsp` disabled, and missing or hung
language servers are reported as did-not-run rather than zero edges.

## Decision

**Status: `grandfathered` (pending evaluation for `adopt` / `iterate` / `drop`).**

The public `--lsp` CLI flags remain backward-compatible and strictly opt-in.
They must not become default-on until a committed benchmark comparison is
recorded in `benchmarks/` and this study is updated to `adopt`.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` / `devmap-cli` maintainers.
- **Graduation criteria**: Commit reproducible precision, recall, latency, and
  memory measurements on the accuracy corpus, then update `status` to `adopt`
  (or `drop` and deprecate the `--lsp` flags).
- **Guardrails**: Keep `--lsp` off by default in release builds; preserve
  did-not-run accounting when servers are absent or time out.
