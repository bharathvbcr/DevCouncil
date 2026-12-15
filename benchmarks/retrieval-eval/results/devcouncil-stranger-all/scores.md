### devcouncil-stranger-all: n = 50 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.050 | 0.290 | 0.370 | 0.188 | [0.120, 0.263] | - | - | - |
| ask | 0.070 | 0.137 | 0.237 | 0.135 | [0.065, 0.217] | 11/31/8 | -0.053 | [-0.146, +0.039] |
| A+ask | 0.110 | 0.257 | 0.397 | 0.236 | [0.149, 0.334] | 12/27/11 | +0.048 | [-0.039, +0.137] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
