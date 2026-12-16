### goreleaser-stranger-all: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.000 | 0.133 | 0.200 | 0.096 | [0.041, 0.170] | - | - | - |
| ask | 0.067 | 0.300 | 0.333 | 0.240 | [0.090, 0.423] | 9/5/1 | +0.144 | [+0.006, +0.307] |
| A+ask | 0.133 | 0.367 | 0.467 | 0.424 | [0.230, 0.622] | 9/5/1 | +0.328 | [+0.142, +0.520] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
