### pdm-commit: n = 203 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.313 | 0.605 | 0.764 | 0.498 | [0.444, 0.553] | - | - | - |
| ask | 0.290 | 0.525 | 0.577 | 0.444 | [0.388, 0.504] | 61/92/50 | -0.054 | [-0.114, +0.008] |
| A+ask | 0.411 | 0.588 | 0.722 | 0.576 | [0.521, 0.634] | 73/69/61 | +0.078 | [+0.023, +0.135] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
