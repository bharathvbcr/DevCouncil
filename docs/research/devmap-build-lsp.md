# Retroactive Baseline Study: `devmap build --lsp`

- **Study ID**: `devmap-build-lsp`
- **Repository**: `DevCouncil`
- **Flag**: `devmap build --lsp` (CLI flag; optional future alias `DEVMAP_EXP_LSP`)
- **Code references**: `rust/devmap-cli/src/commands/build.rs` (`--lsp`, `--lsp-timeout`, `--lsp-memory-mb`, `--lsp-max-files`), `rust/devmap-resolve/src/lsp.rs` (`LSP_SERVERS`, `fallback_servers_for`), `rust/devmap-store/src/reuse_cache.rs` (`LspFileReuseBlob`, `LspReuseApplied`)
- **Status**: `iterate`
- **Owning loop**: `devmap-resolve`

## Pre-stated hypothesis

Running an opt-in language-server enrichment pass over call sites that the
tree-sitter syntax resolver left unresolved will improve cross-file call-graph
recall while keeping wall-clock build time within `--lsp-timeout` (90s default)
and RSS within `--lsp-memory-mb` (2048 MiB default).

Configured servers in `rust/devmap-resolve/src/lsp.rs`:

- **10 primary servers (`LSP_SERVERS`)**: `rust-analyzer` (`.rs`), `gopls` (`.go`),
  `pyright` (`.py`, `.pyi`), `typescript-language-server` (`.ts`, `.tsx`, `.js`,
  `.jsx`, `.mts`, `.cts`, `.mjs`, `.cjs`), `clangd` (`.c`, `.h`, `.cc`, `.cpp`,
  `.cxx`, `.hh`, `.hpp`, `.hxx`, `.m`, `.mm`, `.metal`, `.cu`, `.cuh`), `jdtls`
  (`.java`), `kotlin-language-server` (`.kt`, `.kts`), `csharp-ls` (`.cs`),
  `ruby-lsp` (`.rb`, `.rake`), and `sourcekit-lsp` (`.swift`).
- **2 fallback servers (`fallback_servers_for`, consulted only on `MissingBinary`)**:
  `omnisharp` (`-lsp`, fallback for `csharp-ls`) and `solargraph` (`stdio`,
  fallback for `ruby-lsp`).

## Refuting result

This study would be refuted (triggering `drop` or further scoping) if, on the
committed accuracy corpus:

- precision on newly added `LanguageServer` / `LanguageServerDispatch` edges
  falls below the syntax resolver baseline without compensating recall gains, or
- median build latency or memory overhead exceeds the budget without a
  measurable recall gain on unresolved sites.

## Baseline comparison

Committed paired evaluation:
`benchmarks/results/accuracy/20261216-multirepo-lsp/REPORT.md` (113 breaking PRs
across 3 pinned external repositories — `BurntSushi/ripgrep` (Rust, 40),
`uber-go/zap` (Go, 33), and `colinhacks/zod` (TypeScript, 40) — run offline with
`--include-lsp-build`, cold `--full --lsp` on `parent_commit`, and warm
incremental `--lsp` reusing the parent store/cache on `commit`).

| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | `walk_incomplete` | `complete: false` |
|---|---:|---:|---:|---:|---:|---:|
| `devmap impact` (syntax-only) | 113 | 19.0% | 33.2% | 24.2% | 85.8% (97) | — |
| `devmap impact` (`--lsp`) | 113 | 18.7% | 35.1% (+1.9 pp) | 24.4% | 84.1% (95, -1.8 pp) | — |
| `devmap blast` (syntax-only) | 113 | 11.8% | 45.4% | 18.7% | 100.0% (113) | 100.0% (113) |
| `devmap blast` (`--lsp`) | 113 | 11.9% | 46.3% (+1.0 pp) | 18.9% | 100.0% (113) | 100.0% (113) |

Per-repository `--lsp` results and build costs:

- **`BurntSushi/ripgrep` (`rust-analyzer`, 40 PRs)**: 92.5% cold / 97.5% warm
  `lsp_ran` (3 cold / 1 warm did-not-run: `timed_out`, `workspace_load_failed`);
  83,065 cold edges added (median 2,486.0/build); 469 warm reuse file hits
  (median 9.0/build); `impact` recall improved **44.3% -> 50.8% (+6.6 pp)**
  (precision 38.6% -> 32.3%) and `blast` recall improved **70.5% -> 73.8%
  (+3.3 pp)**.
- **`uber-go/zap` (`gopls`, 33 PRs)**: 78.8% cold & warm `lsp_ran` (7
  `timed_out` under offline `GOPROXY=off`); 814 cold edges added (median
  8.0/build); 475 warm reuse file hits (median 10.5/build); `impact` (55.4%) and
  `blast` (44.6%) recall delta was `+0.0 pp`.
- **`colinhacks/zod` (`typescript-language-server`, 40 PRs)**: **0.0% `lsp_ran`**
  (40/40 `typescript-language-server: protocol` did-not-run), leaving recall
  unchanged (`impact` 11.4%, `blast` 28.4%).
- **Build latency & peak RSS (all 113 PRs)**:
  - Syntax-only `--full`: median 2.261s (parent) / 2.071s (commit); median peak
    RSS 129.4–130.2 MiB (max 309.7 MiB).
  - Hybrid `--lsp` cold parent (`--full --lsp`): median 11.170s (max 91.977s vs
    90s `--lsp-timeout`); median peak RSS 280.9 MiB (max 864.7 MiB, within the
    2048 MiB `--lsp-memory-mb` cap).
  - Hybrid `--lsp` warm commit (incremental `--lsp`): median 8.409s (**24.7%
    faster** than cold parent via reuse cache; max 91.956s); median peak RSS
    262.7 MiB (max 745.9 MiB).

## Decision

**Status: `iterate` (keep strictly opt-in; do not graduate to default-on yet).**

The paired benchmark refutes immediate default-on adoption: aggregate `impact`
micro recall moved only +1.9 pp (33.2% -> 35.1%, far below the 80% threshold),
`walk_incomplete` dropped only 1.8 pp (85.8% -> 84.1%), cold median build
wall-time increased ~5x (2.26s -> 11.17s), and `typescript-language-server`
failed with `protocol` on 40/40 `zod` cases. However, it also refutes dropping
the feature outright: where `rust-analyzer` ran (`ripgrep`), it added 83,065
edges, raised `impact` recall by +6.6 pp and `blast` recall by +3.3 pp, stayed
well below the 2048 MiB RSS budget (max 864.7 MiB), and the incremental reuse
cache cut median `--lsp` wall-time by 24.7% across 944 reused files.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` / `devmap-cli` maintainers.
- **Next iteration criteria**:
  1. Fix the `typescript-language-server: protocol` failure on TypeScript
     repositories without pre-installed `node_modules` (40/40 `zod` cases).
  2. Investigate why `gopls` edges on `uber-go/zap` yielded +0.0 pp recall delta
     and reduce the 21.2% `gopls: timed_out` rate under offline builds.
  3. Re-run `benchmarks/accuracy/run_accuracy.py --include-lsp-build` and
     re-evaluate for `adopt` or `drop`.
- **Guardrails**: Keep `--lsp` off by default in release builds; preserve
  did-not-run accounting when servers are absent, refused, or time out.
