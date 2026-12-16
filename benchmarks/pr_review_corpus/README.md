# PR Review Bug Corpus

Versioned public open-source PR corpus for benchmarking automated PR reviewers
(`Manvi work.review.pr`, `DevCouncil prgate`, `DevCouncil dcverify`, and
commercial PR review agents on public forks).

## Coverage

- **Languages**: Go, Rust, TypeScript, Python, Java (5 languages).
- **Categories per language**:
  - `injected`: synthetic defect injected into a pinned public OSS baseline.
  - `historical`: historical regression bug pattern pinned to a public OSS repo.
  - `clean_control`: defect-free refactoring PR (`ground_truth_defects: []`) used
    to measure false positives per PR (`FP/PR`).

## Adding a new case

1. Use **only** public open-source repositories (`is_public_oss: true`). Never
   commit proprietary code or secrets.
2. Add a pinned unified diff fixture under `fixtures/<case-id>.diff`.
3. Add a case entry to `manifest.json` with 40-character hex `base_sha` and
   `head_sha`, `language`, `category`, and `ground_truth_defects`.
4. Label every ground-truth defect with:
   - `file`, `start_line`, `end_line`, and canonical `citation` (`file:start-end`)
   - `bug_class`
   - `severity` (`critical` | `high` | `medium` | `low`)
   - `evidence_rationale` (concise explanation of the defect)
5. Validate the corpus and harness:
   ```bash
   pytest benchmarks/test_pr_review_bench.py
   ```
