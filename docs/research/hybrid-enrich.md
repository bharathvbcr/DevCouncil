# Study: selective hybrid SCIP + bounded LSP enrichment (`DEVMAP_EXP_HYBRID_ENRICH`)

- **Study ID**: `hybrid-enrich`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_HYBRID_ENRICH` (removed; no binary reads it, and `DEVMAP_SCIP_INDEX` is read only by ingestion code no build calls)
- **Code references**: `rust/devmap-resolve/src/scip.rs`, `rust/devmap-resolve/src/lsp.rs` (`LspEnrichmentConfig::selective_hybrid`, `HYBRID_LSP_SERVERS`, `site_priority_for`), `rust/devmap-resolve/src/model.rs` (`Resolution::Scip`, `Resolution::ScipDispatch`), `rust/devmap-resolve/tests/hybrid_enrich.rs`, `benchmarks/hybrid_enrich_study.py`
- **Status**: `drop`
- **Owning loop**: `devmap-resolve`
- **Measurements**: [`benchmarks/results/hybrid-enrich/20261222-study/REPORT.md`](../../benchmarks/results/hybrid-enrich/20261222-study/REPORT.md), [`20261222-study/results.json`](../../benchmarks/results/hybrid-enrich/20261222-study/results.json), and follow-up [`benchmarks/results/hybrid-enrich/20261229-study/REPORT.md`](../../benchmarks/results/hybrid-enrich/20261229-study/REPORT.md) / [`20261229-study/results.json`](../../benchmarks/results/hybrid-enrich/20261229-study/results.json)

This file binds `DEVMAP_EXP_HYBRID_ENRICH` to the research ledger. Full per-repo tables, case-level deltas, did-not-run accounting, and reproduction commands live in the linked report.

## Pre-stated hypothesis

Gating selective offline SCIP index ingestion and a receiver-prioritized bounded LSP pass behind `DEVMAP_EXP_HYBRID_ENRICH=1` during `devmap build` — targeting strictly `uninferred_receiver` and `unresolved_member` sites in `resolution.unresolved` with explicit edge provenance (`Resolution::Scip` / `Resolution::LanguageServer`) and zero fallback to bare-name `UniqueGlobal` guesses — will:

1. Raise four-language `devmap impact` micro recall on `colinhacks/zod`, `apple/swift-argument-parser`, `pallets/click`, and `BurntSushi/ripgrep` (40 breaking PRs from `benchmarks/results/accuracy/20261221-multirepo/`) above **75.0%** while keeping micro precision **>= 20.0%**.
2. Raise DevCouncil SCIP caller oracle F1 (`benchmarks/results/scip-oracle/devcouncil-combined.json`) above `graphify` CLI (**0.687**) while cutting unverified cells from 9 to **<= 3**.
3. Keep query-time `devmap impact` median wall latency **< 0.500 s** across 3 deterministic repeats.

### Follow-up iteration hypothesis (SCIP symbol lookup fix)

Supporting native SCIP symbol parsing (`parse_scip_symbol`) in `devmap-query` and querying qualified SCIP callees in `benchmarks/hybrid_enrich_study.py` — while preserving bare-name ambiguity refusal in `refuse_ambiguous_endpoint` and the reader floor in [`protocols/schema-versions/v1.json`](../../protocols/schema-versions/v1.json) — will cut DevCouncil SCIP caller oracle unverified cells from 11 to **<= 3** (`resolution == Available`). If the verified oracle F1 still fails to exceed `graphify` CLI (**0.687**) or four-language `devmap impact` recall remains below the **65.0%** refutation floor (with TypeScript barrel/type-reference expansion and Swift `sourcekit-lsp` provisioning out of scope), the study is refuted and transitions to terminal **`drop`** with `DEVMAP_EXP_HYBRID_ENRICH` removed from code.

## Refuting result

The hypothesis is refuted if four-language `devmap impact` micro recall stays **< 65.0%** or if build-time enrichment exceeds the **90 s** `LSP_PASS_BUDGET` on **> 1 of the 4** repositories.

**Observed outcome: REFUTED.** On 3 deterministic offline repeats (`20261222-study`):

- Four-language `devmap impact` micro recall rose from **26.92% -> 30.77%** (+3.85 pp, +3 TPs), well below the **65.0%** refutation floor and **75.0%** success target; micro precision rose from **12.21% -> 13.48%** (+1.27 pp, below 20.0%).
- DevCouncil SCIP caller oracle F1 remained **0.5882** (P = 0.4167, R = 1.0000) with **11 unverified cells** on both arms despite ingesting **83 SCIP edges** (`scip-python 0.6.8` in 1.69 s) and **184 LSP edges**.
- Query-time `devmap impact` median wall was **0.109 s** (passing < 0.500 s), and only 1 of 4 repos (`colinhacks/zod`, 1/10 cases at 93.59 s; median 48.91 s) had a build exceed 90 s.

## Baseline comparison

Baseline: default `devmap build` (`DEVMAP_EXP_HYBRID_ENRICH=0`, tree-sitter syntax resolution only), plus frozen `rg` and raw LSP `references` from `benchmarks/results/accuracy/20261221-multirepo/REPORT.md` and frozen `graphify` CLI from `benchmarks/results/competition/20261221-sixtool-accuracy/REPORT.md`:

- **`pallets/click` (Python, `pyright-langserver`)**: Recall **30.77% -> 46.15%** (+15.38 pp), precision **8.89% -> 12.24%** (+3.35 pp), F1 **13.79% -> 19.35%** (+5.56 pp), 1,179 LSP edges added, median build 16.56 s.
- **`BurntSushi/ripgrep` (Rust, `rust-analyzer`)**: Recall **41.18% -> 47.06%** (+5.88 pp), precision **28.00% -> 30.77%** (+2.77 pp), F1 **33.33% -> 37.21%** (+3.88 pp), 16,026 LSP edges added across 7/10 commits (3/10 `did_not_run: timed_out`), median build 24.42 s.
- **`colinhacks/zod` (TypeScript, `typescript-language-server`)**: Recall **18.18% -> 18.18%** (0 pp), precision **6.25% -> 6.19%** (-0.06 pp), 35,125 LSP edges added, median build 48.91 s, max 93.59 s. Missing impact edges in Zod's breaking PRs are dominated by type-level, re-export, and barrel references rather than uninferred call receivers.
- **`apple/swift-argument-parser` (Swift, `sourcekit-lsp`)**: Recall **26.67% -> 26.67%** (0 pp), precision **66.67% -> 66.67%**, 0 edges added (`did_not_run: missing_binary` on Linux sandbox).
- **Regression suspects (20 bisect cases)**: Hit@1 **55.0%**, Hit@5 **75.0%**, MRR **0.6333** unchanged across both arms.
- **DevCouncil SCIP oracle (`20261222-study`, bare-name lookup)**: 0.5882 F1 / 11 unverified on both arms vs frozen `graphify` CLI 0.687 F1 / 16 unverified. All 11 unverified cells failed at `devmap impact` bare-name symbol lookup (`resolution != Available`).
- **DevCouncil SCIP oracle (`20261229-study`, after SCIP symbol lookup fix, 3 deterministic repeats)**: Supporting native SCIP symbol parsing in `rust/devmap-query/src/query_match.rs` and qualified SCIP callee queries cut unverified cells from **11 -> 0** (passing `<= 3`; `38` expected edges verified), with median query wall **0.2731 s** (baseline) / **0.2736 s** (hybrid) (< 0.500 s). However, verified F1 was **0.4965** (P = `0.3398`, R = `0.9211`, `35/38` TPs, `103` returned) on **both** arms despite adding `301` `rust-analyzer` LSP edges (+`41.51 s` build wall: `70.85 s -> 112.36 s`) — **+0.0000 F1 lift** and well below `graphify` CLI (**0.687** F1). External 4-repo clones under `/tmp/accuracy-corpus` were absent on this offline host and recorded honestly as `did_not_run: missing_corpus` (alongside `missing_binary` for `typescript-language-server`/`pyright-langserver`/`sourcekit-lsp` and `timed_out` for `rust-analyzer` after `256/1,175` files).

## Decision

**Status: `drop` (refuted; `DEVMAP_EXP_HYBRID_ENRICH` removed from code).**

The follow-up study (`20261229-study`) resolved all 11 unverified DevCouncil SCIP oracle cells (`11 -> 0`, `resolution == Available` on all 27 callee symbols while preserving bare-name ambiguity refusals in `refuse_ambiguous_endpoint`) and proved that additive call-site SCIP/LSP enrichment delivers **0.0000 F1 lift** (`0.4965` vs `0.4965`, vs `0.687` `graphify` CLI gate) because oracle precision (`33.98%`) is bounded by false-positive syntax callers rather than missing call edges. Combined with the frozen `20261222-study` refutation on the 4-language blast-radius suite (`30.77%` micro recall vs `65.0%` floor / `75.0%` target, `13.48%` precision vs `20.0%` target), the study is definitively refuted. `DEVMAP_EXP_HYBRID_ENRICH` and the build's hybrid pass are gone. The SCIP ingestion in `rust/devmap-resolve/src/scip.rs` and its tests remain with no production caller. The decision preserves `Resolution::Scip` / `Resolution::ScipDispatch` deserialization and the reader floor in [`protocols/schema-versions/v1.json`](../../protocols/schema-versions/v1.json).

## What the recorded figures rest on

- The `20261229-study` oracle run scored `devcouncil-combined.json`, which records no verified indexer digest, so nothing shows a real indexer wrote it. The harness waived that refusal without recording it; it now refuses unless `--allow-unverified-indexer` is passed, and writes which of the two it did into `results.json`.
- SCIP symbol input now covers a top-level descriptor only. A nested one (`Type#method().`) is left unparsed, because its last name alone would answer for every type in the file that has a member of that name. None of the SCIP symbols in that oracle file is nested.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` / `devmap-query` maintainers.
- **Closure state**: Terminal `drop` recorded in `docs/research/ledger.json` and `DEVMAP_EXP_HYBRID_ENRICH` removed from code (`check-research-ledger` clean). Native SCIP symbol lookup (`parse_scip_symbol`) remains in `rust/devmap-query/src/query_match.rs` with unit tests verifying qualified SCIP resolution and bare-name ambiguity refusal.
- **Guardrails**: Preserve bare-name ambiguity refusal in `refuse_ambiguous_endpoint`, the reader floor in [`protocols/schema-versions/v1.json`](../../protocols/schema-versions/v1.json), honest `did_not_run` accounting, and unmodified frozen baselines (`20261221-multirepo/`, `20261221-sixtool-accuracy/`, `20261222-study/`).
