# Interleaved stage timings for eleven local code-map tools (small-repo tier, store schema 48)

- codebase-memory-mcp and Gortex ran with their resident daemon already started, as both document. Its start-up is in no timing. Every other tool starts a new process for each command.
- Edit time is the re-index after one function is added to one file; it counts only if the tool then finds that function. A caller query counts only if it returns a true caller.
- SCIP has no query command, so it has no search or caller time. CodeQL's index is rebuilt in full after an edit.
- Still returned the removed symbol after the edit was reverted and the index refreshed: GitNexus on click, GitNexus on ripgrep, GitNexus on zap, GitNexus on zod.

Host: Linux 6.18.65 x86_64, 4 cores, 7.8 GiB RAM. Each cell is min (median, max) over 2 repetitions.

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

## click (`656c391b60c9`, 179 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 1.26 (1.27, 1.29) | 0.05 (0.05, 0.05) | 473.6 (479.6, 485.6) | 42.2 (42.4, 42.6) | 46.6 (46.8, 47.0) | 2.7 (2.8, 2.8) | 10.77 | 123.5 |
| CodeGraph | 3.89 (4.28, 4.67) | 0.76 (0.78, 0.80) | 1599.0 (1694.5, 1790.1) | 254.2 (264.6, 275.0) | 274.5 (281.0, 287.6) | 3.2 (3.5, 3.7) | 7.96 | 329.9 |
| codebase-memory-mcp | 7.59 (7.75, 7.91) | 5.58 (5.72, 5.86) | 7900.6 (8129.8, 8358.9) | 2362.7 (2373.7, 2384.8) | 2334.3 (2344.6, 2354.9) | 15.0 (15.0, 15.0) | 18.8 | 189.8 |
| GitNexus | 23.82 (26.67, 29.52) | 6.59 (6.72, 6.85) | 15190.3 (15198.8, 15207.4) | 950.9 (957.8, 964.7) | 919.7 (941.9, 964.0) | 104.0 (104.1, 104.1) | 37.22 | 1035.9 |
| Graphify | 6.11 (6.17, 6.23) | 1.09 (1.11, 1.14) | 4884.7 (4890.7, 4896.8) | 758.7 (773.6, 788.4) | 750.9 (775.9, 800.9) | unverified | 6.61 | 221.6 |
| Gortex | 6.35 (6.38, 6.41) | 0.19 (0.19, 0.19) | 572.3 (576.8, 581.3) | 267.1 (275.6, 284.0) | 146.4 (155.5, 164.5) | 8.6 (8.7, 8.8) | 50.34 | 526.0 |
| Serena | unverified | n/a | n/a | n/a | n/a | n/a | n/a | n/a |
| Aider repo-map | 8.02 (8.04, 8.06) | 6.94 (6.95, 6.96) | n/a | n/a | n/a | n/a | 0.37 | 287.2 |
| GitHub CodeQL | 16.21 (16.47, 16.73) | n/a | 14836.3 (15933.4, 17030.5) | 11010.0 (11220.2, 11430.4) | 15244.0 (15508.9, 15773.7) | n/a | 6.48 | 360.1 |
| Semgrep | n/a | n/a | n/a | 3199.9 (3368.9, 3537.9) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 21.81 (22.12, 22.43) | n/a | 21383.9 (22614.4, 23844.9) | n/a | n/a | n/a | 4.4 | 563.7 |

