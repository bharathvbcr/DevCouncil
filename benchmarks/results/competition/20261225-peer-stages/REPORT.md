# Interleaved stage timings for eleven local code-map tools

- codebase-memory-mcp and Gortex ran with their resident daemon already started, as both document. Its start-up is in no timing. Every other tool starts a new process for each command.
- Edit time is the re-index after one function is added to one file; it counts only if the tool then finds that function. A caller query counts only if it returns a true caller.
- The function asked about is, per repository, the first in alphabetical order that has at least two callers, is not defined in a test file, and had a true caller found by every tool in the 20261225-peer-accuracy run. Speed is compared on a question all of them can answer.
- SCIP has no query command, so it has no search or caller time. CodeQL had compiled its queries before the run, and its index is rebuilt in full after an edit.
- Still returned the removed symbol after the edit was reverted and the index refreshed: GitNexus on click, GitNexus on ripgrep, GitNexus on zap, GitNexus on zod.
- The caller time of a resident daemon is its second caller query; the first asks about another function. First queries that took over five times as long: Gortex on zap 7.9 s.

Host: Linux 6.18.44-fc-v5705 x86_64, 4 cores, 15.7 GiB RAM. Each cell is min (median, max) over 3 repetitions.

| Tool | Version |
| --- | --- |
| DevMap | `devmap 0.2.5 (store schema 47, code graph schema 2, extract schema 155, stack lease format 3, resolution reuse epoch 47, build fd3b27d13984)` |
| CodeGraph | `1.6.7` |
| codebase-memory-mcp | `codebase-memory-mcp 0.13.0` |
| GitNexus | `1.6.12` |
| Graphify | `graphify 0.9.133` |
| Gortex | `gortex v0.64.14+9c9e5c224` |
| Serena | `Serena 2.1.0` |
| Aider repo-map | `aider 0.86.2` |
| GitHub CodeQL | `CodeQL command-line toolchain release 2.27.7.` |
| Semgrep | `1.190.0` |
| Sourcegraph/SCIP indexers | `scip-python 0.6.8, scip-go 0.2.10, scip-typescript 0.6.2, rust-analyzer 1.97.0` |

## click (`656c391b60c9`, 179 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 0.79 (0.80, 0.81) | 0.04 (0.04, 0.04) | 277.6 (290.6, 357.8) | 34.4 (34.4, 37.3) | 38.0 (38.5, 42.2) | 2.3 (2.5, 3.6) | 11.02 | 132.9 |
| CodeGraph | 2.34 (2.43, 2.47) | 0.42 (0.43, 0.45) | 820.9 (823.1, 841.0) | 143.2 (144.2, 148.7) | 148.3 (150.1, 154.3) | 2.1 (2.3, 2.9) | 7.96 | 342.6 |
| codebase-memory-mcp | 2.43 (2.43, 2.68) | 1.43 (1.44, 1.44) | 2432.4 (2692.4, 2702.0) | 682.4 (683.1, 688.2) | 681.6 (681.7, 681.7) | 12.8 (13.1, 13.1) | 18.74 | 169.5 |
| GitNexus | 12.32 (12.52, 12.79) | 3.44 (3.47, 3.65) | 7549.8 (7902.2, 8230.1) | 466.2 (467.6, 558.7) | 461.1 (466.0, 498.3) | 64.3 (69.1, 69.5) | 37.22 | 1104.0 |
| Graphify | 2.65 (2.66, 3.27) | 0.51 (0.51, 0.54) | 1682.5 (1704.0, 1760.4) | 370.7 (374.5, 401.5) | 373.3 (375.8, 400.7) | 1.4 (1.5, 1.7) | 6.61 | 257.3 |
| Gortex | 19.29 (19.36, 19.54) | 0.12 (0.12, 0.12) | 392.4 (397.6, 436.6) | 180.7 (197.1, 239.8) | 113.0 (114.5, 123.2) | 6.2 (6.6, 8.9) | 50.42 | 1238.4 |
| Serena | 3.91 (4.56, 4.64) | 3.01 (3.05, 3.99) | 2957.0 (3900.7, 3928.5) | n/a | n/a | 136.8 (137.7, 138.8) | 4.29 | 354.8 |
| Aider repo-map | 4.33 (4.47, 4.58) | 3.73 (3.78, 3.92) | n/a | n/a | n/a | n/a | 0.37 | 285.5 |
| GitHub CodeQL | 10.06 (10.09, 10.40) | n/a | 9160.3 (9247.8, 9702.2) | 7311.2 (7606.5, 7826.0) | 10292.2 (10379.5, 10684.5) | n/a | 6.49 | 411.0 |
| Semgrep | n/a | n/a | n/a | 1715.9 (1791.6, 1824.4) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 17.52 (17.92, 19.13) | n/a | 18089.8 (18182.4, 18749.4) | n/a | n/a | n/a | 4.51 | 648.0 |

