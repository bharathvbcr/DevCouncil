### hono-stranger-nodocs: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.267 | 0.433 | 0.567 | 0.377 | [0.188, 0.587] | - | - | - |
| ask | 0.167 | 0.433 | 0.433 | 0.294 | [0.111, 0.500] | 4/9/2 | -0.083 | [-0.314, +0.141] |
| A+ask | 0.333 | 0.500 | 0.533 | 0.471 | [0.245, 0.696] | 4/6/5 | +0.094 | [-0.099, +0.297] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
