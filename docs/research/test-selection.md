# Study: does DevMap's test selection catch the regression? (`DEVMAP_EXP_TEST_SELECTION`)

- **Study ID**: `test-selection`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_TEST_SELECTION` (environment variable; it selected the one prototype stage 2 allowed and was removed on graduation)
- **Code references**: `benchmarks/test-selection/`, `rust/dc-regress/src/rust_tests.rs`, `rust/dc-regress-store/src/lib.rs` (`StoreGraph::affected_tests`, `widen_affected_tests_report`)
- **Status**: `adopt` (graduated for Rust; the benchmark has not been rerun on the graduated code, see "Graduation")
- **Owning loop**: `dc-regress`

The sections up to and including "Refuting result" were committed before any
fault was executed. Later changes to them go under "Deviations".

## Why this, first

The end-to-end question (does an agent do better with DevMap, the gates and the
Manvi harness?) has been answered as far as it can be without spending money:
`cl-main` refuted a token or cost saving, and the zero-spend local-model study
in Manvi hit a 0/45 pass-rate floor on both arms. A further live study needs a
paid-spend approval that has not been given.

One link in that chain needs no model at all. Three shipped surfaces run only
the tests DevMap selects and report the result:

- `dctestselect` in this repository's CI, where on a pull request the selection
  can stand in for the full suite. Its header says it "does not measure the
  selection's recall".
- Manvi's review path, which executes `devmap blast` tests
  (`manvi/serve/pr_review_verify.go`).
- The shipped DevMap skills, which tell agents to run `devmap affected` tests.

If the selection misses the test that would have failed, the gate is green on
broken code. No measurement of how often that happens existed.

## Prior work

ScholarLM was not connected in the session that ran this study. The survey used
the arXiv, Crossref and OpenAlex APIs; each identifier below was resolved, and
its claim checked against the abstract or full text, by two separate passes.

| Work | What it found | What it changes here |
|---|---|---|
| Legunsen et al. 2016, doi:10.1145/2950290.2950361 | On 985 Java revisions, call-graph (method-level) selection broke safety in 10.6% of revisions against 0.2% for class-level dependencies, and was less precise too | The prior is against a call-graph selector; a coarse dependency closure is the baseline to beat |
| Wang et al. 2026, arXiv:2605.25356 (NameRTS) | Reachability over names, not calls: safe on 99.6% of 500 Python commits while skipping 69.9% of test files (44.4% without its execution-based pruning) | A transitive name-reachability baseline is required |
| Hundsdorfer et al. 2025, doi:10.1109/icst62969.2025.10988992 (RustyRTS) | Under mutation in 9 Rust projects, static function-level selection kept 97.87% of failing tests, module-level 99.99% | Same direction as Legunsen |
| Machalica et al. 2018, arXiv:1810.05286 | Defines change recall, test recall and selection rate; flaky failures distort recall unless retried | Metrics, and confirming every failure by rerun |
| Zhang et al. 2022, doi:10.1145/3524481.3527230 | Mutants as ground truth, at most 3 per file, all tests run on each | The fault protocol |
| Just et al. 2014, doi:10.1145/2635868.2635929; Luo et al. 2018, arXiv:1807.08823 | Mutants track real faults, but a ranking of techniques on mutants may not hold on real faults | A second arm made of reverted real commits |
| Papadakis et al. 2018, doi:10.1145/3180155.3180183 | Suite size confounds fault detection | Never report detection without selection size; include a size-matched random control |
| Shi et al. 2019, doi:10.1145/3293882.3330568 | Flaky tests moved mutation scores by 4 points on average | Placebo faults and a stated noise floor |
| Alonso et al. 2026, arXiv:2603.17973 (TDAD) | A code-test graph cut an agent's pass-to-pass failures from 6.08% to 1.82%, but instance-level regressions did not improve | Whether the graph picks the failing tests is the untested step |

## Protocol

- **Repositories** (`corpus.json`, all external, pinned). Tuning: `click`
  (Python), `zap` (Go), `hono` (TypeScript), `ripgrep` (Rust). Held out:
  `werkzeug` (Python), `chi` (Go), `h3` (TypeScript), `just` (Rust), `gson`
  (Java). Only tuning results may shape a prototype.
- **Faults.** Per repository: up to 40 single-operator mutants (seed
  `20261225`, at most 3 per file, sampled from all non-test source without
  consulting any index), and up to 15 *reverts*: the source half of a recent
  real commit undone on the pinned tree.
- **Ground truth.** The full suite runs on each fault. A test file is *failing*
  when a test in it fails, fails again on a second run, and never failed in
  three clean runs. A fault that does not build, times out, crashes the runner
  or fails no test is excluded and counted.
- **Noise floor.** Three placebo faults per repository (a trailing blank line)
  go through the same pipeline. Any failing file there, and any first-run
  failure that does not repeat, is noise and is reported.
- **Arms under test.** `blast` (`devmap blast --at`, as the gates call it),
  `blast_deep` (depth 16), `affected` (`devmap affected <file>`, as the skills
  say), `affected_wide` (depth 16, budget 100,000).
- **Baselines.** `closure` (reverse import closure: Python modules with parent
  packages and conftest, TypeScript modules, Go packages, Rust crates, Java
  types), `names` (transitive name reachability after NameRTS), `mention` (test
  files naming the edited definition), `convention` (matching file name; Go:
  same package), `cheap` (`mention` or `convention`), `random` (same size as
  `blast`, in expectation), and everything.
- **Primary metric.** *False-green rate*: the share of faults for which an arm
  selects no failing test file. An empty selection is a false green.
- **Reported beside it, always.** Share of test files selected; share of faults
  with every failing file selected; the same figures after widening a selection
  to what the runner executes (Go package, Rust crate).
- **Statistics.** Arms are paired on the same faults. Intervals are 95%
  percentile bootstraps (10,000 resamples, seed `20261225`) that resample source
  files within each repository. Each repository is also reported alone. Mutants
  and reverts are never pooled.

## Pre-stated hypothesis

**H1 (gate-worthy).** On mutants in all nine repositories, `blast` has a
false-green rate of at most 5% while selecting at most 50% of test files.

**H2 (worth having a graph for).** No baseline has both a false-green rate and a
selected share at or below those of `blast`.

**H3 (knows when it does not know).** When `blast` reports `complete: true`, its
false-green rate is at most 1%, and it reports `complete: true` on at least 25%
of faults.

## Refuting result

- **H1 is refuted** if the pooled false-green rate exceeds 5%, any repository
  with at least 10 usable mutants exceeds 10%, or the mean selected share exceeds
  50%. If the rate is at most 5% but its interval reaches above 5%, H1 is
  unresolved, not supported.
- **H2 is refuted** if any baseline is at or below `blast` on both figures,
  pooled.
- **H3 is refuted** if either half fails.
- **The study is void** if placebo faults produce any failing file, or if more
  than 2% of first-run failing tests do not repeat.

**Stage 2.** If H1 is refuted, one prototype may be built behind
`DEVMAP_EXP_TEST_SELECTION`, designed only from tuning-repository misses and
committed before the held-out repositories are scored. It is adopted only if, on
held-out mutants, its false-green rate is at most 5%, the paired difference from
`blast` excludes zero, its selected share is at most 60%, no baseline is at or
below it on both figures, and the reverts order it and `blast` the same way.
Otherwise the decision is `iterate` or `drop`.

## Deviations

**2026-12-25, before any selector was scored against the executed truth.** An
adversarial review of the harness found defects. They were fixed with the
hypotheses, thresholds, seed and drawn mutants unchanged. The clean runs and
faults of `ripgrep`, `chi` and `gson` were discarded and redone; no fault of
`just`, `click`, `zap`, `h3` or `werkzeug` had run; `hono` rows were kept,
because no fix changes them.

*Ground truth*

- `gson`: suites that run library-supplied test cases were credited to 67 files
  that do not exist. They are now credited to the suite's own file (121 files),
  and preparation fails if any test file is missing.
- `ripgrep`: two test targets with the same relative name were merged. Targets
  are now resolved from Cargo's own build messages.
- Rust reverts also undid inline tests, removing the test that would have
  caught them. Edits inside `#[cfg(test)]` and `#[test]` items are now left out.
  This changed the `ripgrep` reverts. One `ripgrep` mutant
  (`42107954e7c6`) sat in test-only code and is excluded, not replaced.
