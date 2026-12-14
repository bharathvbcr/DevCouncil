### pdm-stranger-all: n = 15 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.067 | 0.133 | 0.367 | 0.151 | [0.067, 0.285] | - | - | - |
| ask | 0.300 | 0.467 | 0.467 | 0.472 | [0.250, 0.700] | 8/6/1 | +0.322 | [+0.116, +0.533] |
| A+ask | 0.167 | 0.467 | 0.467 | 0.380 | [0.212, 0.567] | 8/4/3 | +0.230 | [+0.094, +0.377] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
