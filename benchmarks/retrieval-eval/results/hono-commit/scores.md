### hono-commit: n = 232 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.301 | 0.680 | 0.784 | 0.691 | [0.641, 0.740] | - | - | - |
| ask | 0.180 | 0.301 | 0.324 | 0.432 | [0.376, 0.488] | 29/125/78 | -0.259 | [-0.317, -0.202] |
| A+ask | 0.236 | 0.399 | 0.694 | 0.567 | [0.513, 0.618] | 34/98/100 | -0.124 | [-0.175, -0.074] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
