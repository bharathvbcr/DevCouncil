# MCP task loop and verification contract

DevCouncil supplies an opt-in task loop over the Go host’s canonical MCP tools.
The agent drives checkout → implement → verify → repair → release. DevCouncil
supplies state and verification; it does not run the agent’s model loop.
[Documentation index](README.md)

## Prerequisites

- Native `devcouncil`, `dcstore` and `dcverify` binaries on the consumer’s PATH.
- A task in the project's task store (`.devcouncil/state.sqlite`, or the
  repo-local file named by `workbench.db`), created with `devcouncil task create`
  or synced in from a board: a workbench item with a `scope` of planned files and
  expected commands. `devcouncil doctor` shows what `devcouncil_next_task` will
  offer.
- Host MCP registration pointing at the intended project.
- An explicit choice of gate mode. Default `off` is not a verification pass.

Mapping a repository or installing the binaries does not create a task. The
Go host does not supply the retired `dev plan`, `dev go` or `dev e2e` commands.
See [integration setup](coding-cli-integration.md).

## Live tool surface

The authority is
[`backend/go_orchestrator/dc/toolspecs.go`](../backend/go_orchestrator/dc/toolspecs.go)
(`SharedToolSpecs()`), wired into
[`backend/go_orchestrator/devcouncil/registry.go`](../backend/go_orchestrator/devcouncil/registry.go):

<!-- BEGIN GENERATED: devcouncil-mcp-tools -->
The Go host advertises and dispatches **9** canonical `devcouncil_*` MCP tools (from `SharedToolSpecs()` in `backend/go_orchestrator/dc/toolspecs.go`):

| Tool | Purpose |
|---|---|
| `devcouncil_get_diff` | Return the working-tree (or staged) git diff, optionally scoped to a task's planned files or explicit paths. |
| `devcouncil_checkout_task` | Acquire a lease on a task and return its scope, lease token, and allowed next tools. |
| `devcouncil_renew_lease` | Extend an active lease before its TTL expires. |
| `devcouncil_release_task` | Release a held lease so another agent can check the task out. |
| `devcouncil_next_task` | Find the next ready, unheld task. Does not acquire a lease. |
| `devcouncil_verify_task` | Verify a leased task. Requires a valid lease_token. Verifies the task's diff against its scope and acceptance criteria and returns the verdict: status, blocking gaps, and typed next actions to repair them. The result shape is pinned by committed golden envelopes captured from the retired Python implementation. |
| `devcouncil_get_gaps` | Return verification gaps for a task from the latest persisted verification run. |
| `devcouncil_policy_check_write` | Ask whether a write to a path would be allowed under the current gate posture. Pass task_id to judge it against that task's planned scope; without one the answer stops at task.absent after the secret, restricted and outside-root rules. operation is create, modify (the default) or delete. |
| `devcouncil_policy_check_command` | Ask whether a shell command would be allowed under the current gate posture, including Windows cmd /C grammar and redirect write evaluation. Pass task_id to judge it against that task's planned scope; without one, hard safety, secret-path, and Windows cmd /C rules are still enforced. |
<!-- END GENERATED: devcouncil-mcp-tools -->

Use the tool’s advertised input schema. The host does not offer arbitrary
`read_file`, `write_file`, `run_command`, scope-update or rollback MCP tools.
Implement edits through the agent’s own tools. A policy-check result protects
only consumers that honor it; ordinary external writes are not intercepted.

