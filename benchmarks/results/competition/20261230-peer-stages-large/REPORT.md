# Interleaved stage timings for eleven local code-map tools (large-repo tier, store schema 48)

- Large-repository tier on DevCouncil (multi-language repository with Rust, Go, TypeScript, and Python sources) using a 600 s per-step timeout.
- codebase-memory-mcp and Gortex ran with their resident daemon already started, as both document. Its start-up is in no timing. Every other tool starts a new process for each command.
- Edit time is the re-index after one function is added to one file; it counts only if the tool then finds that function. A caller query counts only if it returns a true caller.
- SCIP (scip-python) and CodeQL (--language=python) extract the repository's Python sources; all multi-language graph tools index the full repository.

Host: Linux 6.18.65 x86_64, 4 cores, 7.8 GiB RAM. Each cell is min (median, max) over 1 repetitions.

| Tool | Version |
| --- | --- |
| DevMap | `devmap 0.2.5 (store schema 48, code graph schema 2, extract schema 159, stack lease format 3, resolution reuse epoch 51, build 464a545aac8f-dirty)` |
| CodeGraph | `1.6.7` |
| codebase-memory-mcp | `codebase-memory-mcp 0.13.0` |
| GitNexus | `1.6.12` |
| Graphify | `graphify 0.9.133` |
| Gortex | `gortex v0.64.14+9c9e5c224` |
| Serena | `Serena 2.1.0` |
| Aider repo-map | `aider 0.86.2` |
| GitHub CodeQL | `CodeQL command-line toolchain release 2.27.7.` |
| Semgrep | `1.190.0` |
| Sourcegraph/SCIP indexers | `scip-python 0.6.8, scip-go 0.2.10, scip-typescript 0.6.2, rust-analyzer 1.100.0` |

## DevCouncil (`464a545aac8f`, 5192 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 73.29 (73.29, 73.29) | 0.17 (0.17, 0.17) | 10931.9 (10931.9, 10931.9) | 77.2 (77.2, 77.2) | unverified | 14.0 (14.0, 14.0) | 400.77 | 1353.4 |
| CodeGraph | 89.46 (89.46, 89.46) | 2.83 (2.83, 2.83) | 16111.3 (16111.3, 16111.3) | 273.7 (273.7, 273.7) | 264.0 (264.0, 264.0) | 4.9 (4.9, 4.9) | 390.16 | 3445.5 |
| codebase-memory-mcp | 97.77 (97.77, 97.77) | 24.99 (24.99, 24.99) | 92264.1 (92264.1, 92264.1) | 2385.3 (2385.3, 2385.3) | 2465.4 (2465.4, 2465.4) | 16.1 (16.1, 16.1) | 547.93 | 1705.2 |
| GitNexus | 568.20 (568.20, 568.20) | 8.30 (8.30, 8.30) | unverified | unverified | unverified | unverified | 987.41 | 5496.5 |
| Graphify | 244.01 (244.01, 244.01) | 172.85 (172.85, 172.85) | 169272.1 (169272.1, 169272.1) | 10748.2 (10748.2, 10748.2) | 10739.4 (10739.4, 10739.4) | unverified | 252.82 | 2932.7 |
| Gortex | unverified | n/a | n/a | n/a | n/a | n/a | n/a | n/a |
| Serena | unverified | n/a | n/a | n/a | n/a | n/a | n/a | n/a |
| Aider repo-map | 230.52 (230.52, 230.52) | 31.72 (31.72, 31.72) | n/a | n/a | n/a | n/a | 69.53 | 2116.5 |
| GitHub CodeQL | 28.66 (28.66, 28.66) | n/a | 27201.7 (27201.7, 27201.7) | 41155.1 (41155.1, 41155.1) | 50097.2 (50097.2, 50097.2) | n/a | 13.11 | 443.8 |
| Semgrep | n/a | n/a | n/a | 6431.4 (6431.4, 6431.4) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 51.92 (51.92, 51.92) | n/a | 49190.3 (49190.3, 49190.3) | n/a | n/a | n/a | 7.72 | 842.6 |

## Unverified cells

| Corpus | Tool | Stage | Verified reps | Reason |
| --- | --- | --- | ---: | --- |
| DevCouncil | devmap | callers | 0/1 | failed cell: DevCouncil-devmap-r0-callers; see 00004-DevCouncil-devmap-r0-callers.stderr |
| DevCouncil | gitnexus | callers | 0/1 | unrecognized gitnexus callers response; native output retained |
| DevCouncil | gortex | cold | 0/1 | exit -15; see 00049-DevCouncil-gortex-r0-cold.stderr |
| DevCouncil | serena | cold | 0/1 | exit 1; see 00051-DevCouncil-serena-r0-cold.stderr |
| DevCouncil | gitnexus | edit | 0/1 | failed cell: DevCouncil-gitnexus-r0-check-edit; see 00033-DevCouncil-gitnexus-r0-check-edit.stderr |
| DevCouncil | gitnexus | mcp_search | 0/1 | unrecognized gitnexus search response; native output retained |
| DevCouncil | graphify | mcp_search | 0/1 | MCP stdout closed before matching response |
| DevCouncil | gitnexus | query_search | 0/1 | unrecognized gitnexus search response; native output retained |
