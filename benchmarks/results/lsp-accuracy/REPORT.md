# Offline `devmap build` vs `devmap build --lsp` Accuracy Benchmark

- **Commit**: `358514d789faedd13f6ea7d72ad0cf983a9bea1c`
- **Platform**: `linux/x86_64`
- **Rounds per arm**: `3` (interleaved AB/BA, cold `--full` builds)
- **Local language servers on PATH**: `rust-analyzer`, `gopls`
- **Unavailable servers (exercising did-not-run)**: `pyright`, `typescript-language-server`, `clangd`, `jdtls`, `kotlin-language-server`, `csharp-ls`, `ruby-lsp`, `sourcekit-lsp`

## Aggregate Summary

| Metric | Tree-sitter baseline | `--lsp` | Delta / Notes |
|---|---:|---:|---|
| Fixtures evaluated | 25 | 25 | 5 fixture(s) had a local LSP server run |
| Edge precision (`edges.tsv` HIGH judged) | 99.82% | 98.28% | LSP-added judged precision: 25.00% |
| Overall expected edge recall | 99.41% | 99.56% | +1 newly resolved expected edge(s) |
| Recall on baseline-missed expected edges (all fixtures) | 0.00% | 25.00% | 1/4 |
| Recall on baseline-missed expected edges (active-LSP fixtures) | 0.00% | 100.00% | Active local servers only |
| LSP sites resolved / left unresolved | — | 24 / 1589 | 24 `LanguageServer` edges added |
| Median build wall time (all fixtures) | 198.60 ms | 196.63 ms | Active-LSP median: 228.29 ms -> 7219.87 ms |
| Median peak RSS (all fixtures) | 41.87 MiB | 42.40 MiB | Max active-LSP peak RSS: 640.04 MiB |
| Did-not-run count (servers + skipped languages) | — | 21 | 5 ran, 19 server did-not-run, 2 skipped languages |

## Per-Fixture Breakdown

| Fixture | Base Prec | LSP Prec | Base Recall | LSP Recall | Unresolved Recall | LSP Edges | Base Wall (ms) | LSP Wall (ms) | Base RSS (MiB) | LSP RSS (MiB) | Ran / DNR |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `c` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 281.1 | 199.9 | 38.0 | 37.8 | 0 / 1 |
| `cpp` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 313.7 | 207.3 | 39.5 | 39.6 | 0 / 1 |
| `csharp` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 271.8 | 203.6 | 40.2 | 40.0 | 0 / 1 |
| `go` | 100.00% | 100.00% | 61/61 | 61/61 | 0/0 | 0 | 228.3 | 15558.7 | 43.5 | 85.9 | 1 / 0 |
| `go-rootpkg` | 100.00% | 100.00% | 8/8 | 8/8 | 0/0 | 0 | 188.6 | 850.4 | 39.6 | 91.7 | 1 / 0 |
| `html` | 100.00% | 100.00% | 6/6 | 6/6 | 0/0 | 0 | 211.0 | 194.1 | 44.5 | 44.4 | 0 / 1 |
| `java` | 100.00% | 100.00% | 8/8 | 8/8 | 0/0 | 0 | 198.6 | 182.9 | 38.7 | 38.7 | 0 / 1 |
| `javascript` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 195.3 | 196.4 | 42.2 | 42.0 | 0 / 1 |
| `kotlin` | 100.00% | 100.00% | 49/49 | 49/49 | 0/0 | 0 | 225.2 | 228.7 | 44.9 | 45.1 | 0 / 2 |
| `kotlin-flavors` | 100.00% | 100.00% | 3/3 | 3/3 | 0/0 | 0 | 187.6 | 183.0 | 38.5 | 38.7 | 0 / 1 |
| `kotlin-gaps` | 100.00% | 100.00% | 15/15 | 15/15 | 0/0 | 0 | 186.5 | 187.2 | 41.1 | 42.2 | 0 / 1 |
| `php` | 100.00% | 100.00% | 4/4 | 4/4 | 0/0 | 0 | 177.8 | 182.7 | 37.9 | 38.9 | 0 / 0 |
| `python` | 100.00% | 100.00% | 68/68 | 68/68 | 0/0 | 0 | 236.0 | 241.7 | 47.4 | 47.6 | 0 / 1 |
| `python-hatch` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 192.9 | 188.8 | 42.1 | 42.4 | 0 / 1 |
| `python-nomanifest` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 195.8 | 192.6 | 41.1 | 42.1 | 0 / 1 |
| `python-ruff` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 187.6 | 189.4 | 41.9 | 42.6 | 0 / 1 |
| `python-setupcfg` | 100.00% | 100.00% | 1/1 | 1/1 | 0/0 | 0 | 193.1 | 190.2 | 42.2 | 42.2 | 0 / 1 |
| `ruby` | 100.00% | 100.00% | 4/4 | 4/4 | 0/0 | 0 | 181.5 | 180.9 | 38.8 | 39.0 | 0 / 1 |
| `rust` | 99.36% | 94.01% | 194/195 | 195/195 | 1/1 | 23 | 332.2 | 8424.2 | 52.4 | 640.0 | 1 / 0 |
| `rust-cargopaths` | 100.00% | 100.00% | 5/5 | 5/5 | 0/0 | 0 | 180.1 | 181.1 | 40.6 | 41.4 | 0 / 0 |
| `rust-rootcrate` | 100.00% | 100.00% | 2/2 | 2/2 | 0/0 | 1 | 182.1 | 7219.9 | 40.3 | 557.3 | 1 / 0 |
| `svelte` | 100.00% | 100.00% | 15/15 | 15/15 | 0/0 | 0 | 220.3 | 217.7 | 46.6 | 46.5 | 0 / 2 |
| `svelte-scope` | 100.00% | 100.00% | 16/16 | 16/16 | 0/0 | 0 | 199.1 | 196.6 | 43.4 | 43.6 | 0 / 1 |
| `swift` | 100.00% | 100.00% | 114/117 | 114/117 | 0/3 | 0 | 254.6 | 255.0 | 49.5 | 49.7 | 0 / 1 |
| `ts` | 100.00% | 100.00% | 82/82 | 82/82 | 0/0 | 0 | 248.6 | 1053.9 | 50.6 | 130.5 | 1 / 1 |
