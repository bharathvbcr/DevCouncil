---
name: devcouncil-verification
title: DevCouncil Verification & Next Actions
description: Interpret DevCouncil verification results — blocking gaps, typed next_actions, diff coverage, and the stub and secret gates — and repair until evidence proves the diff.
triggers:
  keywords: [verification, verify, blocking gap, next action, diff coverage, dev verify, acceptance evidence, rigor]
  markers: [.devcouncil/config.yaml]
---

# DevCouncil Verification & Next Actions

DevCouncil's verifier is **deterministic** (no extra LLM calls for stub or secret detection).
It decides pass/fail from evidence: diffs, test output, coverage intersection, and policy checks.

This skill does not make verification mandatory. Check `gates.mode` first
(`dev gate status --json`):

- `enforce`: verification and effective blocking gaps govern task release.
- `advisory`: verification is optional; quality findings are recorded as advisory.
- `off`: quality verification is skipped. Report work as completed unverified.

Hard-safety findings remain blocking in every mode.

## Verification outputs

`dev verify TASK-ID --json` (or the MCP tool `devcouncil_verify_task`) returns:

- **`passed`** — no blocking gaps remain
- **`blocking_gaps`** — must fix before release only in `enforce` (hard safety
  remains blocking in every mode)
- **`next_actions`** — typed, machine-routable repair instructions
- **`rigor_applied`** — which rigor gates ran; when none did,
  **`rigor_skipped_reason`** says why. An empty list is not a clean result.

Read persisted state without re-verifying, from a shell:

```bash
dev tool call devcouncil_get_gaps --args '{"task_id":"T-1"}'   # gaps for task_id; read each gap's blocking field
dev tool call devcouncil_get_diff --args '{"task_id":"T-1"}'   # working-tree diff scoped to the task
```

The MCP tools `devcouncil_get_gaps` and `devcouncil_get_diff` give the same answer.
Exit status 0 answered, 1 refused, 2 malformed, 3 could not run here (never a clean result).

Those two are the whole persisted-state surface this host serves. The typed
actions and `allowed_next_tools` ride on the `devcouncil_verify_task` result;
evidence and the audit trail come from `dev verify TASK-ID --json` and the
persisted state under `.devcouncil/`.

## Next-actions contract

Each action includes:

| Field | Use |
|---|---|
| `gap_id` | Stable identifier for tracking |
| `gap_type` | e.g. `diff_not_exercised`, `stub_detected`, `orphan_diff` |
| `category` | Branch on this: `fix_code`, `add_test`, `fix_verification`, `scope`, `security`, `review`, `plan`, `refresh_map` |
| `severity` | `high` / `medium` / `low` |
| `blocking` | Must fix when true |
| `action` | Human-readable fix instruction |
| `file` / `line` | Precise location |
| `suggested_command` | Command to run after fixing |

Act on **blocking** actions first. Advisory actions surface quality issues but do not
block release.

## Rigor gates

The stub, secret and diff↔coverage gates run in the `dcverify` binary, which
verification spawns whenever it is installed. A gate mode in the last column names
the modes the finding blocks in; `off` runs no quality verification:

| Finding | Gap type | Blocks? |
|---|---|---|
| Added code whose body is a placeholder (`todo!()`, `unimplemented!()`, `raise NotImplementedError`) | `stub_detected` | Yes |
| Added function with an empty body and a comment inside saying it is unfinished | `stub_detected` | Yes |
| Added function with an empty body and no such comment | `stub_detected` (low) | No |
| Added `TODO` / `FIXME` / placeholder marker in a comment or string | `stub_detected` (low) | No |
| Added test that is unconditionally skipped | `skipped_test` | In `enforce`; demoted in `advisory` |
| Added test that asserts nothing | `assert_free_test` | In `enforce`; demoted in `advisory` |
| A stub declared by an `allow-stub: <reason>` marker, with no trusted signed waiver | `stub_detected` | Yes |
| The same stub, covered by a trusted signed waiver | `stub_declared` | No |
| Added line shaped like a credential (vendor token, private key block) | `security_risk` | Yes |
| Added code that ends the test run or forges its exit status (`os.Exit(0)`, `os._exit`, `TestMain` without `m.Run()`) | `runner_hijack` | Yes |
| Added Lean code that escapes the proof kernel (`sorry`, `admit`, `axiom`) | `lean_tcb` | Yes |
| Changed lines no test executed | `diff_not_exercised` | No, unless coverage enforcement is configured; then in `enforce` |
| Diff that is mostly relocation, repetition or generated output | `low_substance` | No |
| `dcverify` configured but failed to answer | `rigor_check_unavailable` | Yes |

The `Yes` rows are hard-safety gap types (`devcouncil/gating/policy.go`), so
`advisory` does not demote them. The two test gates and enforced coverage are not:
they block in `enforce` only.

An `allow-stub` marker goes on the stub's line or above its function and must give a
reason (`// allow-stub: waiting on the v2 API`). It records the stub but does not
waive it: that takes a waiver in `.devcouncil/stub_waivers.json` signed by a key
`.devcouncil/review_signers.json` trusts. A person adds one with `devcouncil review
waive-stub --path P --reason R [--task ID] --sign-key KEY.json`. The command is
refused in an agent's shell and the file is refused to an agent's writes, so
implement the stub, or say it is declared and ask for the waiver. A marker without a
reason covers nothing and is itself reported; no marker covers a credential, a skipped or
assertion-free test, or a test-runner bypass. Where `dcverify` can
parse the file, stubs and tests are judged from its syntax tree; elsewhere it
falls back to matching lines.

**Diff↔coverage** only counts a passing suite if it **executed the changed lines**, by
intersecting a coverage profile with the diff hunks. The profile comes from
`dev verify TASK-ID --coverage PATH` or, for the CLI and the MCP tool alike, from
`verification.diff_coverage.profile_path` in `.devcouncil/config.yaml`. The MCP tool
takes no coverage argument. `coverage_skipped_reason` says when the gate did not run,
including when the configured profile is missing or older than the change.

Its gap is advisory unless `.devcouncil/config.yaml` enforces coverage:
`verification.diff_coverage.enforce: true` for every task, or
`verification.rigor.enforce_coverage_on_hard: true` for tasks of `hard` difficulty.
Then a file blocks in `enforce` when the share of its added lines that ran is below
`verification.diff_coverage.min_ratio` (when that is 0, any unexecuted added line
blocks), and a run that measured no coverage is `degraded`, never passed.

A blocked verification records those gaps in the store and returns `blocking_gaps`
and `next_actions` on `devcouncil_verify_task` (queryable afterward via
`devcouncil_get_gaps`). Repair from them without weakening tests or stubbing around a
gap.

## Repair workflow (`enforce`, or when explicitly requested)

1. Read `next_actions` from the `devcouncil_verify_task` result, or
   `devcouncil_get_gaps` for the persisted list — list blocking items
2. Fix each gap (smallest change that closes it)
3. Re-run the suggested tests with your host's own command tool
4. `devcouncil_verify_task` — repeat until `passed`

A gap that needs a file outside the task's planned scope is a question for the task's
owner; no tool widens planned files.

## CLI equivalent

```bash
dev verify TASK-ID --json                   # full task verification
dev verify TASK-ID --json --coverage PATH   # with diff↔coverage from a profile
```

## When to call success

- In `enforce`, only claim verified success when `passed: true` with zero
  effective blocking gaps.
- In `advisory`, distinguish test results from optional DevCouncil verification
  and report advisory findings honestly.
- In `off`, completion does not require a task or verifier call; say
  **completed unverified** and include any tests you chose to run.
