# prslice: two-stage DevMap index compression & per-persona slice routing benchmark

A pure-Go, deterministic benchmark harness complementing
[`benchmarks/agenttokens`](../agenttokens/README.md) for multi-persona pull
request reviews. It compares:

- **Baseline (`raw_diff`)**: sends the same raw 64 KiB truncated unified diff to
  every independent reviewer persona (`security-auditor`,
  `correctness-reviewer`, and optional custom domain personas).
- **Two-Stage (`two_stage_routed`)**: compresses the PR into a shared Stage 1
  DevMap structural index (`< 1,500` tokens) and routes only policy-matched,
  token-budgeted symbol/caller/test slices plus mandatory safety reserve slices
  (for `Unattributed` and `SensitiveFiles`) to each persona in Stage 2.

It measures:
1. Per-persona and aggregate input tokens across 2+ personas.
2. Aggregate input token reduction percentage (target: 75-90%+).
3. Finding recall on seeded security and correctness defects (verifying every
   seeded defect remains visible in its owning persona's prompt, matching or
   exceeding the full-diff baseline).

Run from this directory (outside `go.work`, so `GOWORK=off`):

```bash
GOWORK=off CGO_ENABLED=0 go test -v ./...
GOWORK=off CGO_ENABLED=0 go test -bench=. -benchmem ./...
```
