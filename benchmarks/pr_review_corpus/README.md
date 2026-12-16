# PR Review Bug Corpus (Hermetic Git-Bundle Edition)

Versioned public open-source PR corpus for benchmarking automated PR reviewers
(`Manvi work.review.pr` 2x2 DevMap/DevCouncil ablations, `DevCouncil pr-gate`,
`DevCouncil dcverify`, and commercial PR review agents on public mirror forks).

## Coverage

- **Languages (5)**: Go, Rust, TypeScript, Swift, Python.
- **Categories per language (3)**:
  - `injected`: defect injected onto a pinned real public OSS `upstream_base_sha`.
  - `historical`: historical regression pattern pinned onto a real public OSS `upstream_base_sha`.
  - `clean_control`: defect-free upstream commit pair (`ground_truth_defects: []`)
    used to measure false positives per PR (`FP/PR`).
- **Hermetic packaging**:
  - Every case is packaged as a checksum-verified, size-bounded shallow git bundle
    under `bundles/<case-id>.bundle` containing only the two required commits
    (`base_sha` and `head_sha`) and their trees.
  - Every bundle resolves 100% offline via `git clone --no-hardlinks` and
    `git bundle verify` without live upstream GitHub dependencies.

## Adding a new case

1. Use **only** public open-source repositories (`is_public_oss: true`). Never
   commit proprietary code or secrets.
2. Package the shallow `base_sha..head_sha` history into `bundles/<case-id>.bundle`
   and verify it offline (`git bundle verify` + `git clone --no-hardlinks`).
3. Record `base_sha`, `head_sha`, `upstream_base_sha`, `bundle_path`,
   `bundle_sha256`, `bundle_size_bytes`, `language`, `category`, and
   `ground_truth_defects` in `manifest.json`.
4. Label every ground-truth defect with:
   - `file`, `start_line`, `end_line`, and canonical `citation` (`file:start-end`)
   - `bug_class`
   - `severity` (`critical` | `high` | `medium` | `low`)
   - `evidence_rationale` (concise explanation of the defect)
5. Validate the corpus, bundle checksums, harness, and parity matrix:
   ```bash
   pytest benchmarks/test_pr_review_bench.py
   ```
