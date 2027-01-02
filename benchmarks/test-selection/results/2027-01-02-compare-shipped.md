# Output of `compare_shipped.py`, 2027-01-02

Post-graduation offline selection comparison across all nine pinned repositories in [`benchmarks/test-selection/corpus.json`](../corpus.json), without executing any test runner.

- **Prototype binary (`--prototype`)**: commit `5c9467510ba4` (`devmap 0.2.5`, store schema 47, extract schema 155, resolution reuse epoch 47; SHA-256 `0488f0e8a39431fb712aa2705b6f8f0385013308c1f20dbc3918b9861ab0ce16`), run with `DEVMAP_EXP_TEST_SELECTION=1` on Rust repositories and unset on non-Rust repositories.
- **Shipped binary (`--devmap`)**: commit `aa5cb13e4d16` (`devmap 0.2.5`, store schema 49, extract schema 161, resolution reuse epoch 53; SHA-256 `308d495f9fd74053df725c65dca1021776671abfd6c6b4977c517ae5de83dc96`), default flags (no experimental env vars).
- **Raw JSONL**: [`2027-01-02-compare-shipped.jsonl`](./2027-01-02-compare-shipped.jsonl).
- **Historical executed-test baseline (unchanged)**: [`2026-12-25.md`](./2026-12-25.md).

## Summary across all nine repositories

Each repository draws 55 seeded faults (40 mutants + 15 reverts) from its pinned commit using `oracle.SEED` (495 faults total: 360 mutants + 135 reverts).

| Repository | Language | Split | Faults | `blast` differing | `blast` added (files / total) | `blast` removed (files / total) | `blast` `removed_outside_test_modules` | `affected` differing | `affected` added (files / total) | `affected` removed (files / total) | `affected` `removed_outside_test_modules` |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `click` | python | tuning | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `zap` | go | tuning | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `hono` | typescript | tuning | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `ripgrep` | rust | tuning | 55 (40m / 15r) | 55 | 1 / 5 | 11 / 605 | **0** | 55 | 7 / 68 | 0 / 0 | **0** |
| `werkzeug` | python | held_out | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `chi` | go | held_out | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `h3` | typescript | held_out | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |
| `just` | rust | held_out | 55 (40m / 15r) | 52 | 2 / 37 | 121 / 6126 | **0** | 23 | 7 / 37 | 0 / 0 | **0** |
| `gson` | java | held_out | 55 (40m / 15r) | 0 | 0 / 0 | 0 / 0 | 0 | 0 | 0 / 0 | 0 / 0 | 0 |

## Acceptance check & explanation of every diff

1. **Seven non-Rust repositories (`click`, `zap`, `hono`, `werkzeug`, `chi`, `h3`, `gson`) — 0 / 385 differing on both `blast` and `affected`.**
   Every selection across Python, Go, TypeScript, and Java is bit-for-bit identical between `5c9467510ba4` and `aa5cb13e4d16`. Post-graduation changes — including `SEEDS_PER_TEST_WALK = 16` in `rust/dc-regress-store/src/lib.rs` (commit `7e7121ee`) — introduced zero selection drift outside Rust.

2. **Zero unexpected removals on Rust (`removed_outside_test_modules = []` on both `ripgrep` and `just`, for both `blast` and `affected`).**
   - **`ripgrep` `blast` removed 11 files across 55 faults (605 entries)**: `tests/binary.rs`, `tests/feature.rs`, `tests/hay.rs`, `tests/input.rs`, `tests/json.rs`, `tests/macros.rs`, `tests/max_bytes.rs`, `tests/misc.rs`, `tests/multiline.rs`, `tests/regression.rs`, `tests/util.rs`. All 11 are `mod` support modules of the single explicit `[[test]]` target (`name = "integration"`, `path = "tests/tests.rs"`, `autotests = false` in `Cargo.toml`). The graduated rule honours `[[test]]` and `autotests = false` and lists `tests/tests.rs` (`reason: "cargo_binary_integration"`) rather than support modules, matching the handover spec in `docs/research/test-selection.md`.
   - **`just` `blast` removed 121 `tests/*.rs` files across 52 faults (6,126 entries)**: all 121 are `mod` support modules of the single explicit `[[test]]` target (`name = "integration"`, `path = "tests/lib.rs"`, `autotests = false` in `Cargo.toml`). On the remaining 3 of 55 faults (`410868705357`, `3a3fd61eefe0`, `123648c0b445`), the base call graph already reached the same test set in both builds.

3. **Additions on `blast` (purely additive, all files contain `#[cfg(test)]` inline tests):**
   - **`ripgrep` `blast` added 1 file across 5 faults**: `crates/searcher/src/searcher/glue.rs` (×5), selected at distance 6 with `reason: "deep_walk"`. This comes from the graduated per-file deeper-walk rule in `rust/dc-regress/src/rust_tests.rs` (and post-graduation `SEEDS_PER_TEST_WALK = 16` walk chunking), which runs the deeper walk per changed file instead of suppressing it when another test was already found.
   - **`just` `blast` added 2 files across 37 fault-file entries**: `src/compiler.rs` (×16) and `src/invocation_parser.rs` (×21), both containing `#[cfg(test)]` + `#[test]` inline unit tests and reached directly at distance 3 via post-graduation Rust extractor/resolver improvements (extract schema 155 → 161, resolution reuse epoch 47 → 53) and `SEEDS_PER_TEST_WALK = 16` chunking in `dc-regress-store`.

4. **Additions on `affected` (0 removals on both `ripgrep` and `just`):**
   - **`ripgrep` `affected` differed on 55 / 55 faults (7 files added, 68 total entries, 0 removed)**:
     - `tests/tests.rs` (×55): the prototype `5c946751` only applied the Rust binary-integration-test rule to `blast`, not `affected`; the graduated rule in `rust/dc-regress/src/rust_tests.rs` shares the rule across both `blast` and `affected`.
     - 6 inline-test source files: `crates/ignore/src/lib.rs` (×4), `crates/searcher/src/searcher/core.rs` (×3), `crates/searcher/src/searcher/glue.rs` (×3), `crates/core/flags/lowargs.rs` (×1), `crates/ignore/src/overrides.rs` (×1), `crates/matcher/src/interpolate.rs` (×1).
   - **`just` `affected` differed on 23 / 55 faults (7 files added, 37 total entries, 0 removed)**:
     - `tests/lib.rs` was already selected on 55 / 55 faults in both builds.
     - 7 inline-test source files were newly reached: `src/invocation_parser.rs` (×18), `src/compiler.rs` (×10), `src/parser.rs` (×4), `src/lib.rs` (×2), `src/analyzer.rs` (×1), `src/evaluator.rs` (×1), `src/positional.rs` (×1).

## Reproducing

```bash
export RTS_WORK=/path/to/workdir  # repos/NAME at the pins in benchmarks/test-selection/corpus.json
python3 benchmarks/test-selection/compare_shipped.py \
  --prototype /path/to/devmap-5c946751 \
  --devmap rust/target/release/devmap
```
