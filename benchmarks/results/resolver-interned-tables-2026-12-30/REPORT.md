# Resolver index tables keyed by interned ids: a full build

Measured 2026-12-30 on an Apple silicon Mac in use for other work (1-minute load
4 to 7 while the builds ran). Release builds with the workspace's own profile.

- Arm A: `fac0bd1f3`. Fifteen large index tables of the resolver hold their file paths
  and names as strings.
- Arm B: `8523b4f36`. The same tables hold 4-byte ids into one pool of text.
- Corpus, frozen with `git archive`: DevCouncil at `49268a464` (3,848 files, 332,538
  edges, 646,006 unresolved calls).

`cold_build_ab.py --rounds 12`, a full build into a new store each time, arms
alternating. Raw: `records.json`, `summary.json`.

| | A min / median / max | B min / median / max | Median |
|---|---:|---:|---:|
| Peak memory | 2,029 / 2,052 / 2,068 MiB | 1,729 / 1,739 / 1,813 MiB | -15% |
| Resolve | 2.43 / 2.47 / 2.52 s | 2.01 / 2.05 / 2.15 s | -17% |
| Index part of resolve | 1.24 / 1.26 / 1.34 s | 1.07 / 1.09 / 1.14 s | -14% |
| Whole build | 10.42 / 10.53 / 11.15 s | 9.87 / 9.94 / 10.42 s | -5.5% |
| `persist:write` | 4.37 / 4.41 / 4.45 s | 4.32 / 4.43 / 4.55 s | none |

For memory and both resolve rows the slowest or largest sample of B is below the best
of A. The whole build is not that clear: the best A and the worst B are 4 ms apart, and
the half second between the medians is what resolve saves.

Arm A is not `49268a464` itself. The commits between it and `fac0bd1f3` leave out 2,107
`Contains` edges whose parent no file declares, and the script refuses to compare arms
that built different graphs. Two rounds against `49268a464` gave the same picture before
that refusal: 2,040 and 2,042 MiB against 1,737 and 1,815 MiB, resolve 2.72 and 2.53 s
against 2.12 and 2.20 s.

The change came with a claim of 25% less memory and a build 1.17 times as fast. Neither
was reproduced here. Incremental builds and the size of the saved resolver snapshot were
not measured.
