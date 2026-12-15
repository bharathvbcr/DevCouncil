### pdm-stranger-nodocs: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.100 | 0.367 | 0.567 | 0.306 | [0.159, 0.477] | - | - | - |
| ask | 0.300 | 0.467 | 0.467 | 0.472 | [0.250, 0.700] | 8/6/1 | +0.166 | [-0.090, +0.401] |
| A+ask | 0.167 | 0.500 | 0.600 | 0.401 | [0.239, 0.581] | 8/4/3 | +0.095 | [-0.088, +0.247] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