## zap (`4892335e05f1`, 174 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 0.61 (0.79, 0.79) | 0.05 (0.05, 0.05) | 490.4 (492.2, 542.2) | 39.1 (39.9, 40.4) | 42.1 (42.4, 43.9) | 2.4 (2.6, 2.6) | 8.23 | 112.6 |
| CodeGraph | 1.97 (2.02, 2.25) | 0.46 (0.49, 0.53) | 916.5 (1012.3, 1111.6) | 162.7 (164.0, 184.7) | 157.7 (178.2, 182.5) | 2.5 (4.1, 4.5) | 7.29 | 349.3 |
| codebase-memory-mcp | 2.20 (2.21, 2.77) | 1.45 (1.45, 1.50) | 2207.5 (2475.8, 2749.0) | 703.1 (703.6, 753.7) | 706.5 (714.0, 765.1) | 13.1 (13.2, 14.7) | 12.79 | 145.2 |
| GitNexus | 12.40 (12.55, 13.17) | 3.60 (3.66, 3.71) | 8798.9 (8874.8, 9518.8) | 474.6 (503.5, 524.2) | 480.6 (512.6, 520.9) | 65.5 (67.1, 68.1) | 36.19 | 1129.1 |
| Graphify | 1.26 (1.37, 1.47) | 0.51 (0.53, 0.55) | 1336.0 (1482.5, 1541.0) | 318.5 (345.8, 362.0) | 329.0 (337.9, 364.8) | 1.3 (1.9, 2.4) | 5.94 | 163.7 |
| Gortex | 16.43 (18.82, 19.88) | 0.12 (0.14, 0.16) | 1098.0 (1152.9, 1155.9) | 198.3 (242.4, 262.1) | 176.4 (270.9, 496.4) | 27.9 (29.8, 32.6) | 163.75 | 714.3 |
| Serena | 10.19 (11.26, 11.36) | 2.01 (2.09, 2.14) | 1949.4 (2081.7, 2241.0) | n/a | n/a | 483.0 (521.7, 521.9) | 18.2 | 1376.1 |
| Aider repo-map | 4.93 (5.00, 5.06) | 4.06 (4.09, 4.25) | n/a | n/a | n/a | n/a | 0.53 | 282.5 |
| GitHub CodeQL | 100.36 (113.38, 114.73) | n/a | 23904.1 (27653.5, 30890.5) | 4606.7 (5356.9, 5604.7) | 4797.4 (5614.6, 6301.8) | n/a | 400.37 | 1089.5 |
| Semgrep | n/a | n/a | n/a | 1809.5 (2016.1, 2127.0) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 15.53 (18.28, 19.45) | n/a | 1637.5 (2054.4, 2055.2) | n/a | n/a | n/a | 137.54 | 402.8 |

