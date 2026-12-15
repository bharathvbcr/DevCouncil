### starship-stranger-all: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.267 | 0.433 | 0.567 | 0.415 | [0.206, 0.637] | - | - | - |
| ask | 0.167 | 0.567 | 0.567 | 0.377 | [0.187, 0.593] | 5/8/2 | -0.038 | [-0.262, +0.188] |
| A+ask | 0.300 | 0.633 | 0.667 | 0.562 | [0.360, 0.760] | 5/3/7 | +0.148 | [-0.019, +0.334] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
