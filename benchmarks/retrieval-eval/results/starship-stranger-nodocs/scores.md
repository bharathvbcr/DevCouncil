### starship-stranger-nodocs: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.367 | 0.667 | 0.800 | 0.603 | [0.406, 0.800] | - | - | - |
| ask | 0.167 | 0.567 | 0.567 | 0.377 | [0.187, 0.593] | 2/10/3 | -0.226 | [-0.426, -0.040] |
| A+ask | 0.233 | 0.667 | 0.800 | 0.544 | [0.363, 0.725] | 3/4/8 | -0.059 | [-0.172, +0.033] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
