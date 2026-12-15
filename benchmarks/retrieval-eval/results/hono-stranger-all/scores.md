### hono-stranger-all: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.267 | 0.367 | 0.500 | 0.371 | [0.181, 0.584] | - | - | - |
| ask | 0.167 | 0.433 | 0.433 | 0.294 | [0.111, 0.500] | 4/9/2 | -0.077 | [-0.311, +0.151] |
| A+ask | 0.267 | 0.500 | 0.533 | 0.437 | [0.222, 0.656] | 4/6/5 | +0.066 | [-0.112, +0.239] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
