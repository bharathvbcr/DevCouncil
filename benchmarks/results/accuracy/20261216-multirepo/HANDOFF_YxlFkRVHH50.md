# Resolver Handoff Spec for Loop `YxlFkRVHH50`: Remaining Unresolved Call-Site Patterns at HEAD (`20261216-multirepo`)

## 1. Context

After fixing benign non-symbol diff-line attribution in `dc-regress`, separating non-fatal per-seed walk caveats in `dc-regress-store`, and updating `benchmarks/accuracy/run_accuracy.py` to seed qualified `def_file::symbol` queries first, we re-ran the pinned 113-commit multi-repo accuracy corpus (`BurntSushi/ripgrep`, `uber-go/zap`, `colinhacks/zod`) at DevCouncil HEAD.

All three languages remain below the 80% `devmap impact` micro-recall gate, and `unresolved_namesakes` diagnostics provide candidate evidence that genuine resolver and extractor gaps—not harness seeding—account for a large share of the remaining recall deficit (note that namesake totals are an unverified candidate upper bound until each callee is confirmed to belong to the workspace rather than an external dependency):

| Repository (Language) | Cases | `devmap impact` Recall | `devmap impact` (+ `unresolved_namesakes` candidates) | Candidate Recall Ceiling | Zero-TP Cases | `walk_incomplete` |
|---|---:|---:|---:|---:|---:|---:|
| `BurntSushi/ripgrep` (Rust) | 40 | 44.3% (27/61) | 55.7% (34/61) | +11.4 pp | 17/40 | 100.0% (40/40) |
| `uber-go/zap` (Go) | 33 | 55.4% (31/56) | 76.8% (43/56) | +21.4 pp | 7/33 | 69.7% (23/33) |
| `colinhacks/zod` (TypeScript) | 40 | 11.4% (10/88) | 19.3% (17/88) | +7.9 pp | 33/40 | 85.0% (34/40) |
| **Overall** | **113** | **33.2% (68/205)** | **45.9% (94/205)** | **+12.7 pp** | **57/113** | **85.8% (97/113)** |

## 2. Top Unresolved Call-Site Patterns by Language

Data source: `benchmarks/results/accuracy/20261216-multirepo/measurements.jsonl`.

### A. TypeScript (`colinhacks/zod`) — 11.4% recall (33/40 zero-TP)

- **Unresolved site classifications (`unresolved_namesakes`):**
  - `external`: **68** sites
  - `uninferred_receiver`: **49** sites
  - `local_binding`: **4** sites
- **Top missed symbols (by false-negative caller files):** `properties` (14), `ZodType` (6), `discriminatedUnion` (5), `literal` (4), `regex` (3), `compile` (3), `partial` (3), `ZodNumberFormat` (3).
- **Observed failure patterns:**
  1. **Namespace/barrel re-export chains misclassified as `external`:** Calls such as `z.core.flattenError(...)` (`zod-blast-001`) and `util.cached(...)` (`zod-blast-004`) go through `export * as core from ...` / barrel re-exports and are classified as `external` instead of resolving to workspace definitions.
  2. **Fluent/chained method receivers:** Chains such as `z.string().min(...).max(...).regex(...)` (`zod-blast-003`) lose receiver type across chained calls and fall into `external` or `uninferred_receiver`.
  3. **Uninferred local variable receivers:** Calls on typed parameters/locals such as `schema.properties` and `cat.properties` (`zod-blast-002`).
  4. **Extractor coverage gap (non-call-site):** Top-level factory assignments (`export const ZodDate = core.$constructor(...)`) and Vitest/Jest `test("...", () => { ... })` blocks are not extracted as symbols, which also accounts for the remaining `outside_every_symbol` ranges in `devmap blast`.

### B. Go (`uber-go/zap`) — 55.4% recall (+21.4 pp recoverable via `unresolved_namesakes`)

- **Unresolved site classifications (`unresolved_namesakes`):**
  - `external`: **57** sites
  - `uninferred_receiver`: **13** sites
- **Top missed symbols (by FN):** `StubTime` (4), `Enabled` (3), `AddString` (3), `NewJSON` (3), `EncodeEntry` (2), `Output` (2), `NewHandler` (1), `AddComplex64` (1).
- **Observed failure patterns:**
  1. **Intra-module interface & cross-package method calls misclassified as `external`:** Calls on interface-typed receivers (`arr.AppendByteString`, `co.Enabled`, `o.Enabled`, `enc.AddString` in `zap-blast-011`, `zap-blast-017`, `zap-blast-022`) are logged as `external` instead of resolving to implementing types in the same Go module.
  2. **Local interface/encoder receivers (`uninferred_receiver`):** `enc.EncodeEntry` and `json.EncodeEntry` in benchmark and test files (`zap-blast-018`).
- **Candidate impact ceiling:** Resolving Go interface-method dispatch within the same module has a candidate recovery ceiling from **55.4%** toward **76.8%** (subject to verifying each candidate callee is intra-module).

### C. Rust (`BurntSushi/ripgrep`) — 44.3% recall (+11.4 pp candidate ceiling via `unresolved_namesakes`)

- **Unresolved site classifications (`unresolved_namesakes`):**
  - `uninferred_receiver`: **108** sites
  - `unresolved`: **39** sites
  - `external`: **24** sites
  - `local_binding`: **6** sites
- **Top missed symbols (by FN):** `regex` (5), `empty` (4), `files` (3), `encoding` (3), `long_version` (2), `matches` (2), `read_dir` (1), `alias` (1).
- **Observed failure patterns:**
  1. **Field-projected & chained `self` receivers (`uninferred_receiver`, 108 sites):** Tuple-struct and field-projected receivers such as `self.0.dir.as_path()` (`ripgrep-blast-003`) and `self.wtr.into_inner()` (`ripgrep-blast-011`) fail receiver type propagation.
  2. **Unverified `external`-classified namesake sites (24 candidate sites):** Some `external`-classified namesake sites are genuinely external dependencies (for example, `Hir::empty` and `Seq::empty` in `ripgrep-blast-010` resolve to the external `regex_syntax` crate rather than `HyperlinkPattern::empty` and add 0 TP / 3 FP); remaining `external` sites should be audited individually before treating them as workspace cross-crate failures.
  3. **Bare/module-path calls (`unresolved`, 39 sites):** Free/module-level calls such as `files` in `crates/core/main.rs` (`ripgrep-blast-004`).

## 3. Recommended Priority Order for `YxlFkRVHH50`

1. **Go intra-module interface & cross-package method resolution** (highest candidate ROI: up to +21.4 pp on `zap`, smallest surface).
2. **Rust field-projection (`self.field.method()`, `self.0.field.method()`) and bare/module-path resolution** (up to +11.4 pp candidate ceiling on `ripgrep`, 108 `uninferred_receiver` + 39 `unresolved` sites).
3. **TypeScript barrel/namespace re-export resolution (`export * as ...`), fluent chain return-type propagation, and factory `export const X = $constructor(...)` extraction** (addresses the 33/40 zero-TP cases on `zod`).

## 4. Reproducing & Verifying Gains

```bash
python3 benchmarks/accuracy/run_accuracy.py \
  --corpus benchmarks/accuracy/corpus.json \
  --repos-dir /tmp/accuracy-corpus \
  --devmap rust/target/release/devmap \
  --cases-dir benchmarks/results/accuracy/20261216-multirepo \
  --out /tmp/accuracy-verify
```
