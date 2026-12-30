# Reading edges by index: one-shot queries, a server, and what it costs a build

Measured 2026-12-30 on an Apple silicon Mac in use for other work (1-minute load
9 to 17 while the builds ran). Release builds with the workspace's own profile.

- Arm A: `9bfcf8968`, the commit before the change. It decodes the generation's edges.
- Arm B: `4e210dce7`. `explore`, `impact` and `ask` on the command line read the edges
  around their target from `edge_facts` by index. Servers decode as before.
- Corpora, frozen with `git archive`: DevCouncil at `8b4344aea` (3,813 files, 330,623
  edges) and GitPulse at `4077cfc3a` (6,260 files, 771,308 edges).

Every pair of answers was compared and was identical.

## One question per process

`cold_query_latency_rss.py --rounds 12`, on one store that has both indexes. Times
include starting the process (about 6 ms). Raw: `queries.json`, `queries-lock_conn.json`.

| Corpus | Query | A min / median | B min / median | Peak RSS, A to B |
|---|---|---:|---:|---:|
| DevCouncil | `explore` | 54.1 / 54.9 ms | 25.7 / 26.4 ms | 90.7 to 39.3 MiB |
| DevCouncil | `impact` | 54.6 / 56.4 ms | 23.3 / 24.7 ms | 91.2 to 37.7 MiB |
| GitPulse | `explore` | 115.1 / 116.9 ms | 37.1 / 37.8 ms | 180.0 to 60.2 MiB |
| GitPulse | `impact` | 120.8 / 123.6 ms | 36.1 / 37.3 ms | 185.6 to 59.9 MiB |
| DevCouncil | `explore lock_conn` | 75.6 / 76.7 ms | 60.2 / 61.4 ms | 107.4 to 67.3 MiB |
| DevCouncil | `impact lock_conn` | 84.6 / 85.5 ms | 80.5 / 81.8 ms | 109.1 to 73.8 MiB |

The first four ask about the symbol the harness picks, which has few callers.
`lock_conn` is a bare name with many: the more edges a walk reaches, the less the
index saves. `ask` was not timed.

## Many questions to one server

`warm_mcp_query_ab.py --rounds 4 --calls 20`, about `rust/devmap-store/src/db.rs::lock_conn`.
Raw: `warm-mcp.json`.

| Tool | First call, median A / B | Later calls, median A / B |
|---|---:|---:|
| `devmap_impact` | 92.6 / 94.3 ms | 34.3 / 34.4 ms |
| `devmap_explore` | 98.3 / 100.2 ms | 37.8 / 39.4 ms |

A server behaves as it did: it pays for the decode once. The differences are within
the range of the samples.

## What a build pays

`cold_build_ab.py --rounds 8` on DevCouncil, a full build into a new store. Raw:
`build-records.json`, `build-summary.json`.

| | A min / median | B min / median | Difference |
|---|---:|---:|---:|
| Store size | 390,103,040 B | 399,638,528 B | +2.4% |
| `persist:write` | 4.23 / 4.41 s | 4.65 / 4.89 s | +10% / +11% |
| Whole build | 10.42 / 11.01 s | 10.96 / 11.62 s | +5.2% / +5.6% |

The two indexes take 4.8 MB each. The samples of the arms overlap (whole build: A
10.42 to 12.59 s, B 10.96 to 12.81 s), so read the time difference as roughly half a
second and not to the digit. Incremental builds were not measured.
