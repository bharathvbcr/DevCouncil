# Research Study: `devmap build --lsp`

- **Study ID**: `devmap-build-lsp`
- **Repository**: `DevCouncil`
- **Flag**: `devmap build --lsp` (opt-in CLI flag; optional future alias `DEVMAP_EXP_LSP`)
- **Code references**: `rust/devmap-cli/src/commands/build.rs` (`--lsp`, `--lsp-timeout`, `--lsp-memory-mb`, `--lsp-max-files`), `rust/devmap-resolve/src/lsp.rs`
- **Status**: `drop`
- **Owning loop**: `devmap-resolve`

## Pre-stated hypothesis

Running an opt-in language-server enrichment pass (`rust-analyzer`, `gopls`,
`pyright`, `typescript-language-server`) over call sites that the tree-sitter
syntax resolver left unresolved will improve cross-file call-graph recall while
keeping wall-clock build time within `--lsp-timeout` (90s default) and RSS
within `--lsp-memory-mb` (2048 MiB default).

### Follow-up iteration hypothesis (post-`6dccc2c43`)

Adding per-edge false-positive diagnostics to `benchmarks/lsp_build_bench.py`
and re-running the 3-round AB/BA benchmark under post-`6dccc2c43` scoring will
identify the exact `LanguageServer` edges causing HIGH-confidence false
positives on `rust/testdata/accuracy/rust/`. Filtering macro-expanded or
`#[cfg(...)]`-shadowed `LanguageServer` false positives in
`rust/devmap-resolve/src/lsp.rs` will restore `rust` fixture precision to
`>= 99.36%` (the tree-sitter baseline precision gate) while preserving the
expected-edge recall lift. If post-fix precision on `rust` remains `< 99.36%`,
this study is refuted and transitions to terminal `drop`.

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

### Post-`6dccc2c43` follow-up evaluation (`20261229-study`)

Committed post-`6dccc2c43` results with per-edge false-positive diagnostics:
- Results: [`benchmarks/results/lsp-accuracy/20261229-study/REPORT.md`](../../benchmarks/results/lsp-accuracy/20261229-study/REPORT.md) and [`benchmarks/results/lsp-accuracy/20261229-study/summary.json`](../../benchmarks/results/lsp-accuracy/20261229-study/summary.json)

1. **Diagnostic re-run before filtering** (`3` interleaved AB/BA cold `--full`
   rounds across all `25` fixtures; `rust-analyzer 1.100.1` on PATH, 9 other
   servers absent exercising `did_not_run`): confirmed `rust` precision dropped
   from `99.38%` (`2` baseline `ReceiverType` FPs) to `94.22%` (`20` FPs; `18`
   `LanguageServer` FPs out of `22` judged edges, `21.74%` aggregate LSP-added
   precision). Per-edge diagnostics attributed `17/18` `LanguageServer` FPs to
   macro-shadowed scopes (`rs.s40`–`rs.s56a`) and `#[cfg(...)]`-gated imports
   (`rs.s70a`, `rs.s70b`), plus `1` trait-overload `forbid` (`rs.g6e`:
   `callers/src/g6two.rs::conv_two_g6 -> callers/src/g6two.rs::Twice.from@232`).
2. **Post-filter re-measurement** after adding `is_rust_macro_or_cfg_shadowed_site`
   in `rust/devmap-resolve/src/lsp.rs` (filtering `rust_cfg_*` abstentions,
   files with cfg-gated imports, and sites preceded by macro/attribute-macro
   invocations in the enclosing caller):

| Metric | Tree-sitter baseline | `devmap build --lsp` (post-filter) | Delta / Notes |
|---|---:|---:|---|
| Fixtures evaluated | 25 | 25 | 2 fixtures (`rust`, `rust-rootcrate`) had `rust-analyzer` run |
| Edge precision (`edges.tsv` HIGH judged) | 99.82% | 99.74% | `rust`: `99.38% -> 99.08%` (LSP-added judged precision: `66.67%`) |
| Overall expected edge recall | 99.42% | 99.56% | +1 newly resolved expected edge (`rust`: `200/201 -> 201/201`, `rs.g6a`) |
| Recall on baseline-missed expected edges | 0.00% | 25.00% (all) / 100.00% (active LSP) | `1/4` across all fixtures; `1/1` on active-LSP fixtures |
| LSP sites resolved / left unresolved | — | 3 / 1,653 | 3 `LanguageServer` edges added (down from 22 after filtering 17 macro/cfg FPs) |
| Median wall time (all fixtures) | 243.95 ms | 243.94 ms | Active-LSP median: `342.56 ms -> 8,189.31 ms` (23.9x; `rust` 8.87s, `rust-rootcrate` 7.51s) |
| Median peak RSS (all fixtures) | 45.70 MiB | 45.08 MiB | Max active-LSP peak RSS: `649.55 MiB` (`rust-analyzer`) |
| Did-not-run count | — | 23 | 2 ran, 22 server did-not-run, 1 skipped language |

Filtering macro-expanded and `#[cfg]`-shadowed Rust sites eliminated all `17`
macro/cfg false positives and raised `rust` precision from `94.22%` to
`99.08%`, but `rust` precision still remains **below the pre-stated `99.36%`
precision gate** (and below the `99.38%` tree-sitter baseline, with `66.67%`
LSP-added judged precision) at a `23.9x` active-LSP wall-time cost and `649.55
MiB` peak RSS for `+1` expected edge (`+0.14 pp` recall).

## Decision

**Status: `drop` (refuted; keep `--lsp` strictly off by default and deprecated).**

The post-`6dccc2c43` follow-up iteration refuted the promotion hypothesis: even
after filtering all `17` macro/cfg-shadowed Rust false positives in
`rust/devmap-resolve/src/lsp.rs`, `rust` precision (`99.08%`) remained below
the `99.36%` gate (`66.67%` precision on LSP-added judged edges) while adding
`23.9x` median wall time (`8.19 s` vs `0.34 s`) and `649.55 MiB` peak RSS for
a single resolved edge. Do **not** promote `--lsp` to default-on; keep the
legacy `--lsp` CLI flags strictly opt-in / off by default in release builds and
deprecated for future removal.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` / `devmap-cli` maintainers.
- **Closure state**: Terminal `drop` recorded in `docs/research/ledger.json`.
  Per-edge false-positive diagnostics remain in `benchmarks/lsp_build_bench.py`
  and macro/cfg-shadowed site filtering remains in `rust/devmap-resolve/src/lsp.rs`.
- **Guardrails**: Keep `--lsp` strictly off by default in release builds;
  preserve honest `did_not_run` accounting when servers are absent or time out;
  never mutate frozen `benchmarks/results/lsp-accuracy/{REPORT.md,summary.json}`.
