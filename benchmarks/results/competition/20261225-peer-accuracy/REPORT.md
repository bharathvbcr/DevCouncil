# Direct callers against compiler indexes (`20261225-peer-accuracy`)

- **Date:** 2026-12-25. **Host:** Linux x86_64, 4 cores, 15.7 GiB RAM. No paid API or account was used.
- **Question:** which functions call this one? 30 function names per repository, drawn with the fixed seed `devmap-parity`.
- **Reference:** a SCIP index built by each language's own compiler or type checker, not by any tool under test.
- **Raw data:** [summary.json](summary.json), [accuracy.json](accuracy.json) (every answer), [measurements.jsonl](measurements.jsonl). Reference: [`scip-oracle/20261225`](../../scip-oracle/20261225/).

## All four repositories together

| Tool | Transport | Precision | Recall | F1 | Right answers | Missed callers | Unverified names |
|---|---|---:|---:|---:|---:|---:|---:|
| `codeql` | CLI | 1.000 | 1.000 | 1.000 | 288 of 288 | 0 of 288 | 0 of 120 |
| `codegraph` | CLI | 1.000 | 0.976 | 0.988 | 281 of 281 | 7 of 288 | 0 of 120 |
| `codegraph` | MCP | 1.000 | 0.976 | 0.988 | 281 of 281 | 7 of 288 | 0 of 120 |
| `serena` | MCP | 1.000 | 0.937 | 0.968 | 269 of 269 | 18 of 287 | 1 of 120 |
| `devmap` | CLI | 1.000 | 0.903 | 0.949 | 260 of 260 | 28 of 288 | 0 of 120 |
| `devmap` | MCP | 1.000 | 0.903 | 0.949 | 260 of 260 | 28 of 288 | 0 of 120 |
| `graphify` | MCP | 0.996 | 0.823 | 0.901 | 237 of 238 | 51 of 288 | 0 of 120 |
| `graphify` | CLI | 0.996 | 0.822 | 0.901 | 236 of 237 | 51 of 287 | 1 of 120 |
| `gortex` | CLI | 0.980 | 0.833 | 0.901 | 240 of 245 | 48 of 288 | 0 of 120 |
| `gortex` | MCP | 0.980 | 0.833 | 0.901 | 240 of 245 | 48 of 288 | 0 of 120 |
| `cbm` | CLI | 0.967 | 0.826 | 0.891 | 238 of 246 | 50 of 288 | 0 of 120 |
| `cbm` | MCP | 0.967 | 0.826 | 0.891 | 238 of 246 | 50 of 288 | 0 of 120 |
| `gitnexus` | CLI | 0.995 | 0.726 | 0.839 | 209 of 210 | 79 of 288 | 0 of 120 |
| `gitnexus` | MCP | 0.995 | 0.726 | 0.839 | 209 of 210 | 79 of 288 | 0 of 120 |
| `serena` | CLI | not supported | | | | | |
| `aider` | CLI | not supported | | | | | |
| `aider` | MCP | not supported | | | | | |
| `codeql` | MCP | not supported | | | | | |

An unverified name is one whose answer could not be read or was not given. It counts neither for nor against the tool, so compare scores only with that column in view.

## By repository (precision / recall)

| Tool | Transport | `click` | `zap` | `ripgrep` | `zod` |
|---|---|---:|---:|---:|---:|
| `devmap` | CLI | 1.000 / 0.959 | 1.000 / 1.000 | 1.000 / 0.634 | 1.000 / 1.000 |
| `devmap` | MCP | 1.000 / 0.959 | 1.000 / 1.000 | 1.000 / 0.634 | 1.000 / 1.000 |
| `codegraph` | CLI | 1.000 / 1.000 | 1.000 / 0.990 | 1.000 / 0.915 | 1.000 / 1.000 |
| `codegraph` | MCP | 1.000 / 1.000 | 1.000 / 0.990 | 1.000 / 0.915 | 1.000 / 1.000 |
| `cbm` | CLI | 1.000 / 0.755 | 0.990 / 0.980 | 0.903 / 0.915 | 1.000 / 0.571 |
| `cbm` | MCP | 1.000 / 0.755 | 0.990 / 0.980 | 0.903 / 0.915 | 1.000 / 0.571 |
| `gitnexus` | CLI | 1.000 / 0.755 | 1.000 / 0.918 | 0.977 / 0.592 | 1.000 / 0.571 |
| `gitnexus` | MCP | 1.000 / 0.755 | 1.000 / 0.918 | 0.977 / 0.592 | 1.000 / 0.571 |
| `graphify` | CLI | 1.000 / 0.750 | 1.000 / 0.929 | 0.975 / 0.549 | 1.000 / 1.000 |
| `graphify` | MCP | 1.000 / 0.755 | 1.000 / 0.929 | 0.975 / 0.549 | 1.000 / 1.000 |
| `gortex` | CLI | 1.000 / 0.755 | 0.980 / 1.000 | 0.956 / 0.915 | 1.000 / 0.571 |
| `gortex` | MCP | 1.000 / 0.755 | 0.980 / 1.000 | 0.956 / 0.915 | 1.000 / 0.571 |
| `serena` | MCP | 1.000 / 0.750 | 1.000 / 1.000 | 1.000 / 0.915 | 1.000 / 1.000 |
| `codeql` | CLI | 1.000 / 1.000 | 1.000 / 1.000 | 1.000 / 1.000 | 1.000 / 1.000 |

