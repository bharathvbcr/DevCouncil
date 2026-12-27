# Analysis Plane (Rust) — Port Status Ledger

> **This is not the kernel ledger.** The kernel crates (`devmap-*`) now live
> in this same workspace. Open work for both planes is indexed in
> [`docs/archive/devmap/AGENT_PLAN.md` → Consolidated open-work register](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/AGENT_PLAN.md#consolidated-open-work-register-2026-09-02)
> (section E covers this plane). This file stays authoritative for the analysis-plane
> detail; the kernel port ledger is archived at [`docs/archive/devmap/STATUS.md`](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/devmap/STATUS.md). Follow-up ledger (frozen at its last tracked commit): [`docs/TODO.md`](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/TODO.md).

**What this is:** the six `dc-*` crates MANVI also carries (`dc-evidence`,
`dc-glob`, `dc-grep`, `dc-proc`, `dc-store`, `dc-verify`) and their Go clients,
ported from the MANVI harness (`~/Code/devtools/Manvi`) into DevCouncil starting
2026-09-01. The workspace also holds `dc-regress` and `dc-regress-store`, which
have no MANVI counterpart, and `dc-redact` (2026-10-07): the credential table
split out of `dc-verify` so GitPulse can vendor it without `dc-verify`'s
tree-sitter. `dc-verify` depends on it by path, and `dc-redact` has landed on DevCouncil
`main` and is symlinked beside `crates/dc-verify` in MANVI.

**Read this file as a dated record.** It was written on 2026-09-01, when the
Python `src/devcouncil/` still existed and nothing called this code, and its
"not a replacement" framing was true then. It is not true now (checked
2026-10-07): `src/` is gone (Phase 7, 2026-09-10), and the Go host's
`verify.Run` spawns `dcverify` (`backend/go_orchestrator/devcouncil/verify/orchestrate.go`),
with `dc/store`, `dc/dcgrep` and `dc/dcverify` as the Go clients. [§4](#4-what-this-does-not-yet-improve)
and [§5](#5-state-of-the-handoff) compare against Python that no longer exists;
they stay as the record of why the cutover went the way it did, and the Python
columns in them describe nothing that runs.

> **These are DevCouncil components, and DevCouncil is upstream.**
>
> They were authored in MANVI and ported here, but that is history, not
> ownership. DevCouncil is the component layer: `devmap`, `dcstore`, `dcverify`
> and `dcgrep` are components with a JSON-on-stdio contract, useful to anything
> that speaks it. MANVI is the harness that unifies them — it resolves each one
> as a binary from `PATH` and **links none of them**. These crates are edited
> here and only here: MANVI's `crates/dc-*` entries are symlinks into this
> directory, not copies ([§6](#6-one-owner-manvi-symlinks), closed 2026-10-07).
>
> The relationship, the component inventory, and the checklist a newly ported
> component must satisfy live in MANVI's
> [`docs/COMPONENTS_AND_HARNESS.md`](../../Manvi/docs/COMPONENTS_AND_HARNESS.md).
> This ledger covers only the analysis-plane components that landed here.

This ledger follows `docs/archive/devmap/STATUS.md`'s convention: claims are labelled
**verified** (a command was run and its output read), **inferred**, or
**unverified**. Passing tests are local mechanical evidence, not evidence of a
soak, of CI, or of production parity.

---

## 1. What landed

Line counts are `src/` versus the whole crate (the difference is `tests/`), and
exclude `rust/target/`, which holds generated sources from build scripts.

| Component | Lines (src / total) | Role |
|---|---|---|
| `rust/dc-glob` | 239 / 239 | CPython `fnmatch` semantics, zero dependencies |
| `rust/dc-grep` | 1,730 / 1,730 | Ignore-aware repository search on ripgrep's own engine |
| `rust/dc-store` | 2,675 / 3,621 | Task + lease store over DevCouncil's `state.sqlite` schema |
| `rust/dc-verify` | 1,793 / 2,554 | Unified-diff parsing, scope classification, rigor gates, diff↔coverage |
| **Rust total** | **6,437 / 8,144** | |
| `backend/go_orchestrator/dc/{store,dcgrep,devmap}` | — / 8,376 | Go IPC clients across the process boundary |
| `backend/go_orchestrator/{proc,testsupport}` | — / 806 | Process-group control; build/locate real binaries for tests |
| `backend/go_orchestrator/repomap` | 584 / 946 | Code-graph artifact loader (client-side schema check) |
| **Go total** | **3,930 / 10,128** | |

The Go module is `github.com/bharathvbcr/DevCouncil/backend/go_orchestrator` and has
**zero third-party dependencies** (verified: `go.mod` has no `require` block; `go build ./...`
and `go vet ./...` both exit 0).

The Rust workspace pins `rusqlite` (bundled, `0.41.1`) so `dc-store` and
`devmap-store` do not carry two SQLite builds, plus ripgrep's `grep-regex` /
`grep-searcher` / `ignore`.

### Why two CI jobs rather than `cargo test --workspace` on every PR

The kernel is 50k lines and ~36 tree-sitter grammars; a full build takes minutes.
The analysis plane is a few thousand lines and a handful of dependencies, and
its whole value is that a test run is seconds. They share this workspace and
lockfile so `dcstore` and `devmap` cannot drift onto two SQLite builds. They
keep separate GitHub jobs so a `dc-grep` change does not compile the grammars.

They are also different components. The kernel answers *what does this code
mean*; `dc-*` answers *may this change proceed*. Both are DevCouncil components
and MANVI consumes them identically — `devmap`, `dcstore`, `dcverify` and
`dcgrep` are each resolved as a binary from `PATH`, linked by nothing. The
harness draws no distinction between them. The CI split is about build cost
rather than about status.

---

## 2. What was verified, and how

All commands run 2026-09-01 on darwin/arm64, `cargo 1.98.0`, `go1.26.4`,
DevCouncil `.venv` Python 3.12.13.

**Rust — verified.** `cargo test --workspace` in `rust/`: **130 passed, 0 failed,
0 ignored** at the time of the port. Now **134**; the four added are in
[§7](#7-change-log-since-the-port).

**Cross-language interop with DevCouncil's own Python — verified, and newly
executed.** `rust/dc-store/tests/interop.rs` drives both sides against one
`state.sqlite`: Rust acquires a lease and DevCouncil's own
`devcouncil.storage.native.TaskLeaseRepository` reads it back, then the reverse,
then both agree on expiry. **3 passed in 1.33s** (a skip is 0.00s). This is the
load-bearing result of the port: it is direct evidence that the Rust store and
DevCouncil's SQLModel repository agree on schema, token and timestamp semantics
on the same file.

**Go — verified.** `go test ./...` in `backend/go_orchestrator`: **862 test and
subtest executions, 862 passed, 0 skipped, 0 failed.** These are not mock-only:
`testsupport` builds the real `dcstore` / `dcverify` / `dcgrep` binaries out of
`rust/` and the tests exec them.

**The live devmap contract — verified.** `dc/devmap`'s three `TestTheLive*` tests
build a fixture repository and drive the **real** `devmap` binary
(`/Users/bharath/.cargo/bin/devmap`), asserting the field names this package
decodes actually arrive. All 3 passed.

### Red demonstrations — the gates were shown to fail, not assumed to work

A passing test is not evidence until it has been shown it can fail.

1. **Interop cannot silently vanish.** With `.venv` moved aside and
   `DC_STORE_REQUIRE_INTEROP=1`, all three interop tests **FAILED** with
   "schema and timestamp agreement is UNPROVEN", rather than reporting `ok`.
   Restored and re-run green.
2. **The live devmap tests depend on devmap.** With `devmap` removed from `PATH`,
   all three `TestTheLive*` tests reported `--- SKIP`, not `--- PASS`. So the
   earlier PASS is evidence that the binary ran.

---

## 3. Changes made during the port

Four, all forced by the move. Everything else was byte-identical to MANVI.
(The four no longer differ anywhere: MANVI's `dc-*` entries are symlinks to
these crates, so there is one copy. See [§6](#6-one-owner-manvi-symlinks).)

1. **`dc-glob` fixture path.** The CPython `fnmatch` parity fixture lives once,
   at `testdata/fnmatch-parity.tsv` in the repository root. `dc-glob` and the Go
   `fnmatch` package both read that file. Earlier copies under `rust/testdata/`
   and `backend/testdata/` were byte-identical and could drift apart without a
   test noticing.
2. **`dc-store` interop root resolution.** It walked *three* levels up and re-entered
   by the literal name `DevCouncil`, which was right when the crate lived in a
   sibling repository. It now resolves the repository as its own ancestor
   (`<repo>/rust/dc-store` → two levels up). The old form would have been correct
   here only by a coincidence of depth, and only for a checkout named `DevCouncil`
   — a worktree under any other name would have reported "no venv" for what was
   really "cannot find the repository I am inside".
3. **`dc-store` interop skips are now optionally fatal.** The file header promised
   a skipped interop check never looks like a passed one, but `eprintln!` +
   `return` prints `ok`. Now that the interpreter is `.venv/bin/python` *inside this
   checkout*, "missing" means an unprovisioned tree rather than an unrelated
   machine. `DC_STORE_REQUIRE_INTEROP=1` turns the skip into a failure so CI can
   demand the evidence; unset, the behaviour is unchanged.
4. **`testsupport` workspace location.** MANVI's Rust workspace is `crates/`;
   DevCouncil's is `rust/`. The literal was spelled in five places; the package now
   discovers which of the two holds `Cargo.toml` instead of hard-coding either.
   The entry point is `testsupport.RustWorkspace(t)` — a func, not a constant,
   because it stats the candidate before returning it. The marker names are the
   package-level `workspaceDirs`, read by nothing but `findWorkspace`, which
   returns the repository root and the workspace from one walk; a test asserting
   where the workspace lives restates the markers independently rather than
   importing the list it is checking.

**Renamed, as a decision taken with Manvi (its GAP-19):** `testsupport.AllowSkipEnv`
is `DEVCOUNCIL_TEST_ALLOW_SKIP` (was `MANVI_TEST_ALLOW_SKIP`), the build lock is
`.devcouncil-testbin.lock` (was `.manvi-testbin.lock`) and the stable copies
live in `target/devcouncil-testbin/` (was `target/manvi-testbin/`). There is no
deprecation window in which the old variable still grants a skip: honouring it
would let a stale config keep a seam uncovered, which is the failure this
package exists to prevent. It is kept as `retiredAllowSkipEnv` only so a config
that still sets it fails naming the replacement, and Manvi's `verify.sh`
refuses both names. No CI workflow in either repository referenced the old
names. `TestTheOnDiskAndEnvironmentNamesAreDevCouncils` and
`TestTheRetiredOptInFailsNamingItsReplacement` pin both halves.

**Not ported:** `repomap/repomap_test.go` and `repomap/integrity_test.go`. Both
import `manvi/gate` and `manvi/policy`, which are the *policy* plane and are not
part of this port. They test `policy.FileGate` integration, not the artifact
loader, so they belong with that plane's port rather than here.
`repomap/stress_test.go`, which does not import them, came across and passes.

---

## 4. What this does **not** yet improve

This is the part to read before planning a cutover. The `dc-*` crates are the
foundation of a Rust/Go execution plane. They are **not** uniformly better than
the Python they resemble, and in one case they are clearly worse.

| Capability | DevCouncil (Python) | `dc-verify` (Rust) | Honest verdict |
|---|---|---|---|
| **Stub / placeholder detection** | `verification/stub_detector.py`, 369 lines: **AST parse** of changed files, per-language idioms, `devcouncil: allow-stub` escape hatch gated on the task mentioning scaffolding, assert-free test detection, skipped-test detection, separate stub-**declaration** audit | **2026-10-06:** `rigor::detect_stubs_with` + `stub_ast`: tree-sitter parse (Rust, Go, Python, TypeScript/TSX, Java and C#) of each changed file's post-image, read from `--root` and believed only when it matches the diff's added lines. Placeholders (`todo!`/`unimplemented!`, `panic("TODO")`, `raise NotImplementedError` as a whole body outside `@abstractmethod`, `throw new Error("not implemented")`) block and are `proven`; empty bodies are advisory, and block when a comment inside says unfinished. Skipped tests (`#[ignore]`, first-statement `t.Skip`, `pytest.mark.skip`/`unittest.skip`, `it.skip`/`xit`/…) are blocking `skipped_test`; tests with no assertion are blocking, `derived` `assert_free_test`. Neither is a hard-safety gap type in the Go host, so both block in gate mode `enforce` and are demoted in `advisory`. `allow-stub: <reason>` on or above the line, or above the enclosing function, moves the finding to advisory `stub_allowed` carrying the reason; the Go host turns that into a blocking `stub_detected` gap unless a trusted signed waiver covers it (then a non-blocking `stub_declared` gap). A marker with no reason is ignored, and no marker covers a skipped or assertion-free test. Other languages, unreadable or mismatched sources, and syntax errors fall back to the old substring check, labelled `derived`. **2026-10-08:** Java and C# are parsed (`tree-sitter-java`/`tree-sitter-c-sharp`, the workspace's pinned 0.23, approved by the owner): a throw statement or C# throw expression of `NotImplementedException`, or of any exception whose *string-literal* argument says not implemented / TODO / "Not supported yet", blocks and is `proven`, attributed to its enclosing method, constructor, property or local function; a bare `UnsupportedOperationException` is advisory; an empty method or local function is advisory, blocking when a comment inside says unfinished, reported on the method's name. One grading function (`rigor::thrown_placeholder`) serves both this and the line fallback. Java and C# test rigor is read too: JUnit `@Disabled`/`@Ignore`, TestNG `enabled = false`, xUnit `Skip =`, NUnit `[Ignore]`/`[Explicit]`, an unconditional skip call as the first statement, and tests with no assertion. A parsed Java or C# file counts in `stub_ast_parsed_files`, so the Go client lists `assert_free_test`/`skipped_test` as run. Without a usable post-image they fall back to line checks: a throw read as a statement across the lines its parentheses span and only where it is code (not inside a string literal or after `//`): `throw new NotImplementedException()` and any throw whose message says not implemented / TODO / "Not supported yet" block; a bare `throw new UnsupportedOperationException()` is advisory, because an immutable collection's mutator throws exactly that; `NotSupportedException` and other messages are not reported. The function an `allow-stub` marker covers is found by Java/C# method-declaration shape as well as by keyword, and in Java and C# files a C# `[Attribute]` line is an annotation the marker reaches across, as `@Override` is. The stub-**declaration** audit is ported: every added `allow-stub` comment that covers no finding is reported, advisory, under `stub_allowed` (to Go, a stub like any other declared one: blocking without a signed waiver). **2026-12-27:** more spellings of an empty body are read. Python: a body of only `pass`, `...` and a docstring in any mix, as the retired detector read it, outside `@abstractmethod`, `@overload`, the members of a class that names `Protocol` as a base, an `if TYPE_CHECKING:` block, and `.pyi` files. A comment on its own line above the first statement counts as inside the body, though Python's grammar puts it outside; one that ends the signature's line does not, in any language, and neither does a marker word in a docstring (`"""Stub."""` is how the standard library's `logging` documents finished no-ops). TypeScript/JavaScript: an arrow or function expression that is the whole value of a `const` or the default export, as well as a declaration or method; one passed as an argument, set as a JSX prop or object property, or given as a default is a callback and is not reported, nor is one assigned (`exports.save = () => {}`). **Known miss, by choice:** one held by a `let`, a `var` or a class field, which can be assigned again: in a local sample of 6,656 TS/JS files, 54 of the 55 `let` hits were assigned again in the same file and the other was named `noop`. So a stub spelled `handleSave = async () => {}` in a class is not reported. Measured on `tests/corpus/cases.txt` (90 cases, 0 false accepts, 0 false positives; the 20 empty-body cases gave 9 false accepts and 1 false positive before 2026-12-27; the 11 Java/C#/audit cases gave 10 false accepts and 1 false positive before the line checks; the 9 parsed-Java/C# cases gave 2 false accepts and 4 false positives before the parse path; on the original 45, disabling the parse path gives 12 false accepts and 3 false positives). | **Parity on the listed capabilities**, Python having been retired in Phase 7. Not ported: the Python escape hatch's "task mentions scaffolding" gate (here the reason is required and recorded instead). |
| **Secret / credential scanning** | `gating/checks/secret_scan_check.py`, wired into `verifier.py` and `gated_write.py` | `rigor::scan_secrets` over `dc-redact`: vendor prefixes, plus (2026-10-08) context detectors for a credential-named key assigned a literal, a URL's inline password, a command-line password (`mysql -p…`, `sshpass -p`, `curl -u`, `docker login -p`, `--password <value>`, `.netrc`), `Bearer`/`Token`/`Basic` authorization values and JWTs | **Measured 2026-10-08; Rust is better on every corpus.** Labels follow a written rule (header of `secrets.tsv`), applied by hand. The header also records a blind second labeller agreeing on 124/129 lines (kappa 0.922); that labeller's labels are not committed, so the agreement figure is **unverified**. *Held-out corpus* `dc-verify/tests/corpus/secrets_holdout_2.tsv` (46 lines, 20 secret), committed in `dd4fa7f5` before any gate ran over it, first run — **the generalisation figure**: precision **1.000 (18/18)**, recall **0.900 (18/20)** on the first run; the misses, `curl -u user:password` and Redis `requirepass <pw>`, were spellings no detector read. A `curl -u` detector (2026-10-10) closed the first, so the pinned figure is now 1.000 (19/19) / 0.950 (19/20); `requirepass <pw>` is pinned as a miss. Retired Python `SECRET_PATTERNS` on the same file: 0.636 (7/11) / 0.350 (7/20). *Tuning data:* `secrets.tsv` (144 lines, 80 secret; 30 rows added 2026-10-10 for vendor prefixes and `curl -u`, `docker login -p`, `--password <value>` and `.netrc`, and 14 on 2026-11-19 for the OpenAI service-account, Groq, Atlassian and Databricks prefixes, bare Google tokens, a vendor key inside a longer credential value, keys split across same-line literals, and a printf line that must stay clean) — 1.000 / 1.000, optimistic by construction; it includes nine settings and names under credential keys (`credentials: 'same-origin'`, `token: v1.Token`, `password: hashedPassword1`, …) that blocked commits until 2026-10-08 (precision 0.845 before that fix). `secrets_holdout.tsv` (50 lines, 22 secret) was held out until its first run (0.867 (13/15) / 0.650 (13/20)); every root cause it exposed was then fixed against it, so its 1.000 / 1.000 on those 48 lines is tuning data too; two rows added 2026-11-19 pin accepted misses (recall 20/22): a stray double quote earlier on a line that carries a split key, and Rust `concat!("A", "B")`. Retired Python on these: 0.848 (28/33) / 0.571 (28/49) and 1.000 (5/5) / 0.250 (5/20). Python figures from `dc-verify/tests/corpus/retired_python_oracle.py`, which runs the retired code from git; Rust's counts are pinned by `tests/classifier_corpus.rs`. Redaction reads one line at a time, as detection does, and runs in linear time per line (a 400 KB line took 99 s in a debug build before). A key split across quoted literals on one line (`"AKIA" + "…"`, `"sk-proj-" "…"`) is read as one literal; an apostrophe or lifetime earlier on the line, or a literal in front of the key, does not hide it, and a printf format or `$VAR` literal is a reference, not a piece. Not detected, by choice: a key split across added lines, a PEM body without its header, a passphrase with spaces assigned to a key (indistinguishable from a validation message such as `password: "is required"`), and a URL password containing an unencoded `/`, `?` or `#`, which RFC 3986 does not allow in userinfo and parsers read as the path. A sequential example such as `Bearer abc123def456ghi789` is a secret by the shape rule, like AWS's `…EXAMPLE` keys. Small samples, not a field rate. |
| **Orphan-diff / scope** | `checks/orphan_diff.py` reads `git diff --name-status`, exact set membership against planned paths | `parse_unified` + `classify_scope`, full unified-diff parse, fail-closed on malformed input; since 2026-10-08 normalises planned entries as the Go write gate does and judges a rename's source path, and reports `files` as the count of changed paths (a rename is two) so the Go client's in-scope + orphans = files check holds — until `060817c5` it did not, and every diff with a rename was refused | **Measured 2026-10-08.** On `dc-verify/tests/corpus/scope.txt` (25 cases, 36 hand-labelled paths; a blind second labeller agreed on 36/36, kappa 1.000): Rust precision **1.000 (14/14)**, recall **1.000 (14/14)**, pinned by `tests/classifier_corpus.rs`. Before the two fixes, on the first 22 cases: precision 0.917 (11/12), recall 0.917 (11/12) — a rename's source path into a planned destination was never judged (a false accept), and a file planned as `./path` was flagged because the entry was not normalised. The three rename/copy cases were added after the fix, by the same rule. The retired rule (exact membership of `git diff --name-only` paths in raw planned paths, from `orphan_diff.py` and `verify_orchestration.py:93`, modelled by `retired_python_oracle.py` since it ran against a live repository): precision 0.632 (12/19), recall 0.857 (12/14). |
| **Diff↔coverage** | `diff_coverage.py` + `coverage_measurement.py`, ~800 lines, runs the suite under instrumentation; coverage.py-centric | `coverage::parse` handles **Go `-coverprofile` and LCOV**; does not run anything | **Complementary, not competing.** Rust adds non-Python coverage formats; Python owns the instrumentation run. |
| **Lease mutual exclusion** | `storage/native.py`, same partial unique index | `dc-store`, same index, plus `verify_exclusion_index` reading `PRAGMA index_list` to refuse a database whose index is only *named* right | **Parity, plus one real hardening.** The value is that a Go/Rust plane can share the file — proven by the interop tests. |
| **Repository search** | Python-side helpers | `dc-grep`, ripgrep's linked engine, results as JSON | Additive; no Python equivalent was replaced. |

**Stub gate, measured 2026-10-10** (`tests/stub_measurement.rs`, `tests/stub_holdout.rs`,
`tests/corpus/retired_python_oracle.py`; a case is positive for a gate when
`cases.txt` expects anything but `clean`, flagged on a finding of any severity,
because the retired detector had no severity). On the 90-case `cases.txt`
(tuning data, written with the implementation; re-measured 2026-12-27, except the
"before" column, which is the first 70 cases on 2026-10-10):

| Gate | Tree path (new-file diffs) | Substring fallback, now | Substring fallback, before (70 cases) | Retired Python `stub_detector.py` (`3286db5e^`) |
|---|---|---|---|---|
| `stub_detection` | tp 39 fp 0 fn 0 tn 51 (1.000 / 1.000) | tp 29 fp 4 fn 10 tn 47 (P 0.879, R 0.744) | tp 21 fp 4 fn 5 tn 40 (P 0.840, R 0.808) | tp 28 fp 11 fn 11 tn 40 (P 0.718, R 0.718) |
| `assert_free_test` | tp 2 fp 0 fn 0 tn 88 | tp 0 fn 2 (R 0.000) | same | tp 0 fn 2 (R 0.000) |
| `skipped_test` | tp 4 fp 0 fn 0 tn 86 | tp 0 fn 4 (R 0.000) | same | tp 2 fp 0 fn 2 tn 86 (P 1.000, R 0.500) |

Every file without a usable post-image takes the fallback, so its numbers are the
ones that apply to a modified file the host cannot read, to a syntax error, and
to every language without a grammar here; it has no reading of tests at all. The
fallback now also reads `todo!(…)`/`unimplemented!(…)` with arguments, a Rust or
Go `panic` whose message opens with a placeholder phrase, Kotlin's `TODO(…)`, and
`throw new T(…)` in JS/TS/PHP/Kotlin through `thrown_placeholder`; a changed file
in a grammar language that the tree could not analyse (syntax error, too large,
parse past its 2 s budget) is reported in `stub_ast_degraded`, which the Go host
turns into a degraded run. *Held-out corpus* `tests/corpus/stub_holdout.tsv` (51
rows, 26 stub), labelled by the rule in its header before the fallback was
extended: fallback precision **1.000 (22/22)**, recall **0.846 (22/26)**; the
four misses are Swift `fatalError("not implemented")`, Scala `???`, Dart
`UnimplementedError` and a C `assert(0 && "not implemented")`, languages the
fallback does not read. The corpus was written by the implementer, not a second
labeller, and is small; treat both figures as samples, not field rates.

**Consequence:** the honest first cutover is **`dc-store`**, because interop is
proven and the semantics are identical. `dc-verify`'s rigor gates should be
treated as a *second opinion* alongside Python's, not a replacement, until a
differential run over real diffs says otherwise.

---

## 5. State of the handoff

**Closed since the port.**

- **CI exists.** [`.github/workflows/analysis-plane.yml`](../.github/workflows/analysis-plane.yml)
  covers `rust/**` and `backend/go_orchestrator/**` in two jobs
  that fail for different reasons: the `dc-*` crates on Linux/macOS/Windows
  (named packages, not `--workspace`, so they compile only the six
  tree-sitter grammars `dc-verify`'s AST stub checks use — four since
  2026-10-06, Java and C# since 2026-10-08;
  the Windows build of those grammars in this job is unverified until CI runs);
  and the Go clients driving real binaries, with
  a step that **fails if the live devmap contract tests skipped**. Kernel crates
  are gated by [`.github/workflows/rust.yml`](../.github/workflows/rust.yml).
  `rust/**` is in the analysis-plane trigger paths on purpose: `dc-*` and the
  Go clients live in one repository, so a component change must run the
  client's contract tests.
- **A build and install path.** `devcouncil install`
  ([`components/build.go`](../backend/go_orchestrator/devcouncil/components/build.go);
  it replaced `scripts/install-components.sh` on 2026-10-08)
  builds all four release, health-checks each **before** installing any, and
  installs by atomic rename. Its `dcstore` check refuses a binary that does not
  report `exclusion_index: verified` — demonstrated against the stale build that
  was installed on the author's machine, which omits the key entirely.
- **A component README.** [`README.md`](README.md) states the contract all four
  binaries follow, the command surfaces as the binaries themselves report them,
  and where to look next.
- **Formatting is enforced and clean.** `cargo fmt --all -- --check` passed only
  after fixing `dc-store/tests/requirements.rs`; without that, the new CI would
  have been red on its first run.

**Still open, and deliberately so.**

- **Nothing is wired to Python.** No Python consumer imports these binaries, and
  under the component model none needs to: DevCouncil owns the components, a
  harness consumes them. If a Python consumer is ever wanted, the pattern is
  `src/devcouncil/devmap_client.py` and its `try_connect` discipline — a store
  that cannot answer must not report a confident zero. Note `CONSUMERS.md`'s
  record of what that pattern cost last time: seven "hybrid" consumers whose
  Rust path never executed once, hidden by the Python fallback.
- **The execution plane is not a component.** MANVI's `gate`, `policy`, `grants`,
  `agent`, `llm`, `session`, `tools` and `ui` are the *harness*, not components,
  and are not candidates for porting into this repository.
- **No differential run over real diffs.** The stub gate now has a differential
  against the retired `stub_detector.py` on the hand-labelled corpus (§4), where
  the Rust tree path is exact and the Python detector is not; there is still no
  run over real repository diffs, so §4 keeps its "second opinion" caution for
  the fallback path, whose recall on tests is zero.
- **Windows is unproven for `dc-store`.** `dc-glob`, `dc-verify` and `dc-grep`
  were confirmed to `cargo check` for `x86_64-pc-windows-msvc` locally;
  `dc-store` compiles SQLite from source and could not be cross-checked from
  macOS. It is in the CI matrix because the kernel already builds bundled
  `rusqlite` on Windows, so the answer should be yes — but that is an inference,
  and the first Windows CI run is what settles it.
- **Linux is unproven locally.** Everything here was run on darwin/arm64. The
  new CI is what covers it, and it has not run yet.

---

## 6. One owner: MANVI symlinks

**Closed 2026-10-07 (owner decision, task ft-2d12d0425224bfd25bb671bb83a29f1f).**
From 2026-09-01 this section described two copies of the `dc-*` sources, here
and in MANVI, with nothing keeping them equal. That is no longer how MANVI is
built. Its `crates/dc-{evidence,glob,grep,proc,store,verify}` are symlinks to
`../../DevCouncil/rust/dc-*`, committed as symlinks (git mode `120000`; the
links date from 2026-09-11 and 2026-09-14). `dc-redact` is linked the same way.
`cargo metadata --manifest-path <manvi>/crates/Cargo.toml` resolves every
member through those links, and MANVI's CI places this repository at
`../DevCouncil` (`scripts/fetch-modules.sh`) before it builds. So there is one
source tree, this one, and a byte-diff between the two paths always comes back
empty because both name the same files. That empty diff proves nothing about
drift.

MANVI still does not *link* these crates at runtime. It resolves `dcstore`,
`dcverify` and `dcgrep` as binaries from `PATH`, as it does `devmap`.

The one thing still copied by hand is MANVI's `crates/Cargo.toml`
`[workspace.dependencies]`. A symlinked member inherits `foo.workspace = true`
from MANVI's workspace file, not this one. A key missing there fails the
workspace load and names the key. A key whose *version* differs builds without
complaint against a dependency this repository never tested. The decision is to
catch that with a pin-drift check in MANVI's `verify.sh`, filed as MANVI task
`manvi-dc-crates-pin-drift-check` (ft-2348d6433c6acaddcd1f9a69cb3742e4).

**Rule:** edit the crates here. When a crate gains a `workspace = true`
dependency, mirror that pin into MANVI's `crates/Cargo.toml`.

## 7. Change log since the port

**2026-09-01 — the requirements a task exists to satisfy now cross the boundary.**

`schema.rs` created `requirement_ids_json` and `acceptance_criterion_ids_json`
because they are in the DevCouncil schema it was transcribed from. `Store::task`
selected neither, `dcstore` emitted neither, and `dc.Task` had no field for
either — so every task reaching the Go plane reported no requirements and no
acceptance criteria. Not an empty list: absent. A requirement-coverage gate
reading this store would find nothing to check and report a task accountable to
no requirement exactly as it reports one accountable to all of them.

Added: the two columns to the task read (verbatim, never merged — there is
deliberately no `agent_appended_*` counterpart, because a task that could append
to its own requirements could discharge one by claiming it); the two keys to the
boundary reply; the fields to Go's wire and domain types; and `dc.Requirement` /
`dc.AcceptanceCriterion`, DevCouncil's model field for field.

Both Go types decode by hand because DevCouncil declares `required: bool = True`
and `source: ... = "planner"`, pydantic omits defaults when it serialises, and Go
zeroes an absent bool to `false`. With plain struct tags every criterion whose
producer omitted the key would have arrived **optional** — still listed, still
looking checked, no longer something the work must satisfy.

Verified: `cargo test --workspace` 134 passed / 0 failed (was 130), clippy clean;
`go test ./...` all 7 packages pass. The cross-language tests drive DevCouncil's
own pydantic models, including under `model_dump_json(exclude_defaults=True)` —
the hostile case where every defaulted key leaves the wire — and read the
`verification_method` / `priority` / `source` sets out of the Python `Literal`s
so a member DevCouncil adds and Go has not learned fails here rather than in
production. Red-demonstrated by dropping `llm_review` from the Go set and
watching the parity test fail.

**Still not wired.** This closes a gap the council port depends on; it does not
by itself make anything call the Rust plane.