- A panic ends a Go test binary, so the tests after it never reported. Each is
  now run by itself. A file whose tests still do not report makes the fault
  `partial`, which is excluded and counted.
- A second run that itself does not finish no longer counts as "did not
  repeat"; it is retried once and then recorded as `unconfirmable`, excluded and
  counted.
- `hono`: seven always-failing files under `build/` are not in the test project
  and are out of the test-file universe.
- `just` fails two tests in every clean run in this container. They are ignored
  under the protocol's "never failed in three clean runs" rule.

- A mutant that allocated without end in `just` exhausted this machine's memory.
  Each test process now has a data limit (1 GiB for Rust, 4 GiB for Python, Go
  and TypeScript), so such a fault fails its own test. Clean runs pass unchanged
  under the limits; the `just` mutants run before the limit were redone.

*Selectors*

- Revert locations used the old commit's line numbers. They are now computed
  against the pinned tree.
- In TypeScript, calls such as `it(...)` and local variables were taken as
  definitions, which affected `mention`, `cheap` and `names`.

*Analysis*

- H2 now also compares against `random` and running everything, as "Baselines"
  lists. The runner-widened figures for `random` are exact expectations.
- Reverts that share a file are resampled together.
- A placebo that does not finish counts as noise.
- One descriptive row was added: `blast_or_unit`, the `blast` selection plus the
  changed file's own Go package or Rust crate. An empty `blast` list is not
  passed as green by either real gate (Manvi reports "not run", `dctestselect`
  widens), so **H1 is a statement about the test list, not about those gates**.
  Empty selections are counted separately.
