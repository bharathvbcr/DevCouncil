# What the shipped selector selects, against the prototype

Selections only. No test was executed, so nothing here measures a false-green
rate.

- **Old:** the build of commit `38c07bbb6`, the last before the rule shipped,
  which still reads `DEVMAP_EXP_TEST_SELECTION`.
- **New:** the build of commit `054f05af0`.
- **Corpus:** the nine repositories of [`corpus.json`](../corpus.json) at their
  pins, with 40 mutants and 15 reverts each, redrawn by
  [`compare_shipped.py`](../compare_shipped.py) with the study's seed.
- **Compared:** the set of files each binary lists, before any clean-run filter.
  Rust: the prototype (old, flag set) against the new default. Others: old
  default against new default. `affected` with `--budget 100000`.
- **Raw rows:** [`2026-12-30-shipped-selection.jsonl`](2026-12-30-shipped-selection.jsonl).

| Repository | `blast`: faults that differ, of 55 | `affected`: faults that differ, of 55 |
|---|---:|---:|
| click, zap, hono, werkzeug, chi, h3, gson | 0 each | 0 each |
| ripgrep | 55 | 55 |
| just | 52 | 9 |

**`blast` on ripgrep and just.** The new build adds nothing. Every file it no
longer lists is a support module of a declared `[[test]]` target
(`tests/tests.rs` in ripgrep, `tests/lib.rs` in just): the shipped rule lists
test targets, and the prototype listed every `.rs` file under `tests/`.

**`affected`.** The prototype never applied to `affected`, so these are the rule
being added: the `tests/tests.rs` target and inline tests.

**What this does not carry over.** The study scored a failing test by the file
of its module. A selection that names `tests/lib.rs` runs that module when the
target is run, but would be scored as a miss file by file. The study's 2.0%
false-green figure was measured on the prototype and has not been measured
again for the shipped selector.

**A difference this comparison found and that was fixed first.** A change in a
Rust file that landed in no symbol selected nothing from `blast`, because it
asked for tests only when the change seeded a symbol. Commit `054f05af0` selects
from the changed files too.
