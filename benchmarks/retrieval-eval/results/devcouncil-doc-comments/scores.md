### devcouncil-doc-comments: n = 250 queries (0 dropped: relevant file outside the corpus), 5000 resamples, seed 20261029

| arm | R@1 | R@5 | R@10 | MRR | MRR 95% CI | vs A: W/L/T | MRR diff | diff 95% CI |
|---|---|---|---|---|---|---|---|---|
| A | 0.168 | 0.528 | 0.624 | 0.328 | [0.286, 0.372] | - | - | - |
| ask | 0.264 | 0.520 | 0.556 | 0.365 | [0.316, 0.418] | 84/112/54 | +0.037 | [-0.015, +0.090] |
| A+ask | 0.360 | 0.600 | 0.708 | 0.474 | [0.421, 0.526] | 102/89/59 | +0.146 | [+0.102, +0.188] |

R@k cells are point estimates; their 95% bootstrap intervals are in the JSON output.
