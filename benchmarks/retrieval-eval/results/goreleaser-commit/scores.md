### goreleaser-commit: n = 148 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.180 | 0.490 | 0.578 | 0.356 | [0.300, 0.416] | - | - | - |
| ask | 0.212 | 0.407 | 0.480 | 0.328 | [0.264, 0.395] | 48/77/23 | -0.028 | [-0.104, +0.049] |
| A+ask | 0.357 | 0.477 | 0.642 | 0.501 | [0.429, 0.574] | 63/54/31 | +0.144 | [+0.074, +0.215] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
