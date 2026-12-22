# Study: selective hybrid SCIP + bounded LSP enrichment (`DEVMAP_EXP_HYBRID_ENRICH`)

- **Study ID**: `hybrid-enrich`
- **Repository**: `DevCouncil`
- **Flag**: `DEVMAP_EXP_HYBRID_ENRICH` (environment variable; `1|true|yes|on` enables it; optional `DEVMAP_SCIP_INDEX` supplies offline `.scip` paths)
- **Code references**: `rust/devmap-resolve/src/scip.rs`, `rust/devmap-resolve/src/lsp.rs` (`LspEnrichmentConfig::selective_hybrid`, `HYBRID_LSP_SERVERS`, `site_priority_for`), `rust/devmap-resolve/src/model.rs` (`Resolution::Scip`, `Resolution::ScipDispatch`), `rust/devmap-cli/src/commands/build.rs`, `rust/devmap-resolve/tests/hybrid_enrich.rs`, `benchmarks/hybrid_enrich_study.py`
- **Status**: `iterate`
- **Owning loop**: `devmap-resolve`
- **Measurements**: [`benchmarks/results/hybrid-enrich/20261222-study/REPORT.md`](../../benchmarks/results/hybrid-enrich/20261222-study/REPORT.md) and [`results.json`](../../benchmarks/results/hybrid-enrich/20261222-study/results.json)

This file binds `DEVMAP_EXP_HYBRID_ENRICH` to the research ledger. Full per-repo tables, case-level deltas, did-not-run accounting, and reproduction commands live in the linked report.

## Pre-stated hypothesis

Gating selective offline SCIP index ingestion and a receiver-prioritized bounded LSP pass behind `DEVMAP_EXP_HYBRID_ENRICH=1` during `devmap build` — targeting strictly `uninferred_receiver` and `unresolved_member` sites in `resolution.unresolved` with explicit edge provenance (`Resolution::Scip` / `Resolution::LanguageServer`) and zero fallback to bare-name `UniqueGlobal` guesses — will:

1. Raise four-language `devmap impact` micro recall on `colinhacks/zod`, `apple/swift-argument-parser`, `pallets/click`, and `BurntSushi/ripgrep` (40 breaking PRs from `benchmarks/results/accuracy/20261221-multirepo/`) above **75.0%** while keeping micro precision **>= 20.0%**.
2. Raise DevCouncil SCIP caller oracle F1 (`benchmarks/results/scip-oracle/devcouncil-combined.json`) above `graphify` CLI (**0.687**) while cutting unverified cells from 9 to **<= 3**.
3. Keep query-time `devmap impact` median wall latency **< 0.500 s** across 3 deterministic repeats.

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
- **DevCouncil SCIP oracle**: 0.5882 F1 / 11 unverified on both arms vs frozen `graphify` CLI 0.687 F1 / 16 unverified. All 11 unverified cells fail at `devmap impact` symbol lookup (`resolution != Available`), and verified recall is already 100.0%.

## Decision

**Status: `iterate`.** Keep selective hybrid SCIP + bounded LSP enrichment behind `DEVMAP_EXP_HYBRID_ENRICH=1`, strictly off by default, and do **not** promote it to default-on. Selective enrichment delivered clean, precision-improving recall gains on Python (`+15.38 pp`) and Rust (`+5.88 pp`) with zero schema bump (`MIN_READER=30` preserved) and sub-110 ms query latency, proving the mechanism works where receiver inference is the bottleneck — but call-edge enrichment alone cannot reach the 75% recall gate or close the SCIP oracle unverified gap.

## Owning-loop handover spec

- **Owner**: `devmap-resolve` maintainers (SCIP adapter and selective LSP pass), with `devmap-query` for `devmap impact` symbol disambiguation and non-call reference traversal.
- **Next iteration**:
  1. Fix `devmap impact` symbol lookup / disambiguation so the 11 unverified SCIP oracle cells resolve (`resolution == Available`), and investigate false-positive caller pruning to lift oracle precision above 0.55.
  2. Extend TypeScript extraction/enrichment beyond call-receiver sites to cover type references, re-exports, and barrel modules (`colinhacks/zod`), and add `scip-typescript` / `scip-rust` offline index generation in the harness to compare SCIP-only vs LSP build latency.
  3. Re-run on a host with `sourcekit-lsp` installed so `apple/swift-argument-parser` is measured rather than `missing_binary`.
- **Graduation criteria**: Four-language `devmap impact` micro recall > 75.0% (micro precision >= 20.0%), DevCouncil SCIP oracle F1 > 0.687 with <= 3 unverified cells, query median < 0.500 s, and build enrichment <= 90 s on at least 3 of 4 repos. Once met, set `status` to `adopt` and remove `DEVMAP_EXP_HYBRID_ENRICH` in the same PR; if a follow-up iteration still falls below 65% recall, set `status` to `drop` and delete `DEVMAP_EXP_HYBRID_ENRICH`.
- **Guardrails**: `DEVMAP_EXP_HYBRID_ENRICH` must remain off by default, must never fall through to bare-name `UniqueGlobal` guesses, and must preserve `MIN_READER=30` compatibility.