When an MCP call errors or times out, the same tool answers from a shell:
`dev tool call <name> --args '<same JSON>'` runs it through the same registry and
prints the text the MCP client would have received. The lease lives in the task
store, so the loop can move between MCP and the shell at any step; keep one
`client_id`. Exit status 0 means the tool answered (for verify, read `passed`).
`dev doctor --mcp` times each server's handshake. See the
[CLI reference](cli-reference.md#mcp-fallback-tool).

```mermaid
stateDiagram-v2
    [*] --> Idle: Task created in store
    Idle --> Leased: devcouncil_checkout_task
    
    state Leased {
        [*] --> ScopedWork: Review planned files & diff
        ScopedWork --> PolicyCheck: devcouncil_policy_check_write
        PolicyCheck --> Editing: Tool edits in scope
        Editing --> RenewLease: Lease timeout approaching
        RenewLease --> Editing: devcouncil_renew_lease
        Editing --> ScopeDiff: devcouncil_get_diff
    }

    Leased --> Verification: devcouncil_verify_task
    
    state Verification {
        [*] --> ScopeGates: Check planned files & orphan diffs
        ScopeGates --> RigorGates: dcverify (stubs, secrets, coverage)
        RigorGates --> ExpectedCmds: Run test/build commands
        ExpectedCmds --> EvaluateMode: Check mode (off / advisory / enforce)
    }

    Verification --> Repairing: Gaps detected (enforce blocks)
    state Repairing {
        [*] --> FetchGaps: devcouncil_get_gaps
        FetchGaps --> ApplyNextActions: Execute typed next_actions
    }
    Repairing --> Leased: Apply fixes to diff

    Verification --> VerifiedClean: All gates pass (status: pass)
    VerifiedClean --> Released: devcouncil_release_task
    Released --> [*]
```

## Read the result, not just the verdict

CLI and MCP share Go verification orchestration. It checks work presence,
planned files, orphan diffs, dependency changes and expected commands. The
`dcverify` adapter adds stub and secret checks and optional diff–coverage
intersection. No model key is needed for these deterministic checks; an
operator-provided test command can still access the network.

| Field | Interpretation |
|---|---|
| `gate_mode`, `status`, `verification_skipped` | Whether the verdict represents enforcement, advisory handling or skipped verification |
| `rigor_applied` | Rigor gates actually applied |
| `rigor_skipped_reason` | Why rigor did not run; missing evidence is not a clean finding |
| `coverage_measured`, `coverage_skipped_reason` | Whether changed-line coverage was evaluated |
| `next_actions`, `advisory_actions` | Concrete gaps for the agent to address or review |
| finding `strength` | How the gate knows: `proven` (from the parsed diff), `observed` (from an execution artifact), `derived` (a text pattern, which can match something else). `secret_scan`, `stub_detection`, `runner_hijack`, and `lean_tcb` report `derived` or AST-backed levels while test-rigor gates report parsed structure. |
| `low_substance` gap | How much of the diff is new work rather than structure, relocation, repetition or generated output. Never blocking — a refactor measures low by construction. Absent means either substantive or too small to judge. |
| `runner_hijack` / `lean_tcb` / `unattested_test_run` / `oracle_tampering` | Hard-safety, non-demotable anti-reward-hacking gaps (blocking under `advisory` too): test-runner tampering or self-weakening, unvetted Lean 4 TCB axioms/`sorry`/external FFI, zero-case/skipped expected commands, or mid-run mutation of held-out test/oracle files. |
| gap `occurrences`, `resurfaces` | From `devcouncil_get_gaps`. `resurfaces > 0` means this gap was reported, went away, and came back — something reported it fixed and a later run disagreed. `recurrence_available: false` means the annotation is missing from every gap, not that nothing has recurred. |
| `allowed_next_tools` | Names the host actually serves; not a grant of permission to arbitrary tools |
| `llm_review_unproven` gap | An `llm_review` criterion with no recorded independent review of exactly this content, or one that cannot vouch for it (not signed by a trusted key, isolation probe not passed, fewer than two reviewers completed, rubric changed, a blocker open). The agent cannot clear it by itself: a review must be signed by a key kept outside the repository, and a change after the review needs a new one. See [independent reviews](cli-reference.md#independent-reviews-llm_review). |

The MCP verify tool has no coverage-profile input. Use the CLI when that gate
is required:

```bash
# Run inside the project; TASK-001 must already exist.
devcouncil verify TASK-001 --mode enforce --json
devcouncil verify TASK-001 --mode enforce --coverage /path/to/coverage-profile --json
```

If `dcverify` is missing, the result names the skipped rigor. If a configured
verifier fails, it produces a `rigor_check_unavailable` gap. A consumer requiring
complete rigor should reject missing/skipped evidence in addition to checking
the verdict. The result describes the supplied scope and commands; it is not a
certificate of complete functional correctness.

## Modes and isolation

`off` is the default and reports skipped verification. `advisory` preserves
findings with a different blocking policy; `enforce` blocks blocking gaps.
Use `devcouncil gate status --json` to inspect project configuration and the
result’s own mode to interpret a run. Do not infer mode from an old README or
from an agent’s claimed posture.

Expected commands execute through the local shell in the project root.
`--sandbox readonly` runs them with the repository read-only, through
`bwrap` on Linux or `sandbox-exec` on macOS, and is refused where that tool is
missing or blocked. There is no Docker or Nix isolation: a sandbox this host cannot
provide is refused with exit 2 rather than recorded. A task lease is also not a filesystem lock
against arbitrary editors. [Repository boundaries](SECURITY_BOUNDARIES.md)
provide the detailed implementation limits.

## Write policy versus verification

The write policy and verification answer the same question — which files may
this task change — and report it at different times. The posture decides how
firmly the policy answers:

| Setting | Values | Effect |
| --- | --- | --- |
| `harness.posture` | `dev` (default), `strict`, `yolo` | `dev` demotes soft scope rules (`scope.unplanned`, `scope.operation`, `task.absent`) to reports; `strict` blocks them; `yolo` also turns the hard rules off. Credential, restricted, outside-root and agent-config rules block under `dev` and `strict`. |
| `policy.file.mode` | `enforce`, `advisory`, `off` | Whether a soft file refusal blocks. |
| `policy.command.mode` | `enforce`, `advisory`, `off` | The same for shell commands. A hard command refusal is never demoted. |

These are safety flags. The repository's `.devcouncil/config.yaml` may only
tighten them — `harness.posture: strict` or `policy.file.mode: enforce` apply,
while `yolo`, `off`, `advisory`, or `policy.hard_rules.enabled: false` there is
refused with the file, line and key, and the write gate is not built from that
file. Loosen them from operator scope: the environment
(`MANVI_HARNESS_POSTURE`, `MANVI_POLICY_HARD_RULES_ENABLED`, …). See
[Repository boundaries](SECURITY_BOUNDARIES.md#repository-configuration-and-safety-flags).

Verification does not read these. It blocks any changed file that is not in the
task's planned files (`orphan_diff`, hard-safety) under `gates.mode: enforce`,
so a write the policy lets through can still be blocked afterwards. To make that
visible before the write, `devcouncil_policy_check_write` returns
`would_block_verification: true` whenever it allows a path the task does not
plan — lent by a planned file's directory or subsystem, or allowed only because
the posture demoted the scope refusal. Treat `allowed: true` with
`would_block_verification: true` as a path to plan, not a path to write.

DevCouncil's own state is not the agent's work. Verification and `get_diff`
leave out `.devcouncil/` (the task store, `config.yaml`, verification run logs)
and `.devmap/`; the write policy lists the same directories as restricted
(`policy.ToolStateDirs`), so an agent can neither write them nor be blamed for
them, and no gap asks it to "revert" the task store. When a command targets a
registered sibling worktree via `git -C <registered-worktree>` (verified
bidirectionally against the shared common Git directory in `policy/git_worktree.go`),
write evaluation scopes against that sibling worktree root while `--git-dir`,
`--work-tree`, `cd`, and unregistered `-C` paths remain refused.

## Repair and completion

The agent reads gaps, modifies the implementation and reruns verification.
The consuming harness must bound attempts, time and cost; this host is not an
autonomous repair scheduler. Preserve failing tests and evidence rather than
weakening expectations to reach a green verdict. Only claim checks that ran.
Release leases when the participating workflow is finished; preserve any
remaining gaps in the handoff.

Historical Python slash commands, advisor configuration, stop gates, executor
adapters and certification tables are not the current native contract.
[Project status](project-status.md) tracks that migration boundary.