## ripgrep (`3e85c6c148fd`, 231 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 1.52 (1.76, 2.11) | 0.04 (0.05, 0.06) | 1029.3 (1167.1, 1345.2) | 36.5 (43.0, 43.1) | 42.4 (48.3, 51.0) | 3.5 (3.7, 4.2) | 16.62 | 197.1 |
| CodeGraph | 3.08 (3.10, 4.34) | 0.45 (0.46, 0.59) | 1235.1 (1282.9, 1597.2) | 148.2 (156.5, 182.5) | 162.9 (174.7, 212.6) | 2.4 (3.2, 3.8) | 16.68 | 560.4 |
| codebase-memory-mcp | 3.19 (3.19, 4.26) | 1.43 (1.44, 1.74) | 3185.8 (3189.9, 4458.0) | 683.2 (684.1, 750.2) | 685.0 (689.8, 745.1) | 12.9 (12.9, 13.9) | 26.62 | 188.5 |
| GitNexus | 18.29 (22.79, 23.23) | 3.40 (4.27, 4.58) | 11522.7 (15047.1, 15247.2) | 494.3 (576.2, 611.4) | 475.9 (587.4, 628.7) | 65.3 (93.0, 95.5) | 52.88 | 1214.6 |
| Graphify | 1.98 (2.36, 2.73) | 0.57 (0.65, 0.76) | 1877.1 (2082.5, 2134.9) | 428.3 (467.5, 533.6) | 425.1 (468.7, 527.4) | 1.3 (2.3, 2.6) | 9.16 | 328.6 |
| Gortex | 7.44 (8.56, 9.13) | 0.12 (0.17, 0.17) | 2235.3 (3276.6, 3291.2) | 191.4 (251.1, 265.9) | 108.4 (162.4, 173.6) | 11.4 (14.0, 19.8) | 105.74 | 805.1 |
| Serena | 9.01 (11.55, 12.02) | 4.00 (4.00, 4.04) | 3780.8 (4078.8, 4458.7) | n/a | n/a | 161.0 (183.8, 192.7) | 196.83 | 972.8 |
| Aider repo-map | 5.62 (6.56, 6.88) | 3.97 (4.57, 4.86) | n/a | n/a | n/a | n/a | 0.76 | 305.5 |
| GitHub CodeQL | 114.89 (115.32, 145.74) | n/a | 126276.6 (127424.4, 133185.6) | 26338.7 (26359.8, 32559.2) | 117470.4 (128179.7, 142452.6) | n/a | 96.78 | 2098.2 |
| Semgrep | n/a | n/a | n/a | 2046.1 (2078.4, 2778.0) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 16.29 (17.80, 22.92) | n/a | 11761.2 (12151.7, 15728.6) | n/a | n/a | n/a | 186.89 | 1209.2 |

## zod (`3202cedf255f`, 748 files)

| Tool | Cold index (s) | Unchanged refresh (s) | One-file edit (ms) | CLI symbol search (ms) | CLI callers (ms) | Warm MCP search (ms) | Store (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| DevMap | 3.31 (3.47, 3.76) | 0.05 (0.06, 0.06) | 2156.9 (2451.1, 2539.0) | 42.0 (45.9, 48.6) | 54.6 (58.6, 63.0) | 5.0 (5.6, 6.0) | 30.27 | 246.9 |
| CodeGraph | 7.12 (7.29, 8.22) | 0.57 (0.60, 0.69) | 2285.6 (2496.0, 2816.9) | 151.2 (156.9, 173.6) | 159.1 (161.1, 178.4) | 1.9 (2.9, 3.2) | 43.86 | 793.6 |
| codebase-memory-mcp | 3.94 (4.98, 5.00) | 1.68 (1.71, 1.99) | 4448.5 (4467.1, 5496.3) | 685.7 (719.2, 756.3) | 699.2 (703.8, 741.7) | 13.2 (13.4, 13.5) | 27.73 | 196.4 |
| GitNexus | 32.71 (32.72, 41.38) | 3.55 (3.69, 4.39) | 13452.0 (14388.3, 18528.7) | 504.9 (551.7, 630.6) | 496.8 (576.2, 640.0) | 97.9 (103.4, 130.7) | 120.73 | 1427.1 |
| Graphify | 6.08 (6.11, 7.33) | 2.70 (2.74, 3.00) | 3831.7 (3854.7, 4333.4) | 525.2 (531.1, 598.3) | 526.0 (529.6, 605.9) | 1.4 (1.7, 2.5) | 5.26 | 445.9 |
| Gortex | 14.72 (14.75, 18.13) | 0.20 (0.22, 0.24) | 1275.0 (1340.3, 1499.6) | 173.8 (192.9, 238.2) | 99.0 (111.5, 171.4) | 6.4 (7.7, 9.5) | 195.19 | 1163.8 |
| Serena | 10.82 (11.16, 13.16) | 4.95 (4.99, 5.00) | 4484.0 (5429.9, 5447.6) | n/a | n/a | 374.2 (412.6, 451.0) | 25.68 | 1587.3 |
| Aider repo-map | 11.08 (11.83, 12.73) | 4.17 (4.33, 4.97) | n/a | n/a | n/a | n/a | 1.37 | 307.3 |
| GitHub CodeQL | 33.73 (40.54, 42.20) | n/a | 35619.1 (35847.5, 41836.4) | 6994.3 (9392.1, 9565.2) | 40869.4 (46494.3, 49876.0) | n/a | 38.69 | 1207.4 |
| Semgrep | n/a | n/a | n/a | 2156.6 (2375.9, 2554.8) | n/a | n/a | n/a | n/a |
| Sourcegraph/SCIP indexers | 16.21 (18.74, 19.49) | n/a | 16483.6 (18237.6, 20579.4) | n/a | n/a | n/a | 16.73 | 967.3 |
