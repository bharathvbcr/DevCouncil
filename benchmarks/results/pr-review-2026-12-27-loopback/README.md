# PR review benchmark, loopback endpoint, 2026-12-27

Do not compare this run with
[`pr-review-2026-12-21-v3`](../pr-review-2026-12-21-v3/) as a recall gain.

`records.json` and `summary.json` do not record which model answered, which
endpoint served it, or which Manvi commit was used. They say `live`, but nothing
in them shows that both runs used the same model. The `manvi_work_review_pr`
records (45 in each run, 15 cases three times) suggest that they did not:

| | `pr-review-2026-12-21-v3` | this run |
|---|---:|---:|
| Median latency | 12.4 s | 0.32 s |
| Latency range | 7.7 to 54.8 s | 0.28 to 0.46 s |
| Tokens in each repeat | 61,641 / 62,951 / 62,841 | 36,071 / 36,071 / 36,071 |
| Cases with the same token count in all repeats | 6 of 15 | 15 of 15 |
| Defects found in each repeat | 0 of 10 | 4 of 10 |
| Rejected findings, all repeats | 5 | 0 |

So the step from 0.0 to 0.4 recall cannot be credited to Manvi or to DevCouncil.
To measure a gain, run the old and the new Manvi against the same model and
endpoint, and record all three with the results.
