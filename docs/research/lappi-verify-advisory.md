# Retroactive Baseline Study: `DEVCOUNCIL_LAPPI_ASK`

- **Study ID**: `lappi-verify-advisory`
- **Repository**: `DevCouncil`
- **Flag**: `DEVCOUNCIL_LAPPI_ASK` (grandfathered env var; companion `DEVCOUNCIL_LAPPI_COLLECT`)
- **Code references**: `backend/go_orchestrator/devcouncil/verify/lappi.go`, `backend/go_orchestrator/devcouncil/lappi/asker.go`
- **Status**: `grandfathered`
- **Owning loop**: `devcouncil-verify`

## Pre-stated hypothesis

Querying the local Lappi agent (`code.defect_class`) on redacted per-file diffs
after deterministic rigor gates (`DEVCOUNCIL_LAPPI_ASK=1`) will surface
high-signal advisory defect findings without altering blocking verify verdicts
or leaking withheld secret diff sections.

## Refuting result

This study would be refuted (triggering `drop`) if:

- calibrated advisory findings produce a false-positive rate that degrades
  developer trust during verification, or
- calibration entries remain unavailable across supported models so requests
  continue to refuse with `calibration_entry_missing` indefinitely.

## Baseline comparison

Baseline deterministic verification (`DEVCOUNCIL_LAPPI_ASK` unset) runs rigor
gates with zero model calls. With `DEVCOUNCIL_LAPPI_ASK=1`, every request is
currently refused with `calibration_entry_missing` on the span slot, so no
advisory gap is emitted and no committed precision/recall evaluation report
exists yet.

## Decision

**Status: `grandfathered` (pending calibration and evaluation for `adopt` / `iterate` / `drop`).**

`DEVCOUNCIL_LAPPI_ASK` and `DEVCOUNCIL_LAPPI_COLLECT` remain backward-compatible
and off by default. No blocking verdict may depend on Lappi output while this
study is not `adopt`.

## Owning-loop handover spec

- **Owner**: `devcouncil-verify` maintainers.
- **Graduation criteria**: Land calibrated model entries, record precision/noise
  evaluation against labeled diffs, and update `status` to `adopt` (or `drop`
  and remove the `lappi` verify hook).
- **Guardrails**: Preserve secret-diff withholding (`policy.WithholdSecretDiff`),
  non-blocking admission (`isAdmissibleLappiGap`), and off-by-default behavior.
