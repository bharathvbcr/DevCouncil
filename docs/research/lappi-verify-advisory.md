# Retroactive Baseline Study: `DEVCOUNCIL_LAPPI_ASK`

- **Study ID**: `lappi-verify-advisory`
- **Repository**: `DevCouncil`
- **Flag**: `DEVCOUNCIL_LAPPI_ASK` (retired env var; companion `DEVCOUNCIL_LAPPI_COLLECT`)
- **Code references**: retired (`backend/go_orchestrator/devcouncil/verify/lappi.go` and `backend/go_orchestrator/devcouncil/lappi/` removed)
- **Status**: `drop`
- **Owning loop**: `devcouncil-verify`

## Pre-stated hypothesis

Querying the local Lappi agent (`code.defect_class`) on redacted per-file diffs
after deterministic rigor gates (`DEVCOUNCIL_LAPPI_ASK=1`) will surface
high-signal advisory defect findings without altering blocking verify verdicts
or leaking withheld secret diff sections.

## Refuting result

This study is **refuted** under its pre-stated second refutation criterion:

- calibration entries remain unavailable across supported models so every
  `DEVCOUNCIL_LAPPI_ASK=1` request refuses with `calibration_entry_missing` on
  the span slot, emitting zero advisory gaps and yielding no measurable lift
  over deterministic verification.

## Baseline comparison

Baseline deterministic verification runs rigor gates (`dcverify`) with zero
model calls and preserves `policy.WithholdSecretDiff` secret redaction. With
`DEVCOUNCIL_LAPPI_ASK=1`, no local calibration entries exist in the repository
or local environment, so every `code.defect_class` request refuses with
`calibration_entry_missing` and produces zero advisory findings while carrying
dead orchestration, client, and diff-splitting code in `devcouncil/verify` and
`devcouncil/lappi`.

## Decision

**Status: `drop` (retired and removed).**

Applied the refutation criterion above: marked `lappi-verify-advisory` as
`drop`, removed `DEVCOUNCIL_LAPPI_ASK`, `DEVCOUNCIL_LAPPI_COLLECT`,
`backend/go_orchestrator/devcouncil/verify/lappi.go`, and
`backend/go_orchestrator/devcouncil/lappi/`, and kept
`policy.WithholdSecretDiff` secret redaction intact and verified.

## Owning-loop handover spec

- **Owner**: `devcouncil-verify` maintainers.
- **Closure**: `npm run check:research-ledger` confirms zero dangling
  references to `DEVCOUNCIL_LAPPI_ASK` or `DEVCOUNCIL_LAPPI_COLLECT` remain in
  code. Any future calibrated model advisory experiment must open a new study
  under `DEVMAP_EXP_*` with committed calibration entries and offline labeled
  precision/recall evaluation before shipping.
- **Guardrails**: `policy.WithholdSecretDiff` secret-diff redaction remains
  preserved in `backend/go_orchestrator/policy/diffread.go` and tested in
  `backend/go_orchestrator/devcouncil/verify/secret_read_test.go`.
