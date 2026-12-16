### starship-commit: n = 41 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.467 | 0.841 | 0.907 | 0.747 | [0.639, 0.851] | - | - | - |
| ask | 0.211 | 0.516 | 0.569 | 0.420 | [0.297, 0.543] | 6/26/9 | -0.327 | [-0.467, -0.179] |
| A+ask | 0.382 | 0.699 | 0.911 | 0.628 | [0.509, 0.746] | 8/16/17 | -0.118 | [-0.242, +0.003] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
