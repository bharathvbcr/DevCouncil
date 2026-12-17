# Handoff Spec: TypeScript Call-Site Binding & `dc-regress` Completeness Calibration (Loop `YxlFkRVHH50`)

- **Target owning loop:** `YxlFkRVHH50` (DevMap resolver & `dc-regress` engine)
- **Originating loop:** Parity / accuracy benchmark loop (handoff-only; no Rust engine rewrites or harness changes in this PR)
- **Base commit:** `770d3f8fb` (`main`)
- **Baseline evidence:** [`benchmarks/results/accuracy/20261214-multirepo/REPORT.md`](../../../benchmarks/results/accuracy/20261214-multirepo/REPORT.md), [`measurements.jsonl`](../../../benchmarks/results/accuracy/20261214-multirepo/measurements.jsonl), [`blast_cases.json`](../../../benchmarks/results/accuracy/20261214-multirepo/blast_cases.json)
- **Status:** Handoff spec ready for sequenced execution in loop `YxlFkRVHH50`

---

## 1. Context & Problem Statement

In the `20261214-multirepo` accuracy benchmark across 113 breaking commits in `BurntSushi/ripgrep` (Rust, 40 cases), `uber-go/zap` (Go, 33 cases), and `colinhacks/zod` (TypeScript, 40 cases), the blast-radius suite was **REFUTED** on all three pre-stated parity gates:

| Metric | `20261214-multirepo` Baseline | Parity Gate | Gap Driver |
| --- | ---: | ---: | --- |
| `devmap impact` micro recall (overall) | `32.7%` (vs `rg` `84.9%`) | `>= 80%` | `colinhacks/zod` at `11.4%` (`33/40` zero-TP cases; `23/26` qualified queries zero-TP) |
| `devmap impact` `walk_incomplete` rate | `87.6%` (`99/113`) | `<= 50%` | `91/99` incomplete walks cite unresolved call sites |
| `devmap blast` `complete: false` rate | `100.0%` (`113/113`) | `<= 50%` | `113/113` `impact_incomplete`, `112/113` `affected_tests_incomplete`, `98/113` `change_unattributed`, `3/113` `seeds_capped` |

Per-repository breakdown from `measurements.jsonl`:

| Repo (Language) | Cases | `impact` Recall / Prec | `impact` Zero-TP | `impact` `walk_incomplete` | `impact` Truncated | `blast` Recall / `complete:false` | `blast` `change_unattributed` |
| --- | ---: | --- | ---: | ---: | ---: | --- | ---: |
| `BurntSushi/ripgrep` (Rust) | 40 | `42.6% / 38.2%` | `18/40` | `40/40` | `1/40` | `70.5% / 100.0%` | `37/40` |
| `uber-go/zap` (Go) | 33 | `55.4% / 23.3%` | `7/33` | `25/33` | `1/33` | `44.6% / 100.0%` | `27/33` |
| `colinhacks/zod` (TypeScript) | 40 | `11.4% / 6.5%` | `33/40` | `34/40` | `5/40` | `28.4% / 100.0%` | `34/40` |

**Why this is a handoff instead of a parity-loop rewrite:**
- Core TypeScript call-site resolution (`devmap-resolve` / `devmap-query`) and blast attribution / completeness semantics (`dc-regress` / `dc-regress-store`) are owned by loop `YxlFkRVHH50`.
- Keeping [`benchmarks/accuracy/run_accuracy.py`](../../../benchmarks/accuracy/run_accuracy.py) and [`benchmarks/accuracy/extract_cases.py`](../../../benchmarks/accuracy/extract_cases.py) frozen while `YxlFkRVHH50` lands engine fixes guarantees an apples-to-apples comparison against `20261214-multirepo`.

---

## 2. Sequenced Execution Plan (One Focused PR per Change)

