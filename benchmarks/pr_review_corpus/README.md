# PR Review Bug Corpus

Versioned public open-source PR corpus (`v2.0.0`) for benchmarking automated PR reviewers
(`Manvi work.review.pr` across 4 DevMap/DevCouncil ablation arms, `DevCouncil pr-gate`,
`DevCouncil dcverify`, and commercial PR review agents on public forks).

## Coverage

- **Languages**: Rust, Go, TypeScript, Swift, Python (5 languages, 15 pinned cases).
- **Categories per language**:
  - `injected`: realistic defect injected onto a real pinned public OSS base commit (`base_sha`), committed deterministically to produce `head_sha`.
  - `historical`: real historical bug-introducing commit pinned to a public OSS repository (`base_sha..head_sha`, subsequently fixed or reverted upstream).
  - `clean_control`: real defect-free public OSS commit (`ground_truth_defects: []`) used to measure false positives per PR (`FP/PR`).

## Adding a new case

1. Use **only** public open-source repositories (`is_public_oss: true`). Never
   commit proprietary code or secrets.
2. Pin real 40-character lowercase hex `base_sha` and `head_sha` commits (synthetic sequential hex patterns are rejected by validation).
3. Add the unified diff fixture under `fixtures/<case-id>.diff`.
4. Label every ground-truth defect with:
   - `file`, `start_line`, `end_line`, and canonical `citation` (`file:start-end`)
   - `bug_class`
   - `severity` (`critical` | `high` | `medium` | `low`)
   - `evidence_rationale` (concise explanation of the defect)
5. Validate the corpus and harness:
   ```bash
   pytest benchmarks/test_pr_review_bench.py
   ```
