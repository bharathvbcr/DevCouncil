# PR Review Bug Corpus

Versioned public open-source PR corpus for benchmarking automated PR reviewers
(`Manvi work.review.pr`, `DevCouncil prgate`, `DevCouncil dcverify`, and
commercial PR review agents on public forks).

## Corpus Versions

- **`v1` (`manifest.json` + `fixtures/`) — Frozen legacy corpus**: Unified diff fixtures across Go, Rust, TypeScript, Python, and Java used by deterministic fixture-replay regression tests. Do not edit, delete, or overwrite.
- **`v2` (`v2/manifest.json` + `v2/bundles/`) — Frozen legacy corpus**: Earlier 2-file synthetic git bundles retained read-only for backward compatibility with historical test references. Do not edit, delete, or overwrite.
- **`v3` (`v3/manifest.json` + `v3/bundles/`) — Active real-OSS corpus**: 15 SHA-256 verified full-repository offline git bundles across Rust, Go, TypeScript, Swift, and Python (`historical`, `injected`, and `clean_control` per language) packaged from pinned permissive public OSS repositories via `benchmarks/package_pr_corpus.py` (`package_from_source_repo`) and enforced by `schema_version: 3` provenance, minimum file-count, and anti-leak diff comment gates.

## Coverage

- **Languages**: Rust, Go, TypeScript, Swift, Python (5 languages in active `v3` corpus; frozen `v1` used Java instead of Swift).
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
