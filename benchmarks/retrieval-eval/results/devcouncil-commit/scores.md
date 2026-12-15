### devcouncil-commit: n = 337 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.180 | 0.454 | 0.559 | 0.393 | [0.353, 0.434] | - | - | - |
| ask | 0.254 | 0.419 | 0.448 | 0.450 | [0.402, 0.498] | 108/144/85 | +0.057 | [+0.002, +0.110] |
| A+ask | 0.279 | 0.493 | 0.633 | 0.515 | [0.469, 0.560] | 133/105/99 | +0.122 | [+0.081, +0.162] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
