# Offline `devmap build` vs `devmap build --lsp` Accuracy Benchmark

- **Commit**: `464a545aac8fd954abc03c930d2f5bf8d12d5607`
- **Platform**: `linux/x86_64`
- **Rounds per arm**: `3` (interleaved AB/BA, cold `--full` builds)
- **Local language servers on PATH**: `rust-analyzer`
- **Unavailable servers (exercising did-not-run)**: `gopls`, `pyright`, `typescript-language-server`, `clangd`, `jdtls`, `kotlin-language-server`, `csharp-ls`, `ruby-lsp`, `sourcekit-lsp`

## Aggregate Summary

| Metric | Tree-sitter baseline | `--lsp` | Delta / Notes |
|---|---:|---:|---|
| Fixtures evaluated | 25 | 25 | 2 fixture(s) had a local LSP server run |
| Edge precision (`edges.tsv` HIGH judged) | 99.82% | 99.74% | LSP-added judged precision: 66.67% |
| Overall expected edge recall | 99.42% | 99.56% | +1 newly resolved expected edge(s) |
| Recall on baseline-missed expected edges (all fixtures) | 0.00% | 25.00% | 1/4 |
| Recall on baseline-missed expected edges (active-LSP fixtures) | 0.00% | 100.00% | Active local servers only |
| LSP sites resolved / left unresolved | — | 3 / 1653 | 3 `LanguageServer` edges added |
| Median build wall time (all fixtures) | 243.95 ms | 243.94 ms | Active-LSP median: 342.56 ms -> 8189.31 ms |
| Median peak RSS (all fixtures) | 45.70 MiB | 45.08 MiB | Max active-LSP peak RSS: 649.55 MiB |
| Did-not-run count (servers + skipped languages) | — | 23 | 2 ran, 22 server did-not-run, 1 skipped languages |

## Per-Fixture Breakdown

| Fixture | Base Prec | LSP Prec | Base Recall | LSP Recall | Unresolved Recall | LSP Edges | Base Wall (ms) | LSP Wall (ms) | Base RSS (MiB) | LSP RSS (MiB) | Ran / DNR |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `c` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 243.6 | 236.9 | 42.0 | 40.4 | 0 / 1 |
| `cpp` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 240.6 | 243.9 | 44.2 | 42.6 | 0 / 1 |
| `csharp` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 235.2 | 228.5 | 43.8 | 44.7 | 0 / 1 |
| `go` | 100.00% | 100.00% | 61/61 | 61/61 | 0/0 | 0 | 284.4 | 281.6 | 47.6 | 47.2 | 0 / 1 |
| `go-rootpkg` | 100.00% | 100.00% | 8/8 | 8/8 | 0/0 | 0 | 249.3 | 248.0 | 43.5 | 41.7 | 0 / 1 |
| `html` | 100.00% | 100.00% | 6/6 | 6/6 | 0/0 | 0 | 243.3 | 241.9 | 47.5 | 47.6 | 0 / 0 |
| `java` | 100.00% | 100.00% | 8/8 | 8/8 | 0/0 | 0 | 237.9 | 229.0 | 43.4 | 42.7 | 0 / 1 |
| `javascript` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 243.9 | 260.1 | 46.2 | 45.8 | 0 / 1 |
| `kotlin` | 100.00% | 100.00% | 49/49 | 49/49 | 0/0 | 0 | 288.8 | 269.2 | 50.6 | 48.9 | 0 / 2 |
| `kotlin-flavors` | 100.00% | 100.00% | 3/3 | 3/3 | 0/0 | 0 | 233.8 | 234.6 | 43.4 | 41.4 | 0 / 1 |
| `kotlin-gaps` | 100.00% | 100.00% | 15/15 | 15/15 | 0/0 | 0 | 247.9 | 241.4 | 46.0 | 45.4 | 0 / 1 |
| `php` | 100.00% | 100.00% | 4/4 | 4/4 | 0/0 | 0 | 233.9 | 232.1 | 43.0 | 40.8 | 0 / 0 |
| `python` | 100.00% | 100.00% | 68/68 | 68/68 | 0/0 | 0 | 311.4 | 291.6 | 50.8 | 51.0 | 0 / 1 |
| `python-hatch` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 258.9 | 251.7 | 45.7 | 44.8 | 0 / 1 |
| `python-nomanifest` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 241.9 | 239.8 | 45.5 | 44.0 | 0 / 1 |
| `python-ruff` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 244.3 | 243.4 | 45.8 | 44.5 | 0 / 1 |
| `python-setupcfg` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 241.1 | 240.1 | 45.5 | 45.0 | 0 / 1 |
| `ruby` | 100.00% | 100.00% | 4/4 | 4/4 | 0/0 | 0 | 238.9 | 224.8 | 42.5 | 41.2 | 0 / 1 |
| `rust` | 99.38% | 99.08% | 200/201 | 201/201 | 1/1 | 2 | 445.5 | 8865.5 | 58.1 | 649.5 | 1 / 0 |
| `rust-cargopaths` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 239.2 | 234.1 | 45.7 | 45.1 | 0 / 0 |
| `rust-rootcrate` | 100.00% | 100.00% | 2/2 | 2/2 | 0/0 | 1 | 239.6 | 7513.1 | 44.0 | 560.0 | 1 / 0 |
| `svelte` | 100.00% | 100.00% | 15/15 | 15/15 | 0/0 | 0 | 273.9 | 268.3 | 48.5 | 48.4 | 0 / 2 |
| `svelte-scope` | 100.00% | 100.00% | 16/16 | 16/16 | 0/0 | 0 | 248.8 | 248.0 | 47.7 | 46.9 | 0 / 1 |
| `swift` | 100.00% | 100.00% | 114/117 | 114/117 | 0/3 | 0 | 319.7 | 317.5 | 54.7 | 53.1 | 0 / 1 |
| `ts` | 100.00% | 100.00% | 82/82 | 82/82 | 0/0 | 0 | 304.6 | 303.5 | 54.4 | 55.3 | 0 / 2 |

## False-Positive Edge Diagnostics (HIGH Confidence)

| Fixture | Arm | Source | Target | Confidence | Resolution | Rule Kind | Row ID |
|---|---|---|---|---:|---|---|---|
| `rust` | `baseline` | `scopes/src/c46.rs::attr_module` | `scopes/src/p_da.rs::Dup.mk16` | 1.00 | `ReceiverType` | `forbid_any_tier` | `rs.s46a` |
| `rust` | `baseline` | `scopes/src/c46b.rs::attr_fn` | `scopes/src/p_da.rs::Dup.mk16` | 1.00 | `ReceiverType` | `forbid_any_tier` | `rs.s46b` |
| `rust` | `lsp` | `callers/src/g6two.rs::conv_two_g6` | `callers/src/g6two.rs::Twice.from@232` | 0.90 | `LanguageServer` | `forbid` | `rs.g6e` |
| `rust` | `lsp` | `scopes/src/c46.rs::attr_module` | `scopes/src/p_da.rs::Dup.mk16` | 1.00 | `ReceiverType` | `forbid_any_tier` | `rs.s46a` |
| `rust` | `lsp` | `scopes/src/c46b.rs::attr_fn` | `scopes/src/p_da.rs::Dup.mk16` | 1.00 | `ReceiverType` | `forbid_any_tier` | `rs.s46b` |
