### devcouncil-stranger-nodocs: n = 50 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.070 | 0.310 | 0.390 | 0.215 | [0.142, 0.296] | - | - | - |
| ask | 0.070 | 0.137 | 0.237 | 0.135 | [0.065, 0.217] | 10/32/8 | -0.080 | [-0.181, +0.019] |
| A+ask | 0.120 | 0.267 | 0.407 | 0.251 | [0.161, 0.353] | 12/27/11 | +0.036 | [-0.056, +0.131] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
