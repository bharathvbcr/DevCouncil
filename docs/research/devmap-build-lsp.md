# Research Study: `devmap build --lsp`

- **Study ID**: `devmap-build-lsp`
- **Repository**: `DevCouncil`
- **Flag**: `devmap build --lsp` (opt-in CLI flag; optional future alias `DEVMAP_EXP_LSP`)
- **Code references**: `rust/devmap-cli/src/commands/build.rs` (`--lsp`, `--lsp-timeout`, `--lsp-memory-mb`, `--lsp-max-files`), `rust/devmap-resolve/src/lsp.rs`
- **Status**: `iterate`
- **Owning loop**: `devmap-resolve`

## Pre-stated hypothesis

Running an opt-in language-server enrichment pass (`rust-analyzer`, `gopls`,
`pyright`, `typescript-language-server`) over call sites that the tree-sitter
syntax resolver left unresolved will improve cross-file call-graph recall while
keeping wall-clock build time within `--lsp-timeout` (90s default) and RSS
within `--lsp-memory-mb` (2048 MiB default).

## Refuting result

This study would be refuted (blocking `adopt` / triggering `drop` or further
scoping) if, on the committed accuracy corpus (`rust/testdata/accuracy/`):

- precision on newly added `LanguageServer` / `LanguageServerDispatch` edges
  falls below the syntax resolver baseline, or
- median build latency or memory overhead exceeds the budget without a
  measurable recall gain on unresolved sites.

On the committed offline evaluation below, **the precision guardrail blocks
`adopt`**: on the `rust` fixture, `rust-analyzer` resolved the single
baseline-missed expected edge (`194/195 -> 195/195`), but also emitted
`LanguageServer` edges on macro/cfg-forbid probe sites, dropping judged HIGH
edge precision from `99.36%` to `94.01%` (`25.00%` precision on LSP-added
judged edges).

## Baseline comparison

Committed offline benchmark harness and artifacts:
- Script: [`benchmarks/lsp_build_bench.py`](../../benchmarks/lsp_build_bench.py)
- Results: [`benchmarks/results/lsp-accuracy/REPORT.md`](../../benchmarks/results/lsp-accuracy/REPORT.md) and [`benchmarks/results/lsp-accuracy/summary.json`](../../benchmarks/results/lsp-accuracy/summary.json)

Reproduced offline (`3` interleaved AB/BA cold `--full` rounds per fixture across
all `25` fixtures with `edges.tsv` under `rust/testdata/accuracy/`, zero paid API
spend; local servers on `PATH`: `rust-analyzer 1.100.1`, `gopls v0.25.0`; 8
other language servers absent to exercise `did_not_run` accounting).

The figures below were measured at commit
`358514d789faedd13f6ea7d72ad0cf983a9bea1c`; resolver and fixture changes made
after it are not reflected. The results record edge counts, not which edges were
wrong, so attributing the `rust` false positives to macro/cfg-gated probe sites
cannot be checked from `summary.json` alone. That run also counted forbidden
edges below HIGH confidence against precision; the script no longer does, so a
new run may report a higher figure for either arm:

| Metric | Tree-sitter baseline | `devmap build --lsp` | Delta / Notes |
|---|---:|---:|---|
| Fixtures evaluated | 25 | 25 | 5 fixtures had a local LSP server run |
| Edge precision (`edges.tsv` HIGH judged) | 99.82% | 98.28% | `rust`: 99.36% -> 94.01% (LSP-added judged precision: 25.00%) |
| Overall expected edge recall | 99.41% | 99.56% | +1 newly resolved expected edge (`rust`: 194/195 -> 195/195) |
| Recall on baseline-missed expected edges | 0.00% | 25.00% (all) / 100.00% (active LSP) | 1/4 across all fixtures; 1/1 on active-LSP fixtures |
| LSP sites resolved / left unresolved | — | 24 / 1,589 | 24 `LanguageServer` edges added |
| Median wall time (all fixtures) | 198.60 ms | 196.63 ms | Active-LSP median: 228.29 ms -> 7,219.87 ms (31.6x; `rust` 8.4s, `go` 15.6s) |
| Median peak RSS (all fixtures) | 41.87 MiB | 42.40 MiB | Max active-LSP peak RSS: 640.04 MiB (`rust-analyzer`) |
| Did-not-run count | — | 21 | 5 ran, 19 server did-not-run, 2 skipped languages |

Wall time (`<= 15.6 s` vs 90s default `--lsp-timeout`) and peak RSS
(`<= 640.0 MiB` vs 2048 MiB default `--lsp-memory-mb`) stayed within budget, and
missing servers were cleanly accounted as `did_not_run` rather than zero edges.
However, `gopls` added 0 edges on `go` (where tree-sitter already scored
`61/61`) at 68x wall-time cost, and `rust-analyzer` lowered `rust` judged
precision on macro/cfg-gated probe sites.

## Decision

**Status: `iterate` (strictly opt-in, off by default).**

Do **not** promote `--lsp` to default-on. Keep `--lsp`, `--lsp-timeout`,
`--lsp-memory-mb`, and `--lsp-max-files` strictly opt-in while `devmap-resolve`
addresses macro/cfg-shadowed LSP edge precision and measures additional local
servers (`pyright`, `typescript-language-server`, `sourcekit-lsp`). If a
subsequent iteration fails to restore LSP-added edge precision at or above the
tree-sitter baseline (`>= 99.36%` on `rust`), transition this study to `drop`
and deprecate the `--lsp` flags.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` / `devmap-cli` maintainers.
- **Next iteration criteria**: Filter macro-expanded and cfg-shadowed
  `LanguageServer` edges that violate `forbid` / namesake rules on
  `rust/testdata/accuracy/rust/`, re-run `benchmarks/lsp_build_bench.py`, and
  promote to `adopt` only if LSP-added edge precision matches or exceeds the
  tree-sitter baseline with positive recall lift; otherwise transition to `drop`.
- **Guardrails**: Keep `--lsp` off by default in release builds; preserve
  did-not-run accounting when servers are absent or time out.
