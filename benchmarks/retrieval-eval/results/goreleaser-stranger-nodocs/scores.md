### goreleaser-stranger-nodocs: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.267 | 0.556 | 0.656 | 0.566 | [0.372, 0.758] | - | - | - |
| ask | 0.067 | 0.300 | 0.333 | 0.240 | [0.090, 0.423] | 2/10/3 | -0.326 | [-0.563, -0.080] |
| A+ask | 0.167 | 0.589 | 0.656 | 0.520 | [0.343, 0.707] | 5/6/4 | -0.046 | [-0.253, +0.164] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