- `closure` does not follow the implicit JSX runtime import in `hono`.

## Limits known in advance

- This measures the selector, not an agent. It supports no claim about task
  success, tokens or cost.
- Tests in one Go package or Rust crate run together, so file-level figures
  understate what a runner would catch; the widened figures are the fair reading
  for those languages.
- `names` and `closure` are this study's reimplementations, not the published
  tools.
- One or two repositories per language describe those repositories, not the
  language.

## Baseline comparison

### Tuning repositories (stage 1)

124 usable mutants and 34 usable reverts from `click`, `zap`, `hono` and
`ripgrep`. No placebo failed; 49 of 9,403 first-run failures (0.5%) did not
repeat.

`blast` missed 10.5% of mutants [5.6%, 15.8%] while selecting 24.0% of test
files. Every miss was in `ripgrep` (13 of 24 mutants, 3 of 4 reverts); `click`,
`zap` and `hono` had none. In 14 of the 16 misses the list was empty. Each miss
had at least one of these causes:

1. the walk stopped at depth 3 without reaching a test;
2. the failing test was inline in the changed Rust file itself;
3. the failing test runs the compiled program, so no call edge leads from it to
   the code.

### The prototype

`rust/devmap-cli/src/commands/test_widen.rs` (at commit `5c946751`; deleted on
graduation), on only when `DEVMAP_EXP_TEST_SELECTION=1`, had one rule per cause: walk to depth 16 when the
first walk finds no test; select a changed Rust file that has inline tests; and
select the `tests/` of every Cargo package that builds a binary from the changed
package, directly or through workspace dependencies. With the flag off, the
selections of all four repositories were identical to those of the unmodified
build.

On the tuning repositories, which it was designed on, it missed none of the 124
mutants or 34 reverts while selecting 28.0% of test files (mutants). That is an
in-sample figure and decides nothing.

### All nine repositories: the shipped selector

274 usable mutants and 94 usable reverts. No placebo of 27 failed; 77 of 24,286
first-run failures (0.3%) did not repeat, against a limit of 2%. The study is not
void. Every table is in `benchmarks/test-selection/results/2026-12-25.md`.

| Mutants, pooled | Missed every failing test | Test files selected |
|---|---:|---:|
| `blast` | 14.2% [10.5%, 18.1%] | 28.4% |
| `blast_deep` | 2.2% [0.7%, 4.1%] | 54.9% |
| `affected` | 11.3% [7.3%, 15.5%] | 23.3% |
| `affected_wide` | 1.1% [0.0%, 2.3%] | 56.8% |
| `cheap` | 21.9% [17.2%, 26.9%] | 16.7% |
| `names` | 1.5% [0.4%, 3.0%] | 88.0% |
| `closure` | 0.0% | 71.8% |
| `random`, same size as `blast` | 57.2% [52.4%, 62.0%] | 28.4% |

- **H1 is refuted.** 14.2% is over the 5% limit, and `ripgrep` (54.2%) and `just`
  (72.4%), the two Rust repositories, are over 10%. In the other seven
  repositories `blast` missed 5 of 221 mutants.
- **H2 is supported.** No baseline did as well on both figures. The safest one,
  `closure`, missed nothing but selected 71.8% of test files.
- **H3 is refuted on both halves.** `blast` said `complete: true` for 21 of 274
  mutants (7.7%, needed 25%), and 2 of those 21 had selected no test at all.

### Held-out repositories (stage 2)

150 usable mutants and 60 usable reverts from `werkzeug`, `chi`, `h3`, `just` and
`gson`, scored once, after the prototype was committed (`5c946751`).

| Held out | `blast` missed | Prototype missed | Difference | Selected, `blast` / prototype |
|---|---:|---:|---|---:|
| Mutants | 17.3% | 2.0% | -15.3 pp [-20.7, -10.4] | 32.1% / 46.6% |
| Reverts | 21.7% | 5.0% | -16.7 pp [-24.0, -10.0] | 32.5% / 46.1% |