1. **PR 1 (Loop `YxlFkRVHH50`) — TypeScript call-site binding:** Bind the dominant `colinhacks/zod` unresolved call-site patterns in `devmap-resolve` so inbound edges populate `items` rather than falling back to `unresolved_namesakes` in [`rust/devmap-query/src/engine.rs`](../../../rust/devmap-query/src/engine.rs) (`L1868-L1949`).
2. **PR 2 (Loop `YxlFkRVHH50`) — `dc-regress` completeness calibration:** Calibrate non-symbol diff attribution in [`rust/dc-regress/src/blast.rs`](../../../rust/dc-regress/src/blast.rs) (`L644-L667`, `L859-L1003`) and walk completeness propagation in [`rust/dc-regress-store/src/lib.rs`](../../../rust/dc-regress-store/src/lib.rs) (`L485-L646`).
3. **PR 3 (Parity loop) — Frozen-harness benchmark re-run:** Re-run the unmodified 113-commit accuracy suite (`benchmarks/accuracy/run_accuracy.py`) against the merged `devmap` binary, commit updated results under `benchmarks/results/accuracy/`, and only then update `docs/parity-matrix.json` / `docs/parity/` with verified numbers.

---

## 3. `colinhacks/zod` Failure Analysis (33 Zero-TP Cases, 23 Qualified)

Across the 40 `colinhacks/zod` blast-radius cases in `20261214-multirepo/measurements.jsonl`:
- **33 of 40** cases returned `tp = 0` for `devmap impact` (`7/40` returned `tp > 0`).
- **26 of 40** queries fell back to qualified `def_file::symbol` queries; **23 of those 26** still returned `tp = 0` (`10/14` bare queries returned `tp = 0`), confirming that the recall gap is a genuine TypeScript call-site resolution gap rather than bare-name ambiguity alone.
- Across `zod` `walk_incomplete_reason` strings, two resolver gap diagnostics dominate:
  - `an untyped receiver, a local binding`: **27 occurrences** (emitted by `rust/devmap-query/src/engine/gaps.rs:L1588`)
  - `an untyped receiver, a module loaded by path`: **18 occurrences** (emitted by `rust/devmap-query/src/engine.rs:L1983-L1985` for `unresolved_namesakes`)

### 3.1 Failure-Cluster Taxonomy

| Cluster | Description | Total Zero-TP | Qualified | Bare | Primary Action in Loop `YxlFkRVHH50` |
| --- | --- | ---: | ---: | ---: | --- |
| **A1** | Zero inbound edges (`items = 0`) with `unresolved_namesakes` populated | 5 | 5 | 0 | **Priority 1:** Bind namespace/re-export factory calls & receiver methods (`regex`, `alloc`, `keyof`, `discriminatedUnion`, `custom`) |
| **A2** | Near-zero edges (`items = 1`) with high `unresolved_namesakes` (`>= 50`) | 3 | 3 | 0 | **Priority 1:** Bind fluent/chained & namespace-imported schema calls (`properties`, `partial`, `literal`) |
| **A3** | Non-zero edges (`items > 1`) where true callers fell into `unresolved_namesakes` | 8 | 4 | 4 | **Priority 1:** Bind receiver/module-path calls (`ZodDiscriminatedUnion`, `superRefine`, `ZodLiteral`, `ZodString`, `flattenError`, `cached`, `ZodPreprocess`, `ZodMiniOptional`) |
| **B** | Intermediate reached symbols have unresolved call sites blocking transitive callers | 9 | 5 | 4 | **Priority 2:** Resolve untyped-receiver / local-binding hops on reached symbols (`_parse`, `ZodType` subclasses, `process`/`toJSONSchema`, `int`, `base64`/`cuid`, `installLazyProps`) |
| **C** | Zero edges and zero `unresolved_namesakes` (re-export / type-alias / `deno/lib` mirror) | 5 | 4 | 1 | Audit `_refine` (`packages/zod/src/v4/core/api.ts`) re-export/call binding; note `zod-blast-030/032/033/036` are Zod v3 `deno/lib/` ↔ `src/` mirrored copies (document, do not alter corpus harness) |
| **D** | Depth-3 cutoff only (no unresolved sites cited) | 3 | 2 | 1 | Secondary (`compileChild`, `EnumValues`, `CatchallOutput`); verify whether direct callers are missing or >3 hops away |
| **Total** | **All zero-TP `colinhacks/zod` cases** | **33** | **23** | **10** | |

### 3.2 Complete Table of All 33 Zero-TP `colinhacks/zod` Cases

All values are extracted directly from `benchmarks/results/accuracy/20261214-multirepo/measurements.jsonl` and `blast_cases.json`:

| Case ID | Cluster | Commit | Query Kind | Query (`devmap impact`) | `items` | `unresolved_namesakes` | Reached Unresolved | Trunc | GT Files (`count`) |
| --- | --- | --- | --- | --- | ---: | ---: | ---: | --- | --- |
| `zod-blast-003` | A1 | `6f0483671e` | qualified | `packages/zod/src/v4/classic/schemas.ts::regex` | 0 | `>= 50` | `>= 4` | no | 3 (`packages/treeshake/bundle-size.test.ts`, `optin-ladder.test.ts`, `template-literal.test.ts`) |
| `zod-blast-006` | A1 | `fb3af01f76` | qualified | `packages/zod/src/v4/core/memoizer.ts::alloc` | 0 | `7` | `>= 4` | no | 1 (`packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-017` | A1 | `d589186c20` | qualified | `packages/zod/src/v4/classic/schemas.ts::keyof` | 0 | `4` | `1` | no | 2 (`packages/zod/src/v4/classic/tests/object.test.ts`, `packages/zod/src/v4/mini/schemas.ts`) |
| `zod-blast-028` | A1 | `fe75806cbb` | qualified | `packages/zod/src/v4/classic/schemas.ts::discriminatedUnion` | 0 | `49` | `0` | no | 5 (`packages/bench/discriminated-union.ts`, `jit-union.ts`, `classic/tests/index.test.ts`, `mini/schemas.ts`, `mini/tests/index.test.ts`) |
| `zod-blast-029` | A1 | `6d47791be6` | qualified | `packages/zod/src/v4/classic/schemas.ts::custom` | 0 | `32` | `>= 4` | no | 3 (`packages/zod/src/v4/classic/tests/index.test.ts`, `packages/zod/src/v4/core/errors.ts`, `play.ts`) |
| `zod-blast-002` | A2 | `413cce9a8c` | qualified | `packages/zod/src/v4/classic/schemas.ts::properties` | 1 | `>= 50` | `>= 4` | no | 14 (`packages/zod/src/v4/core/{api,checks,compile,json-schema-processors,memoizer,schemas,visit}.ts`, `classic/checks.ts`, `mini/{checks,schemas}.ts`, 4 test files) |
| `zod-blast-010` | A2 | `43f729db4a` | qualified | `packages/zod/src/v4/mini/schemas.ts::partial` | 1 | `50` | `>= 8` | no | 3 (`packages/zod/src/v4/classic/schemas.ts`, `classic/tests/tuple.test.ts`, `mini/tests/index.test.ts`) |
| `zod-blast-022` | A2 | `20b464d642` | qualified | `packages/zod/src/v4/classic/schemas.ts::literal` | 1 | `>= 50` | `>= 5` | no | 4 (`classic/tests/literal.test.ts`, `mini/schemas.ts`, `mini/tests/index.test.ts`, `play.ts`) |
| `zod-blast-016` | A3 | `4975f3a0e9` | qualified | `packages/zod/src/v4/classic/schemas.ts::ZodDiscriminatedUnion` | 16 | `3` | `2` | no | 2 (`packages/zod/src/v4/core/api.ts`, `packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-018` | A3 | `9a34a3a60d` | qualified | `packages/zod/src/v4/classic/schemas.ts::superRefine` | 15 | `16` | `2` | no | 2 (`packages/zod/src/v4/mini/schemas.ts`, `play.ts`) |
| `zod-blast-020` | A3 | `7afe790d0f` | qualified | `packages/zod/src/v4/classic/schemas.ts::ZodLiteral` | 14 | `3` | `3` | no | 1 (`packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-034` | A3 | `579ecb2ef1` | qualified | `deno/lib/types.ts::ZodString` | 38 | `26` | `>= 110` | no | 1 (`src/types.ts`) |
| `zod-blast-001` | A3 | `6547554142` | bare | `flattenError` | 4 | `6` | `1` | no | 1 (`packages/zod/src/v4/classic/tests/error-utils.test.ts`) |
| `zod-blast-004` | A3 | `51caf01038` | bare | `cached` | 80 | `2` | `0` | yes | 2 (`packages/zod/src/v4/core/schemas.ts`, `packages/zod/src/v4/core/tests/cached.test.ts`) |
| `zod-blast-013` | A3 | `9d20fdc3c3` | bare | `ZodPreprocess` | 21 | `2` | `1` | no | 2 (`packages/zod/src/v4/classic/tests/preprocess-types.test.ts`, `packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-023` | A3 | `a6adb14801` | bare | `ZodMiniOptional` | 13 | `1` | `>= 10` | no | 1 (`packages/zod/src/v4/mini/tests/recursive-types.test.ts`) |
| `zod-blast-025` | B | `4897269451` | qualified | `packages/zod/src/v4/classic/schemas.ts::ZodType` | 80 | `0` | `>= 146` | yes | 6 (`classic/tests/assignability.test.ts`, `core/{core,schemas,util}.ts`, `mini/schemas.ts`, `mini/tests/prototypes.test.ts`) |
| `zod-blast-031` | B | `eda7df3143` | qualified | `deno/lib/types.ts::RefinementCtx` | 12 | `0` | `>= 20` | no | 1 (`src/types.ts`) |
| `zod-blast-035` | B | `35f0a3804f` | qualified | `deno/lib/types.ts::datetimeRegex` | 1 | `0` | `>= 4` | no | 2 (`playground.ts`, `src/types.ts`) |
| `zod-blast-037` | B | `9cc890d56e` | qualified | `src/types.ts::datetimeRegex` | 1 | `0` | `>= 4` | no | 1 (`deno/lib/types.ts`) |
| `zod-blast-040` | B | `9499375e7d` | qualified | `deno/lib/types.ts::executeRefinement` | 1 | `0` | `>= 4` | no | 1 (`src/types.ts`) |
| `zod-blast-008` | B | `773a48676e` | bare | `LazyPropsOf` | 1 | `0` | `1` | no | 1 (`packages/zod/src/v4/classic/schemas.ts`) |
| `zod-blast-011` | B | `a87ac3665f` | bare | `ZodNumberFormat` | 42 | `0` | `>= 4` | no | 3 (`packages/zod/src/v4/classic/tests/number.test.ts`, `core/schemas.ts`, `mini/schemas.ts`) |
| `zod-blast-015` | B | `767f320318` | bare | `ProcessParams` | 3 | `0` | `3` | no | 1 (`packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-019` | B | `d5e23683ca` | bare | `ZodStringFormat` | 80 | `0` | `>= 34` | yes | 2 (`packages/zod/src/v4/core/api.ts`, `packages/zod/src/v4/core/schemas.ts`) |
| `zod-blast-026` | C | `df73cb08bc` | bare | `_refine` | 0 | `0` | `0` | no | 2 (`packages/zod/src/v4/classic/schemas.ts`, `packages/zod/src/v4/mini/schemas.ts`) |
| `zod-blast-030` | C | `3e602d4312` | qualified | `deno/lib/helpers/util.ts::MergeShapes` | 0 | `0` | `0` | no | 1 (`src/helpers/util.ts`) |
| `zod-blast-032` | C | `ef588d036f` | qualified | `deno/lib/helpers/util.ts::addQuestionMarks` | 0 | `0` | `0` | no | 1 (`src/helpers/util.ts`) |
| `zod-blast-033` | C | `890556e857` | qualified | `deno/lib/helpers/util.ts::extendShape` | 0 | `0` | `0` | no | 1 (`src/helpers/util.ts`) |
| `zod-blast-036` | C | `edc5ddf110` | qualified | `src/helpers/util.ts::addQuestionMarks` | 0 | `0` | `0` | no | 1 (`deno/lib/helpers/util.ts`) |
| `zod-blast-007` | D | `9782f87c69` | bare | `compileChild` | 26 | `0` | `0` | no | 1 (`packages/zod/src/v4/core/tests/compile-differential.test.ts`) |
| `zod-blast-038` | D | `8b723d4173` | qualified | `deno/lib/types.ts::EnumValues` | 4 | `0` | `0` | no | 1 (`src/types.ts`) |
| `zod-blast-039` | D | `b9419146fc` | qualified | `deno/lib/types.ts::CatchallOutput` | 4 | `0` | `0` | no | 1 (`src/types.ts`) |

---

## 4. Workstream 1 (PR 1): TypeScript Call-Site Binding

### 4.1 Root Cause & Target Files

In [`rust/devmap-query/src/engine.rs`](../../../rust/devmap-query/src/engine.rs) (`L1868-L1949` and `attach_unresolved_namesakes_for_starts` at `L1951-L2010`), `traverse` runs the inbound call-graph walk (`self.traverse_over(...)`) and then attaches unresolved call sites from the ledger into `response.unresolved_namesakes` while marking `walk_incomplete`. Because `unresolved_namesakes` are deliberately **not** edges in `response.items`, any TypeScript call site that the resolver fails to bind drops out of `devmap impact` recall and simultaneously triggers `walk_incomplete`.

Target modules in `devmap-resolve` (and `devmap-extract` if missing facts are found during reproduction):

1. **Namespace / barrel re-export & workspace-package calls (`z.discriminatedUnion(...)`, `z.literal(...)`, `z.custom(...)`, `z.flattenError(...)`, `z.partial(...)`):**
   - [`rust/devmap-resolve/src/resolver/ts_mapping.rs`](../../../rust/devmap-resolve/src/resolver/ts_mapping.rs) (workspace package / `tsconfig` path & barrel mapping)
   - [`rust/devmap-resolve/src/resolver/jsobjects.rs`](../../../rust/devmap-resolve/src/resolver/jsobjects.rs) (`export * as z from ...` / default-exported namespace objects & spread/re-export chains)
   - [`rust/devmap-resolve/src/resolver/imports.rs`](../../../rust/devmap-resolve/src/resolver/imports.rs) & [`rust/devmap-resolve/src/resolver/import_path.rs`](../../../rust/devmap-resolve/src/resolver/import_path.rs) (`.js` extension remapping to `.ts` in ESM TypeScript imports, `package.json` `exports` subpaths such as `zod/v4` / `zod/v4/mini`)
2. **Untyped receiver / fluent method & chained factory calls (`schema.regex(...)`, `schema.superRefine(...)`, `schema.partial()`, `schema.keyof()`, `memo.alloc(...)`, `schema.properties`):**
   - [`rust/devmap-resolve/src/resolver/receiver_types.rs`](../../../rust/devmap-resolve/src/resolver/receiver_types.rs) (receiver type propagation through factory return types, fluent method chains, and local bindings)
   - [`rust/devmap-resolve/src/resolver/resolve_all.rs`](../../../rust/devmap-resolve/src/resolver/resolve_all.rs) (local-binding refusal vs. typed/factory-bound receiver dispatch)
   - [`rust/devmap-resolve/src/resolver/unresolved.rs`](../../../rust/devmap-resolve/src/resolver/unresolved.rs) (classification of unresolved sites)
3. **Constructor / `core.$constructor(...)` & wrapper factory patterns (`_refine`, `ZodLiteral`, `ZodDiscriminatedUnion`, `ZodType`):**
   - Audit how `zod` v4 defines schema constructors via `$constructor(...)` / `export const ... = ...` and verify that call sites invoking them via imported namespace or local variable bind as inbound edges rather than `unresolved_namesakes`.

### 4.2 PR 1 Acceptance Criteria

- Do **not** merge `unresolved_namesakes` blindly into `items` (preserve the no-wrong-edge invariant). Fix call-site binding in `devmap-resolve` so true TypeScript callers resolve to real edges.
- Add targeted unit/integration tests in `rust/devmap-resolve` and `rust/devmap-query` covering representative `zod` patterns:
  1. Barrel / namespace re-export factory call (`import * as z from "zod/v4"; z.discriminatedUnion(...)` / `z.literal(...)` / `z.custom(...)`).
  2. ESM `.js`-specifier import resolving to `.ts` source (`import { ... } from "./schemas.js"`).
  3. Fluent chained method call on a factory-returned schema (`z.string().regex(...)`, `z.object(...).partial()`, `schema.superRefine(...)`).
  4. Typed/constructed receiver method call (`memo.alloc(...)`).
- Verify `devmap impact` populates `items` for those patterns without falling back to `unresolved_namesakes`.
- All existing workspace tests pass with zero new dependencies.

---

## 5. Workstream 2 (PR 2): `dc-regress` Completeness Calibration

### 5.1 Root Cause & Target Files

In `20261214-multirepo`, `devmap blast` reported `complete: false` on **113 / 113 (100.0%)** commits across all three repositories (`ripgrep`, `zap`, `zod`):
- `impact_incomplete`: **113 / 113**
- `affected_tests_incomplete`: **112 / 113**
- `change_unattributed`: **98 / 113** (`37/40` ripgrep, `27/33` zap, `34/40` zod)
- `seeds_capped`: **3 / 113**

Two distinct calibration points in `dc-regress` and `dc-regress-store` drive this 100% `complete: false` rate:

#### Calibration Point 1 — `place_file` and `Unavailable::ChangeUnattributed` in [`rust/dc-regress/src/blast.rs`](../../../rust/dc-regress/src/blast.rs)

- **`place_file` (`L859-L1003`):**
  - When a file has no indexed symbols (`symbols.is_empty()`, `L860-L887`), every changed range is pushed as `UnattributedReason::FileNotIndexed` (even for benign non-code/non-symbol files such as lockfiles, changelogs, docs, or formatting/import-only edits).
  - When a file **is** indexed (`L954-L1003`), every diff hunk range that does not overlap a symbol span (`!hit`, `L991-L1002`) is pushed as `UnattributedReason::OutsideEverySymbol { nearest_symbol, lines_away }` — including blank lines, comments, import lines, module headers, or trailing newlines adjacent to placed symbol edits.
- **Roll-up (`L644-L667`):**
  - Any single entry in `unattributed` unconditionally pushes `Unavailable::ChangeUnattributed { ranges, lines, lines_unknown_ranges }` into `unavailable`, which forces `BlastReport.complete = false` (`BlastReport::new` at `L756-L767`).
- **Required calibration:**
  - Distinguish benign non-symbol diff lines (e.g., blank lines, comments, import/re-export lines, or non-indexed non-source files when all symbol edits in indexed files are placed) from genuinely unattributed executable/symbol code changes.
  - Retain `unattributed` detail for transparency/diagnostics where appropriate, but do **not** push `Unavailable::ChangeUnattributed` (and force `complete: false`) solely because a commit touched benign non-symbol lines alongside placed symbol edits.
  - Continue emitting `Unavailable::ChangeUnattributed` when a real coverage gap exists (e.g., `BasisMismatch`, `ContentUnavailable`, or an indexed source file whose substantive code edit fell outside every indexed symbol span with no placed symbol attribution).

#### Calibration Point 2 — `StoreGraph::impacted` and `StoreGraph::affected_tests` in [`rust/dc-regress-store/src/lib.rs`](../../../rust/dc-regress-store/src/lib.rs)

- **`StoreGraph::impacted` (`L485-L578`):**
  - Calls `engine.impact_layered_many(seeds, CONE_BUDGET, 0.0, depth as usize)` (`L506`).
  - Unconditionally promotes any `layered.edges.walk_incomplete` or `layered.blast_radius.layers.walk_incomplete` (`L519-L524`) into `WalkCompleteness::Incomplete`, which [`rust/dc-regress/src/blast.rs`](../../../rust/dc-regress/src/blast.rs) (`L707-L713`) turns into `Unavailable::ImpactIncomplete` -> `complete: false`.
  - Because `devmap-query` sets `walk_incomplete` whenever **any** single seed has an unresolved namesake anywhere in the repo (or hits the default depth bound), multi-seed `devmap blast` runs hit `impact_incomplete` on `113/113` commits.
- **`StoreGraph::affected_tests` (`L580-L656`):**
  - Mirrors the same unconditional propagation of `report.tests.walk_incomplete` and `report.blast_radius.layers.walk_incomplete` (`L634-L639`), causing `Unavailable::AffectedTestsIncomplete` on `112/113` commits (`blast.rs:L725-L730`).
- **Required calibration:**
  - Calibrate `StoreGraph::impacted` and `StoreGraph::affected_tests` so `WalkCompleteness::Incomplete` reflects **actionable** coverage gaps (e.g., `ResolutionAvailability::Unavailable`, query error, token-budget truncation, per-layer sample cap omission, unmatched targets, parse failures, or unresolved sites that materially block seed reachability) rather than flagging the entire blast report `complete: false` on a single benign/incidental unresolved namesake.
  - Keep honest caveats/diagnostics visible without collapsing `complete` into a permanent `false` constant.

### 5.2 PR 2 Acceptance Criteria

- Add unit/integration tests in `rust/dc-regress` verifying:
  1. A commit modifying an indexed symbol plus benign non-symbol lines (comments, blank lines, imports, or non-source docs) reports calibrated `complete: true` without `Unavailable::ChangeUnattributed`.
  2. A commit with a genuine attribution failure (`BasisMismatch`, `ContentUnavailable`, or unplaced code edit with zero placed symbols) still emits `Unavailable::ChangeUnattributed` and `complete: false`.
- Add unit/integration tests in `rust/dc-regress-store` verifying:
  1. `StoreGraph::impacted` and `StoreGraph::affected_tests` still report `WalkCompleteness::Incomplete` on genuine gaps (truncation, unmatched targets, omitted nodes, unavailable resolution, query failure).
  2. An incidental unresolved namesake does not unconditionally poison `complete` for an otherwise covered blast walk.
- All existing workspace tests pass with zero new dependencies.

---

## 6. Workstream 3 (PR 3): Frozen-Harness Re-Run & Verification

### 6.1 Frozen Harness Contract

During PR 1 and PR 2, [`benchmarks/accuracy/run_accuracy.py`](../../../benchmarks/accuracy/run_accuracy.py) (`L257-L340`) and [`benchmarks/accuracy/extract_cases.py`](../../../benchmarks/accuracy/extract_cases.py) **must remain unmodified** so post-fix measurements compare directly against `20261214-multirepo`:
- `run_devmap_impact` tries bare `symbol` first, falls back to `def_file::symbol` only when `resolution != "Available"`, reads `items[*].source_file` (never `unresolved_namesakes`), and uses default depth 3 and 2000-token budget.
- `run_devmap_blast` runs `devmap blast --since <parent_commit>` at the post-change commit and records `complete`, `walk_incomplete`, `seeds_capped`, and `change_unattributed`.

### 6.2 Reproduction Commands

After PR 1 and PR 2 merge in loop `YxlFkRVHH50`, rebuild the release `devmap` binary and re-run the frozen 113-commit corpus:

```bash
# 1. Build release binary (offline-safe once deps are cached)
cd rust && cargo build --release --locked -p devmap-cli --bin devmap

# 2. Ensure pinned external repos are cloned under /tmp/accuracy-corpus
#    (BurntSushi/ripgrep @ 3e85c6c1, uber-go/zap @ 4892335e, colinhacks/zod @ 3202cedf)

# 3. Re-run the frozen 113-commit corpus using the exact 20261214-multirepo case manifests
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261214-multirepo \
  --out benchmarks/results/accuracy/<YYYYMMDD>-post-ts-completeness
```

### 6.3 Post-Fix Success Gates

- `devmap impact` micro recall on `colinhacks/zod` rises measurably from `11.4%` toward the `80%` parity gate (with measurable gains or no regression on `ripgrep` and `zap`).
- `devmap impact` `walk_incomplete` rate drops below `50%` (down from `87.6%`).
- `devmap blast` `complete: false` rate drops below `50%` (down from `100.0%`).
- Only after a verified passing run on the frozen corpus may `docs/parity-matrix.json` / `docs/parity/` or READMEs be updated.

---

## 7. Constraints & Guardrails

- **Zero new dependencies:** Add no new Rust crates or Python benchmark dependencies without explicit maintainer approval.
- **No competitor code or branding:** Do not copy any external/competitor resolver or attribution code or branding.
- **Loop ownership boundary:** TypeScript resolver and `dc-regress` engine changes belong to loop `YxlFkRVHH50`; this spec hands off exact failure clusters and code targets without implementing cross-area engine rewrites in the parity loop.
- **No premature parity claims:** Make no parity or superiority claims in `README.md`, `docs/parity/`, or `docs/parity-matrix.md` until the post-fix frozen-corpus benchmark run passes.
- **One change per PR:** Land PR 1 (TS call-site binding) -> PR 2 (`dc-regress` completeness calibration) -> PR 3 (frozen-harness benchmark re-run).