## What the misses are

- **DevMap** misses 28 callers and names no wrong one. 17 are callers of ripgrep's `bstr`, a method that shares its name with a crate. That answer does say it is incomplete: it lists 23 call sites named `bstr` that it could not resolve. 6 are the macro-built tests below, 2 callers of `preceding`, 1 of `as_slice`, and 2 of click's `get_help_extra`.
- **ripgrep's `raw_output`** is called from tests that the `rgtest!` macro generates. Only CodeQL finds those six callers.
- **click's `get_help_extra`** has 11 callers that hold the object in a variable. CodeGraph and CodeQL find all of them, DevMap 9, and the other tools none.
- **zod's `core._float32(…)`** and similar calls go through a namespace re-export. codebase-memory-mcp, GitNexus and Gortex miss them all.
- **Wrong callers** (codebase-memory-mcp 8, Gortex 5, GitNexus 1, Graphify 1) are mostly calls to a standard-library function with the same name.
- **Serena** finds every caller in zod here, but its answer can depend on load. In 5 runs of this harness it returned nothing for zod's `_float32` twice, both times with other heavy work on the machine. The zod figures are from a repeat with nothing else running. It never found click's `_is_console`, which is unverified here.
- **Graphify's CLI** answers "no unique node match" for click's `_handle_parse_result` even in the form its own message asks for. Its MCP server resolves the same name.

## Reference

| Repository | Language | Commit | Indexer | Names used | Call edges |
|---|---|---|---|---:|---:|
| `click` | python | `656c391b60c93f2cb052967f7e9c66a8d678900d` | scip-python 0.6.8 | 30 of 122 | 53 |
| `zap` | go | `4892335e05f14bce8a98a69a577fcf3844a42623` | scip-go 0.2.10 | 30 of 223 | 98 |
| `ripgrep` | rust | `3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f` | rust-analyzer 1.97.0 | 30 of 462 | 71 |
| `zod` | typescript | `3202cedf255f9cb1df1b790ae481b8aa04009813` | scip-typescript 0.6.2 | 30 of 153 | 86 |

A name is eligible only if the repository defines it once as a function and every use of it was resolved. Left out are names used as a value, in a decorator, at module level only, or inside a nested function the indexer did not define.

## Limits

- 120 names and 288 distinct callers are a small sample, and a few names hold many of the edges. A difference of a few points between tools is not a ranking.
- Names defined more than once are excluded, so this does not test how a tool tells namesakes apart.
- A tool that answered "ambiguous" was asked again with the definition's file and line. Tools that need a file from the start (Serena) got it from their own search.
- SCIP is the reference, so it is not scored. Aider has no caller query. Semgrep has no call graph.
- The timings in the raw data are not a benchmark: click, zap and ripgrep shared the machine with other runs.

## Tools

| Tool | Version | SHA-256 |
|---|---|---|
| `aider` | aider 0.86.2 | `8e202322efdcc4ca…` |
| `cbm` | codebase-memory-mcp 0.13.0 | `5de0b8c9dcf511fe…` |
| `codegraph` | 1.6.7 | `e888db479d999529…` |
| `codeql` | CodeQL command-line toolchain release 2.27.7. | `4cc0b30cb027a9e1…` |
| `devmap` | devmap 0.2.5 (store schema 47, code graph schema 2, extract schema 155, stack lease format 3, resolution reuse epoch 47, build fd3b27d13984) | `03c91fb3eca5093a…` |
| `gitnexus` | 1.6.12 | `e2c96d62b26a1898…` |
| `gortex` | gortex v0.64.14+9c9e5c224 | `61aeb0a7a50b8620…` |
| `graphify` | graphify 0.9.133 | `21cab7eba3cabd89…` |
| `serena` | Serena 2.1.0 | `222c1ccb72f47b88…` |

## Reproduce

```bash
python3 benchmarks/scip_oracle.py --config <repository>.json --out benchmarks/results/scip-oracle/20261225/<repository>.json
python3 benchmarks/competition_bench.py --config <repository>.json --mode accuracy --out <new directory> --cbm-persistence
```

`<repository>/config.json` in this directory holds the paths and options used.
