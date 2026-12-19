# PR Review Bug Corpus

Versioned public open-source PR corpora for benchmarking automated PR reviewers
(`Manvi review`, `DevCouncil pr-gate`, `DevCouncil dcverify`, `Lappi-PR`, and
commercial PR review agents on public forks).

## Versions

- **v2.0.0 (`v2/manifest.json`) — Active Real-PR Corpus**:
  - **Languages**: Rust, Go, TypeScript, Swift, Python (5 languages).
  - **Public OSS repositories**: `serde-rs/json`, `spf13/cobra`, `sindresorhus/ky`,
    `apple/swift-log`, `pallets/click`.
  - **Categories per language**:
    - `historical`: real historical bug regressions pinned to verifiable commit SHAs.
    - `injected`: realistic defects injected onto real pinned base commits and
      materialized as temporary commits in isolated git worktrees.
    - `clean_control`: real defect-free public commits (`ground_truth_defects: []`)
      used to measure false positives per PR (`FP/PR`).
  - **Validation**: rejects fabricated/sequential placeholder SHAs, requires real
    commit metadata (`repo_url`, `source_url`, `base_commit_date`), and verifies
    unified diffs apply cleanly to their pinned `base_sha`.
- **v1.0.0 (`manifest.json`) — Frozen Legacy Corpus**:
  - Frozen synthetic 15-case fixture corpus covering Go, Rust, TypeScript, Python,
    and Java. Do not edit canonical v1 records.

## Adding a new v2 case

1. Use **only** public open-source repositories (`is_public_oss: true`). Never
   commit proprietary code or secrets.
2. Pin real 40-character commit SHAs (`base_sha` and, for non-injected cases,
   `head_sha`) along with `repo_url`, `source_url`, and `base_commit_date`.
3. Add a unified diff fixture under `v2/fixtures/<case-id>.diff` verified with
   `git apply --check` against `base_sha`.
4. Label every ground-truth defect with:
   - `file`, `start_line`, `end_line`, and canonical `citation` (`file:start-end`)
   - `bug_class`
   - `severity` (`critical` | `high` | `medium` | `low`)
   - `evidence_rationale` (concise explanation of the defect)
5. Validate both corpora and the harness:
   ```bash
   pytest benchmarks/test_pr_review_bench.py
   ```