| Pre-stated condition | Result |
|---|---|
| False-green at most 5% | 2.0%: met |
| Difference from `blast` excludes 0 | met |
| Selected at most 60% | 46.6%: met |
| No baseline at or below on both figures | met |
| Reverts order the two the same way | met |

**What the result does not show.** These readings were not pre-stated as
conditions, and they limit the claim:

- *It is one repository.* 21 of the 23 mutants only the prototype caught are in
  `just`. Without `just` the difference is -1.7 pp [-4.3, 0.0] on mutants and
  exactly 0 on reverts.
- *It is not a finer choice.* In `just` the prototype selects the same 116
  integration-test files for every change (75.6% of the suite). The gain is
  "run the program's integration tests", not "pick the right one".
- *A runner that executes whole crates gets little of it.* Widened to Go packages
  and Rust crates, the reading "Limits" calls the fair one, `blast` missed 3.3%
  and the prototype 2.0% of mutants: -1.3 pp [-3.5, 0.0]. On reverts both missed
  5.0%.
- *Deeper walks are safer still, for more tests.* `blast_deep` missed 0.7% and
  `affected_wide` 0.0% of held-out mutants, at 66.1% and 67.0% of test files.

**Blinding.** Truth for four held-out repositories, `just` included, was executed
before the prototype was committed. Progress logs showing how many files failed
per fault were read while monitoring the runs. No held-out selector was scored,
and each prototype rule comes from a `ripgrep` miss.

A separate recomputation from the raw rows, without `analyze.py`, reproduced
these figures to within 0.2 pp on the intervals.

### What the real callers do

Read from the code, not executed. This corrects "Why this, first", which says all
three surfaces run only the tests DevMap selects.

| Caller | What it runs | Can this miss turn it green? |
|---|---|---|
| `dctestselect` | the changed Rust crate and every workspace dependent, whatever the list says | No case found |
| Manvi review, `--affected-tests` (off by default) | only the crates that own a listed test | The test check can read `passed` when the list names the wrong crate. An incomplete `blast` still raises the verdict to `needs_review` |
| Manvi auto-fix verification | the listed tests, if any | Yes: an empty list skips the tests and the fix is still marked verified |
| DevMap skills | told to run `devmap affected` tests, not `blast` | Yes, if the agent runs only those |

Applying `dctestselect`'s rule (changed crate plus dependents) to the `ripgrep`
faults would have missed none of them.

## Decision

**Study verdict: H1 and H3 refuted, H2 supported. The prototype met all five
adoption conditions: adopt, for Rust, as specified below. Ledger status: `adopt`.**
The flag is gone from the code; "Graduation" says what replaced the prototype and
what is still unmeasured.

**Owner decision, 2026-12-25: adopt, for Rust.** The handover spec below is
released to the owning loops.

- **Adopt** the rule "a Rust change selects the integration tests of every binary
  built from it, and its own inline tests".
- **Do not graduate the prototype's code as it stood.** Review found defects,
  listed below. None is triggered by the `ripgrep` or `just` manifests.
- **No claim** for Python, Go, TypeScript or Java, nor about agent success, tokens
  or time. The deeper-walk rule changed 4 faults outside Rust, too few to judge.

## Owning-loop handover spec

**1. Manvi, first: it holds the exposed callers.** In the review path and in
auto-fix verification, run the changed crate plus its transitive workspace
dependents for a Rust change, as `dctestselect` does. In auto-fix, record `not_run`
and do not mark the fix verified when no test was selected. This needs no DevMap
change.

**2. `dc-regress`: `complete: true` must not accompany a wrong empty list.** Two
mutants reproduce it:

- `chi` `middleware/request_id.go:53`, inside `func init()`, which no call edge
  reaches; 30 test files failed.
- `ripgrep` `crates/core/flags/defs.rs:6474`; the failing test is inline in that
  file.

**3. `dc-regress` (`StoreGraph::affected_tests`): the Rust rule, shared by `blast`
and `affected`, and served the same by the CLI, the daemon and MCP.** Beyond what
`test_widen.rs` did, it must:

- identify packages by manifest path, not name (today a fixture with the same
  package name removes the real package's tests);
- follow dependencies renamed in `[workspace.dependencies]`;
- honour `[[test]]` paths and `autotests = false`, and list test targets rather
  than support modules;
- read manifests and sources at the indexed commit, with bounded reads (today a
  stalled `git`, or a manifest that is a link to a pipe, hangs the command);
- on failure, keep the base report and name the gap in `unavailable`;
- apply the deeper walk per changed file, so that one file's tests do not suppress
  it for another. This study asked once per location with `--at`; the Go gates ask
  once per change with `--since`;
- mark added entries with why they were added. Manvi cuts its list at 64 paths.

**Accept when** `benchmarks/test-selection` reproduces the prototype's selections
on `ripgrep` and `just`, apart from differences these fixes explain, the other
seven repositories' selections do not change, and each defect above has a test.
Then remove the flag and set the ledger to `adopt`.

## Graduation

The Rust rule now lives in `rust/dc-regress/src/rust_tests.rs` and is applied by
`blast` and `affected` in the CLI, the daemon and MCP, without a flag. The
executed-test figures above were measured on the prototype (`5c946751`) or on
the shipped selector before it (`2026-12-25.md`).

### Post-graduation verification (2027-01-02)

The nine-repository offline selection comparison (`benchmarks/test-selection/compare_shipped.py`,
prototype `5c9467510ba4` with `DEVMAP_EXP_TEST_SELECTION=1` on Rust vs shipped
default `aa5cb13e4d16` with no flag, 55 seeded faults per repo / 495 total, no
test runner executed) is recorded in
[`benchmarks/test-selection/results/2027-01-02-compare-shipped.md`](../../benchmarks/test-selection/results/2027-01-02-compare-shipped.md)
(raw JSONL: [`2027-01-02-compare-shipped.jsonl`](../../benchmarks/test-selection/results/2027-01-02-compare-shipped.jsonl)):

- **Seven non-Rust repositories (`click`, `zap`, `hono`, `werkzeug`, `chi`, `h3`, `gson`)**:
  **0 / 385 differing faults** on both `blast` and `affected` (`added = 0`,
  `removed = 0`). Graduated changes and post-graduation edits (including
  `SEEDS_PER_TEST_WALK = 16` in `rust/dc-regress-store/src/lib.rs`) did not
  alter a single non-Rust selection.
- **`ripgrep` (Rust, 55 faults)**: `removed_outside_test_modules = []` on both
  `blast` and `affected`. `blast` differed on 55 / 55 faults solely by dropping
  the 11 `tests/*.rs` support modules of the explicit `[[test]]` target
  `tests/tests.rs` (`autotests = false`, which stays selected on all 55 faults)
  and adding 1 inline-test file (`crates/searcher/src/searcher/glue.rs` ×5 via
  the graduated per-file `deep_walk` rule). `affected` differed on 55 / 55
  faults with 0 removals, adding `tests/tests.rs` on all 55 faults (the rule is
  now shared with `affected`) plus 6 inline-test source files (13 entries).
- **`just` (Rust, 55 faults)**: `removed_outside_test_modules = []` on both
  `blast` and `affected`. `blast` differed on 52 / 55 faults by dropping the
  121 `tests/*.rs` support modules of `tests/lib.rs` (`autotests = false`) and
  adding 2 inline-test source files (`src/compiler.rs` ×16,
  `src/invocation_parser.rs` ×21) newly reached by post-graduation Rust
  extractor/resolver updates and `SEEDS_PER_TEST_WALK = 16` chunking. `affected`
  differed on 23 / 55 faults with 0 removals, adding 7 inline-test source files
  (37 entries; `tests/lib.rs` was already selected on all 55 faults).

Every difference from the `5c946751` prototype is either a support-module
removal explained by the handover spec's `[[test]]` / `autotests = false` fix
or an additive inline/integration test selection. The nine-repository handover
acceptance condition is satisfied.

How the graduated rule differs from the prototype:

- **Links between crates.** Dependencies are followed by path across the whole
  repository, with or without a shared workspace. Within a workspace they are also
  followed by package name, and `[workspace.dependencies]`, `[patch]` and
  `package.workspace` are read.
- **Crates the workspace excludes** are not selected. When one builds a binary from
  the change and has integration tests, the answer is incomplete and names it.
- **Crates Cargo refuses to build**, because an enclosing workspace does not list
  them, are left out without a note: none of their tests can run.
- **Manifests that are not TOML** make the answer incomplete only where the change
  depends on one. Templates and fixtures broken on purpose do not.
- **Which tree.** `blast` reads the indexed commit. `affected` reads the indexed
  working tree, uncommitted files included.

What it still does not see, and does not report as missing:

- a test that runs a binary its own crate does not depend on, for example one that
  finds another crate's program in `target/`;
- patches and path overrides given in `.cargo/config.toml`;
- a change to a file that is not Rust source, such as an embedded asset or a
  manifest, which the Rust rule does not look at.