## zap (`4892335e05f1`, 174 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 0.96 (1.01, 1.05) | 0.05 (0.05, 0.05) | 722.9 (733.9, 745.0) | 39.0 (40.0, 41.0) | 45.4 (45.5, 45.6) | 3.0 (3.1, 3.2) | 8.12 | 102.2 |
| CodeGraph | 2.80 (2.86, 2.93) | 0.75 (0.76, 0.76) | 1500.8 (1504.8, 1508.8) | 265.8 (269.4, 272.9) | 257.4 (267.2, 277.0) | 3.8 (3.9, 4.0) | 7.29 | 339.9 |
| codebase-memory-mcp | 7.00 (7.45, 7.91) | 5.35 (5.40, 5.45) | 7040.6 (7349.6, 7658.5) | 2363.9 (2427.5, 2491.1) | 2466.8 (2467.3, 2467.9) | 15.2 (15.6, 15.9) | 12.79 | 163.0 |
| GitNexus | 24.34 (24.80, 25.26) | 6.65 (6.69, 6.72) | 17735.4 (18677.5, 19619.6) | 978.8 (979.6, 980.5) | 975.0 (979.3, 983.7) | 110.0 (110.3, 110.6) | 36.19 | 1037.3 |
| Graphify | 2.76 (2.77, 2.78) | 1.04 (1.06, 1.08) | 3330.1 (3331.4, 3332.7) | 617.2 (625.2, 633.2) | 606.2 (607.3, 608.4) | unverified | 5.94 | 152.7 |
| Gortex | 24.21 (24.49, 24.76) | 0.21 (0.22, 0.24) | 1097.8 (1102.3, 1106.8) | 293.4 (308.8, 324.1) | 150.4 (154.1, 157.9) | 21.7 (22.3, 22.8) | 157.64 | 632.0 |
| Serena | unverified | n/a | n/a | n/a | n/a | n/a | n/a | n/a |
| Aider repo-map | 8.33 (8.46, 8.59) | 6.84 (6.86, 6.87) | n/a | n/a | n/a | n/a | 0.53 | 283.4 |
| GitHub CodeQL | 36.57 (40.81, 45.05) | n/a | 29575.4 (29952.4, 30329.3) | 6501.7 (15200.3, 23898.8) | 7146.0 (16216.1, 25286.1) | n/a | 10.19 | 1038.9 |
| Semgrep | n/a | n/a | n/a | 3189.7 (3216.9, 3244.0) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 21.10 (21.11, 21.12) | n/a | 2416.5 (2430.3, 2444.2) | n/a | n/a | n/a | 130.36 | 279.0 |

## ripgrep (`3e85c6c148fd`, 231 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 2.24 (2.31, 2.38) | 0.05 (0.05, 0.05) | 1650.8 (1708.1, 1765.3) | 42.8 (43.8, 44.9) | 51.4 (54.3, 57.3) | 3.3 (3.4, 3.4) | 15.8 | 178.5 |
| CodeGraph | 5.54 (5.97, 6.40) | 0.75 (0.76, 0.77) | 2420.0 (2627.4, 2834.9) | 241.4 (251.3, 261.1) | 280.5 (283.1, 285.8) | 3.2 (3.5, 3.8) | 16.68 | 551.6 |
| codebase-memory-mcp | 8.53 (8.88, 9.23) | 5.82 (5.98, 6.14) | 9545.7 (9593.7, 9641.7) | 2359.9 (2363.4, 2367.0) | 2412.2 (2440.4, 2468.6) | 15.9 (16.6, 17.4) | 26.56 | 215.5 |
| GitNexus | 34.76 (35.19, 35.63) | 6.29 (6.47, 6.66) | 22150.0 (23002.3, 23854.6) | 961.0 (967.9, 974.9) | 954.6 (965.8, 977.0) | 93.1 (100.4, 107.7) | 52.88 | 1210.0 |
| Graphify | 4.51 (4.59, 4.67) | 1.15 (1.19, 1.24) | 4682.0 (4808.0, 4934.0) | 815.6 (855.3, 895.0) | 809.0 (835.6, 862.2) | unverified | 9.16 | 289.8 |
| Gortex | 10.52 (12.23, 13.95) | 0.20 (0.20, 0.21) | 4111.4 (4263.7, 4415.9) | 267.5 (272.2, 277.0) | 153.4 (158.8, 164.2) | 16.9 (17.2, 17.5) | 105.77 | 807.6 |
| Serena | 13.93 (16.35, 18.78) | 3.95 (4.06, 4.18) | 4053.8 (4201.2, 4348.5) | n/a | n/a | 308.2 (312.2, 316.2) | 127.8 | 904.9 |
| Aider repo-map | 10.24 (11.55, 12.85) | 6.79 (6.97, 7.15) | n/a | n/a | n/a | n/a | 0.76 | 305.4 |
| GitHub CodeQL | 172.97 (188.71, 204.45) | n/a | 170231.2 (174972.6, 179714.1) | 43993.7 (75906.9, 107820.0) | unverified | n/a | 96.77 | 1807.9 |
| Semgrep | n/a | n/a | n/a | 3274.1 (4153.5, 5033.0) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 29.26 (31.02, 32.78) | n/a | 21261.4 (21290.3, 21319.3) | n/a | n/a | n/a | 127.75 | 1193.7 |

## zod (`3202cedf255f`, 748 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 3.98 (4.03, 4.07) | 0.06 (0.06, 0.06) | 2795.7 (2912.7, 3029.8) | 51.7 (52.2, 52.8) | 70.2 (70.6, 71.0) | 3.3 (3.3, 3.3) | 27.06 | 215.6 |
| CodeGraph | 10.18 (11.40, 12.63) | 0.81 (0.82, 0.83) | 4765.7 (4778.0, 4790.4) | 247.0 (253.1, 259.2) | 251.9 (252.4, 252.9) | 3.5 (3.6, 3.6) | 43.86 | 778.8 |
| codebase-memory-mcp | 9.57 (9.68, 9.80) | 5.54 (5.68, 5.83) | 9610.1 (9710.9, 9811.8) | 2333.2 (2370.2, 2407.2) | unverified | 14.8 (14.9, 15.0) | 27.62 | 210.3 |
| GitNexus | 55.38 (57.04, 58.70) | 6.45 (6.46, 6.47) | 25025.2 (25169.9, 25314.5) | 947.3 (963.2, 979.2) | unverified | 99.2 (107.7, 116.3) | 120.73 | 1374.1 |
| Graphify | 13.90 (13.90, 13.91) | 8.26 (8.28, 8.31) | 11128.0 (11221.4, 11314.7) | unverified | 1032.4 (1034.1, 1035.8) | unverified | 5.26 | 373.7 |
| Gortex | 21.10 (21.97, 22.84) | 0.33 (0.34, 0.35) | 1934.0 (1971.2, 2008.4) | 275.7 (277.8, 279.9) | unverified | 10.5 (10.7, 11.0) | 188.22 | 1150.0 |
| Serena | 17.36 (17.83, 18.31) | 4.90 (4.98, 5.06) | 5823.7 (6122.1, 6420.5) | n/a | n/a | 636.8 (673.6, 710.5) | 50.53 | 1591.1 |
| Aider repo-map | 19.89 (20.22, 20.55) | 7.46 (7.70, 7.95) | n/a | n/a | n/a | n/a | 1.37 | 309.1 |
| GitHub CodeQL | 50.28 (51.48, 52.68) | n/a | 50729.9 (51105.3, 51480.7) | 10673.7 (25580.7, 40487.6) | 65874.3 (109825.6, 153776.9) | n/a | 38.69 | 877.1 |
| Semgrep | n/a | n/a | n/a | 3441.0 (3583.9, 3726.7) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 25.47 (26.31, 27.14) | n/a | 25844.2 (26870.9, 27897.6) | n/a | n/a | n/a | 16.73 | 945.8 |

## Unverified cells

| Corpus | Tool | Stage | Verified reps | Reason |
| --- | --- | --- | ---: | --- |
| click | serena | cold | 0/2 | exit 1; see 00059-click-serena-r0-cold.stderr |
| click | graphify | mcp_search | 0/2 | MCP stdout closed before matching response |
| ripgrep | codeql | callers | 0/2 | codeql query run failed |
| ripgrep | graphify | mcp_search | 0/2 | MCP stdout closed before matching response |
| zap | serena | cold | 0/2 | exit 1; see 00213-zap-serena-r0-cold.stderr |
| zap | graphify | mcp_search | 0/2 | MCP stdout closed before matching response |
| zod | cbm | callers | 0/2 | no true caller returned: [] |
| zod | gitnexus | callers | 0/2 | no true caller returned: [] |
| zod | gortex | callers | 0/2 | no true caller returned: [] |
| zod | graphify | mcp_search | 0/2 | MCP stdout closed before matching response |
| zod | graphify | query_search | 0/2 | failed cell: zod-graphify-r0-search; see 00504-zod-graphify-r0-search.stderr |
