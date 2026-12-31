# CLI Command Reference

[Documentation index](README.md) · [Quickstart](quickstart.md)

Task verification defaults to `off`; for an existing task use explicit
`--mode enforce` when a strict verdict is required. Read skipped reasons and
coverage metadata. Installed `devmap COMMAND --help` and `devcouncil --help` are flag authorities.
The JSON analysis components do not expose conventional `--help`; their native
command parsers and [Rust guide](../rust/README.md) document those contracts.

This is the comprehensive reference for DevCouncil's native binaries: the Go host orchestrator (`devc` / `devcouncil` / `dev`) and the Rust analysis components (`devc-map` / `dc-map` / `devmap`, `devc-store` / `dc-store` / `dcstore`, `devc-verify` / `dc-verify` / `dcverify`, `devc-grep` / `dc-grep` / `dcgrep`).

**Platforms:** macOS, Linux, Windows.  
**Maturity:** Stable / Preview labels live in [project-status.md](project-status.md).

## Interactive command output

Finite `devmap` commands and the Go host's installation, component, skills,
integration, verification, and gate commands share an immediate loader, an
80 ms animation cadence, and a completion summary. Labels describe the current
operation; an orbit means work is active, not a fabricated percentage or ETA.
DevMap build retains its measured five-stage trail and file counters.

- `--progress auto` is the default: animate interactive stderr, with decorated
  result details only when stdout is also a terminal.
- `--progress always` also emits plain activity lines in redirected logs. With
  `--json`, progress stays on stderr and stdout remains a single JSON document.
- `--progress never` suppresses decoration and activity, retaining diagnostics.
- `NO_COLOR=1` removes color. `TERM=dumb` uses plain output. Non-UTF-8 locales
  use ASCII. Windows uses the plain fallback; cross-compilation is not native
  terminal qualification.
- `devcouncil map`, `graph`, and `ast` forward presentation flags to DevMap.
  MCP, hook payloads, raw GraphML, and generated configuration retain their
  protocol format. The JSON-only components never animate.

Optional output has bounded queues and shutdown waits. A full or disconnected
stderr must not block an independent primary result stream. Primary stdout
retains normal backpressure. Errors writing a result fail the command; the
five JSON components (`dcstore`, `dcverify`, `dcjsoncheck`, `dcgrep`, `dcredact`) share `dc_proc::cli` and return exit 1 for transport failure without a panic.

`devcouncil install devmap --dry-run --json` emits the planned command receipt
without executing it. `devmap repair --fts --pending --page-size --json`
returns one combined receipt; `--schema` remains exclusive. Raw GraphML
(`devmap export --out -`) cannot also request `--json`.

See [CLI presentation audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/CLI_PRESENTATION_AUDIT.md) for reproductions,
verification commands, measured coverage, and platform limits.

---

## 1. Go Host Orchestrator (`devc` / `devcouncil` / `dev`)

The same binary is installed as `devcouncil`, `devc`, and `dev`.

```bash
Usage:
  devcouncil mcp                                       # Run the MCP stdio server
  devcouncil install [names…] [--list] [--json] [--prefix DIR] [--src DIR] [--dry-run]
  devcouncil uninstall [names…] [--yes] [--prefix DIR]
  devcouncil disable NAME [--prefix DIR]
  devcouncil enable NAME [--prefix DIR]
  devcouncil gate status [--json] [--project-root DIR]
  devcouncil gate set --mode off|advisory|enforce
  devcouncil integrate HOST [options]                  # Configure coding agent integrations
  devcouncil integrate uninstall --target hooks        # Uninstall integration hooks
  devcouncil skills list                               # List embedded agent skills
  devcouncil skills scaffold [options]                 # Distribute skills into project
  devcouncil task create|status|show …                 # Create, move and show tasks (workbench items)
  devcouncil doctor [--json] [--mcp]                   # Which store next_task reads; --mcp times each MCP server's handshake
  devcouncil logs [--path] [--tail N] [--hook] [--json] # Durable log of the mcp and hook modes; see [LOGS-devcouncil.md](LOGS-devcouncil.md)
  devcouncil tool list|call NAME [--args JSON|-]       # The devcouncil_* MCP tools from a shell (MCP fallback)
  devcouncil verify TASK_ID [options]                  # Deterministically verify a task diff
  devcouncil grep PATTERN [--json] [--path DIR] [--max N] [--ignore-case]
  devcouncil search QUERY [--type symbol|structural|literal|regex] [--path DIR] [--max N] [--json]
  devcouncil spec init|validate|export-tasks [args…]   # 7-layer specification hierarchy & task export
  devcouncil workflow run|status|resume [args…]        # Declarative DAG workflow execution engine
  devcouncil map [devmap args…]                        # Exec `devmap` (bare: build --manifest)
  devcouncil devmap|graph …                            # Aliases of map
  devcouncil ast …                                     # Exec `devmap ast`
```

<!-- BEGIN GENERATED: devcouncil-commands -->
Live `devcouncil` / `devc` / `dev` subcommand dispatch table (29 subcommands from `backend/go_orchestrator/cmd/devcouncil/main.go`):

| Subcommand | Dispatch Target |
|---|---|
| `devcouncil mcp` | `runMCP` |
| `devcouncil mcp-server` | `runMCP` |
| `devcouncil integrate` | `runIntegrate` |
| `devcouncil integrations` | `runIntegrate` |
| `devcouncil skills` | `runSkills` |
| `devcouncil verify` | `runVerify` |
| `devcouncil pr-gate` | `runPRGate` |
| `devcouncil tool` | `runTool` |
| `devcouncil grep` | `runGrep` |
| `devcouncil search` | `runSearch` |
| `devcouncil install` | `components.RunInstall` |
| `devcouncil uninstall` | `components.RunUninstall` |
| `devcouncil disable` | `runDisable` |
| `devcouncil enable` | `runEnable` |
| `devcouncil gate` | `runGate` |
| `devcouncil task` | `runTask` |
| `devcouncil review` | `runReview` |
| `devcouncil doctor` | `runDoctor` |
| `devcouncil hook` | `runHook` |
| `devcouncil logs` | `runLogs` |
| `devcouncil spec` | `runSpec` |
| `devcouncil workflow` | `runWorkflow` |
| `devcouncil map` | `func(args []string) int { return runDevmap(mapArgs(args)) }` |
| `devcouncil devmap` | `func(args []string) int { return runDevmap(mapArgs(args)) }` |
| `devcouncil graph` | `func(args []string) int { return runDevmap(mapArgs(args)) }` |
| `devcouncil ast` | `func(args []string) int { return runDevmap(astArgs(args)) }` |
| `devcouncil gusset-check` | `func([]string) int { return runGussetCheck() }` |
| `devcouncil version` | `runVersion` |
| `devcouncil help` | `runHelp` |
<!-- END GENERATED: devcouncil-commands -->

`devcouncil install` is the installer. First time (no host binary yet),
`scripts/install.sh` builds the host into a temporary directory and runs it
with the same arguments; standalone DevMap without Go is a cargo install:

```bash
bash scripts/install.sh --only=devmap
bash scripts/install.sh --help          # devcouncil install --help
cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag vX.Y.Z --locked devmap-cli  # vX.Y.Z: a release tag
```

There is no `uv` / Python install path.

### Tasks

A task is a workbench item in the repository's task store. These commands wrap
`dcstore work` and refuse what the store refuses.

```bash
devcouncil task create --id ID --title TITLE [--description TEXT] [--status S] [--priority 1-3] \
                       [--scope-json JSON | --scope-file PATH] [--project-root DIR]
devcouncil task status ID --to backlog|ready|in_progress|review|done
devcouncil task show ID [--json]
devcouncil doctor [--json] [--mcp] [--project-root DIR]
```

The task board has five statuses. `inbox`, the name the Backlog column had before the two were merged, is still accepted wherever a status is read and means `backlog`; no task is stored or shown as `inbox`.

- `--scope-json` / `--scope-file` is the item's `scope`: `planned_files` (paths or
  `{path, allowed_change, reason}` with `allowed_change` one of `create`, `modify`,
  `delete`, `read_only`), `forbidden_changes`, `allowed_commands`, `expected_tests`,
  `requirement_ids`, `acceptance_criterion_ids`, `difficulty`. An invalid scope is
  refused with code `invalid_scope`. Planned paths are repository-relative: no
  absolute path, no `..`, no backslash; each list holds at most 1024 entries.
- Checkout sets the task `in_progress`; a verify that passes sets it `review`; a
  person moves it to `done`.
- `blocked` is not a status. A task is blocked while it has a blocking gap.
  Under `enforce`, `devcouncil_next_task` leaves it out; under `advisory` and
  `off` it comes after every unblocked task with `ready_to_checkout: false` and a
  `blocking_gap_count`. An explicit checkout still works.
- `doctor` prints which database `next_task` reads (the `workbench.db` config key,
  default `.devcouncil/state.sqlite`, always inside `.devcouncil/`), the gate mode,
  and how many ready items the store holds: all of them, and how many `next_task`
  offers under that mode. It exits 1 when the store cannot be read.
- `doctor --mcp` also starts `devcouncil mcp` (this executable) and `devmap mcp`,
  runs `initialize` and `tools/list` under a 30 s bound per server, and reports
  the time each phase took, the tool count, and any tool this host's server
  advertises that this binary does not serve (or the reverse) — a sign the
  server on that path is another build. A server that could not be started is
  `not_run`, never `ok`; either one exits 1.

### Host MCP Server

```bash
devcouncil mcp
# or: devcouncil mcp-server
```

Runs the Model Context Protocol (MCP) stdio server. What `integrate` installs into Cursor/Claude. Arbitrary filesystem/patch/shell tools are not exposed by this host. Its verification gateway does invoke `dcverify` for rigor; see [the task loop contract](hero-loop.md).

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

### MCP fallback (`tool`)

```bash
devcouncil tool list [--json]
devcouncil tool call NAME [--args JSON|-] [--project-root DIR]
devcouncil tool call devcouncil_checkout_task --args '{"task_id":"T-1","client_id":"me"}'
```

For when a `devcouncil_*` MCP call errors or times out. `tool call` builds the
registry `devcouncil mcp` builds and calls the named tool once, in this process:
the same argument checks (an undeclared argument is refused), the same per-tool
time budget (`DEVCOUNCIL_MCP_CALL_TIMEOUT_MS` overrides both), and stdout is
byte-for-byte the text an MCP client receives — one renderer serves both. The
write gate is built only for `devcouncil_policy_check_write` and
`devcouncil_policy_check_command`. `--args -` reads
the object from stdin (at most 4 MiB, the server's frame cap). `tool list --json`
is the server's `tools/list` result.

Leases live in the task store, not in a server process, so a lease taken over MCP
is renewed, verified and released from the shell and the other way round. Use the
same `client_id` on both: a checkout by the holding client hands its lease back.

Exit status: `0` the tool answered ok (for `devcouncil_verify_task` that means a
verdict came back: read `passed`; `dev verify` instead exits 1 on a failing
verdict); `1` it refused (`ok: false`, e.g.
`lease_conflict`, `not_found`); `2` the call was malformed (unknown tool,
bad JSON, an undeclared or missing argument); `3` it could not run here
(`not_initialized`, `store_error`, `policy_error`, `verify_error`,
`git_repo_undetermined`, a timeout). Every call prints one stderr line saying it
was answered from the shell, so a fallback is visible in the transcript.

The policy allowlist admits `dev tool list` and the read-only tools (next_task,
get_diff, get_gaps, policy_check_write) without a lease, and renew_lease,
release_task and verify_task to a lease holder; never `dev tool call *`.
`devcouncil_checkout_task` is in neither list: a harness that enforces the gate
(Manvi) offers its own checkout, which takes no `force` and no caller-chosen
client id, and the shell spelling would carry both. Where no gate runs (an
interactive host; DevCouncil's hooks are retired) the shell checkout works.

This fixes transport failures only. The CLI shares the registry, the store and
the project-root resolution with the server, so a missing store or a wrong root
fails the same way on both.

### Agent Host Integrations

```bash
devcouncil integrate HOST [--apply|--check|--dry-run] [--project-root DIR]
```

`Hosts` lists `cursor`, `claude`, `codex`, `opencode`, `warp` and
`antigravity`, matching DevMap's accepted names. Outputs differ by host. Go
Codex integration delegates to `devmap integrate codex` and writes
`[mcp_servers.devcouncil]` into the project `.codex/config.toml` without
rewriting other bytes; the Rust integrator also installs DevMap's Codex MCP
registration. Other adapters merge their owned entries
into host documents. See the [integration matrix](coding-cli-integration.md)
for the separate Go/Rust surfaces, hooks and user-level changes. Legacy
`gemini` and `aider` targets are refused by these adapters.

- `--apply`: Write configuration files to the target repository.
- `--check`: Read-only verification that integration files match expected content.
- `--dry-run`: Print planned actions without modifying files.
- `--write-gate`: **Removed.** It named a pre-tool-use gate that only DevCouncil's retired lifecycle hooks installed; nothing enforced it. Passing it exits 2 with that explanation rather than "unknown flag". `execution.hook_gate.mode` and its `contain` mode are gone for the same reason, along with `gate set --hook`. A copy left in an existing `config.yaml` is rejected at load time with a removal hint. Use `gates.mode` for verification and the `devcouncil_*` MCP policy tools for write scope.
- `--project-root DIR`: Specify target project directory (defaults to `$DEVCOUNCIL_PROJECT_ROOT` or `pwd`).

```bash
# Working adapters today:
devcouncil integrate cursor --apply
devcouncil integrate claude --apply
devcouncil integrate claude --check

# Removes only recognized legacy registrations, with backups. Other tools are preserved.
devcouncil integrate uninstall --target hooks --apply
```

### Retired hook compatibility and cleanup

```bash
dev hook status --project-root /path/to/project --client claude
dev hook disable --project-root /path/to/project --client claude --dry-run
dev disable hooks --project-root /path/to/project --client claude
```

Legacy `dev hook EVENT` calls are silent no-ops: no stdin reads, policy decisions,
project access, index builds, or child processes. This also covers cached commands
and unknown future event arguments. This behavior does not claim verification ran.

`status` and `integrate uninstall --target hooks --check` are read-only and exit 1
when registrations remain or inspection fails. Read the receipt to distinguish
those states. `--dry-run` returns a preview without creating backups or locks;
`disable` applies cleanup. Conflicting modes are refused. The `--client` filter
accepts Claude, Cursor, Codex, Gemini, Grok, OpenCode, or `all` (the default).
Use a home directory as the explicit root to inspect user settings separately.

Cleanup scans eight known paths in the selected root. It preserves unrelated
hooks, numbers, permissions, MCP registrations and OpenCode plugins. All files are
validated before applying changes; malformed, oversized, duplicate-key, symlinked
or nonregular files cause a refusal. Apply records exact backups in the receipt.
Independent cleanup writers serialize with a lock; intervening edits are checked
before each replacement. A stale lock is an error and is never stolen automatically.

Compound/custom hook commands whose ownership cannot be proven are preserved.
Plugin caches and Git map-refresh hooks are outside this lifecycle cleanup scope.
Reload the host session to discard cached registrations. `dev hook enable` reports
that lifecycle hooks are retired. DevMap's separate hooks remain available for
index maintenance. See [the migration audit](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive/hook-migration-audit.md) for test
coverage and remaining platform limits.

### Agent Skills Distribution

```bash
devcouncil skills list
devcouncil skills scaffold [--skill NAME] [--project-root DIR] [--dry-run] [--check]
```

- `devcouncil skills list`: List packaged domain and code intelligence skills embedded in the binary.
- `devcouncil skills scaffold`: Install skills into `.agents/skills`, `.claude/skills`, and `.cursor/skills`.
- `--skill NAME`: Scaffold an individual skill (e.g. `--skill core-engineering` or `--skill devmap`).
- `--check`: Verify existing skill files match current versions without modifying them.

### Task Verification

```bash
devcouncil verify TASK_ID [--json] [--mode off|advisory|enforce] [--sandbox local|readonly] [--coverage PATH] [--project-root DIR]
                  [--evidence-contract PATH --evidence-bundle PATH --evidence-artifacts-root DIR
                   --expected-contract-sha256 HEX --expected-capability-sha256 HEX
                   --expected-run-id ID --expected-session-id ID --expected-epoch N]
```

Verifies the working-tree diff for `TASK_ID` through Go `verify.Run()`: no-work, planned-file scope, orphan diffs, dependency-risk, and expected-test / allowed-command execution. It also spawns **`dcverify`** for the rigor gates — stub detection (`stub_detected`), secret scanning (`security_risk`), and diff↔coverage (`diff_not_exercised`).
- `--coverage`: Path to a coverage profile (Go `-coverprofile` output, or LCOV) for the same change. Without it the diff↔coverage gate does not run and `coverage_skipped_reason` says `coverage profile not supplied`; the stub and secret gates run either way. A path that names no file is an error, not an unmeasured run.
- **Coverage settings** (`.devcouncil/config.yaml`). They apply to `devcouncil verify` and to MCP `devcouncil_verify_task`, which has no coverage argument of its own:
  - `verification.diff_coverage.profile_path`: a repository-relative profile to use when `--coverage` is not given. If it is missing, a symlink, or older than a changed file, coverage is not measured and `coverage_skipped_reason` says why.
  - `verification.diff_coverage.enforce: true` makes `diff_not_exercised` gaps blocking for every task; `verification.rigor.enforce_coverage_on_hard: true` does so for tasks of `hard` difficulty. Without either, the gap is advisory. An enforced gap blocks only in gate mode `enforce`: it is not a hard-safety type, so `advisory` demotes it.
  - `verification.diff_coverage.min_ratio` (0.0 to 1.0): the share of a file's added lines that must have run when coverage is enforced. At 0, any added line that did not run blocks.
  - `verification.diff_coverage.measure: false` turns the measurement off. When coverage is enforced and was not measured, for this or any other reason, the run is `degraded`, not passed.
- `rigor_applied` / `rigor_skipped_reason`: Exactly one is populated. `rigor_applied` names the gates that ran (`secret_scan`, `stub_detection`, `substance`, `runner_hijack`, `lean_tcb`; `assert_free_test` and `skipped_test` only when at least one changed file was parsed, since they exist only on that path; and `diff_coverage` when a profile was given). Stub detection parses Rust, Go, Python, TypeScript/JavaScript, Java and C# changed files from the working tree (falling back to a line match, labelled `derived`, elsewhere); an `allow-stub: <reason>` comment on or above a stub declares it, which does not waive it: the stub stays a blocking `stub_detected` gap in every active mode, carrying the reason, unless a trusted signed waiver covers it (`devcouncil review waive-stub`, below), and then it is a non-blocking `stub_declared` gap. A marker without a reason covers nothing. Added tests with no assertion or an unconditional skip are `assert_free_test` / `skipped_test` gaps: they block in `enforce` and are demoted in `advisory`, because they are not hard-safety types. This applies to Rust, Go, Python, TypeScript/JavaScript, Java and C#. Anti-reward-hacking hard-safety checks add non-demotable `runner_hijack`, `lean_tcb` (optional Lean kernel verification controlled by `DC_VERIFY_LEAN_KERNEL` / `DC_LEAN_KERNEL_TIMEOUT_MS`), `unattested_test_run`, and `oracle_tampering` gaps. When `dcverify` is not installed, `rigor_applied` is empty and `rigor_skipped_reason` names what to install. If `dcverify` **is** installed and fails, that is a blocking `rigor_check_unavailable` gap rather than a skip — a credential scan that could not run must not read like one that ran and found nothing.
- `dcverify` is discovered on `PATH`, excluding any candidate inside the repository under analysis (`proc.LookPathOutside`); `MANVI_VERIFY_BINARY` overrides discovery. It remains a separately installed component (`devcouncil install --only=dcverify`).
- `--mode`: `off` (default when unset) skips quality verification and reports `status: "skipped"`, `passed: false`, and `verification_skipped: true`; `advisory` still blocks hard-safety gaps; `enforce` blocks every `Blocking` gap. Hard-safety write policy is unchanged.
- `--json`: Output machine-readable verification results and typed `next_actions` for agent self-repair. Skipped tasks increment `completed_without_verification`, not `verified_tasks`. Completion and verification remain separate outcomes.
- `not_run`: A verify that judged nothing says so. An id this store does not hold (a Waylode / GitPulse board card id is not a task here), a missing store, or a store read error ends with exit 1, `ok: false`, `processed_tasks: 0` and a top-level `not_run` object, `{"reason": "task_not_found" | "store_unavailable" | "store_error", "task_id": ...}`; `error` keeps its text. Nothing is written to the store, and none of `verified_tasks`, `blocked_tasks`, `degraded_tasks` or `completed_without_verification` counts it. `not_run` is absent on any run that judged a task. When a multi-task run judges some tasks and then cannot read a later one, the earned verdicts stay in `tasks[]` and the unread task is its own entry with `status: "not_run"` and a `not_run` object; the run is `ok: false`. Report a not-run as not run, never as passed. Human mode prints one stderr line, `verify: NOT RUN (<reason>): ...`, with control characters escaped.
- Acceptance criteria: each criterion the task claims is dispatched on its requirement's `verification_method` (`devcouncil/verify/criteria.go`). `unit_test`, `integration_test` and `static_check` are discharged when the task's verification commands all ran and passed, and are then also reported as a non-blocking `coarse_acceptance_proof`; otherwise they are `acceptance_criteria_unproven`. `manual` has no executor and is a hard-safety `unsupported_verification_method` gap (blocking when `required`, in advisory mode too). `llm_review` is discharged only by a recorded independent review of exactly the content under verification (see [Independent reviews](#independent-reviews-llm_review)); with none, or with one that cannot vouch for this content, it is a blocking `llm_review_unproven` gap whose evidence says why, and a discharging review's open major or contested findings are reported as a non-blocking `llm_review_findings` gap. Passing commands never discharge it. A criterion no linked requirement defines, or requirements the store could not return, also block.
- Evidence bundle (opt-in): the eight `--evidence-*` / `--expected-*` flags go together, and a partial set is refused with exit 2. `dcverify evidence-check` ([protocol](../rust/dc-evidence/PROTOCOL.md)) checks the bundle against the contract and the expected values, and each claimed `unit_test`, `integration_test` and `static_check` criterion is then judged on the contract criterion with the same id. The bundle is a further requirement, never a substitute for the commands. A criterion is proved only when the verification commands would have discharged it without the bundle (they all ran and passed, and for `unit_test` and `integration_test` one of them is a recognized test runner) and that contract criterion and the bundle as a whole are both `passed`. A criterion the contract does not define, a `failed` or `incomplete` verdict, a bundle that could not be checked, or a missing `dcverify` leaves it `acceptance_criteria_unproven`, and passing commands do not make up for it; nor does a passing bundle make up for a task with no commands or with only commands such as `true`. The verification commands still run and still block when they fail. A bundle supplied for a task that claims no such criterion proves nothing and the run is `degraded`, with a reason saying so. A flag's value may not begin with `-`. `verification_mode` is `evidence` when the bundle proved every automated criterion, and `coarse` otherwise. Without these flags nothing changes. Paths are read from the current directory, and a path with a `..` component or through a symlink is refused. The bundle is not tied to the working tree or to the requirement's text: the expected values must come from whoever admitted the contract, not from the agent whose work is being verified.
- `--sandbox`: `local` (the default) runs verification commands on the host (`/bin/sh -c` in the project root). `readonly` runs them on the host with the repository read-only and a writable scratch `TMPDIR`, through `bwrap` on Linux or `/usr/bin/sandbox-exec` on macOS; `bwrap-ro` and `seatbelt-ro` name one of the two. It protects the repository from the commands; it is not a container and does not hide host files or the network. It fails closed: when the tool is missing, or the host blocks the namespaces `bwrap` needs, the value is refused with exit 2. The report's `sandbox` field names what the commands ran in: `local`, `bwrap-ro` or `seatbelt-ro`. Docker and Nix isolation are not implemented, so `docker`, `nix` and any other value are refused with exit 2. Every refusal comes before a store is opened or a command runs (TASK-P7-2). MCP `devcouncil_verify_task` always runs with sandbox `local`: it takes no sandbox argument and refuses one with `code: invalid_argument`.

### Pull request gate (`pr-gate`)

`devcouncil pr-gate` judges a commit range. Exit 0 is a pass, 1 a blocking finding, 2 a check that could not run (`degraded`). `notices` in the report never change the outcome.

- **A changed file that cannot be read** at the merge base degrades its preview, and changed lines that cannot be read degrade breaking-check. What was found is still reported. `route_scan_incomplete` means that a changed file, or a handler with clients of a route that the change touches, was not searched to the end. When the change touches a handler's file, any other indexed file that was not searched gives this code as well, because it may hold an unchanged client that reads a key the handler no longer returns. For an unchanged file past the limit on files or bytes, the calls that the index holds are used.
- **Response fields** are compared for every route whose handler file or client file changed. A field that a client starts to read blocks when the handler writes out what it returns and does not mention the field. If the field was already missing and another client stops reading it in the same change but still calls the route, the check cannot tell whether that client moved, and gives no verdict. It also blocks when a changed client goes on reading a field that the handler wrote out before the change. A field that was already missing before the change never makes breaking-check block. The diff-check and shape-check steps of the gate do not compare with the state before the change, and still report such a field. A field that an unchanged client reads and that a changed handler seems to have lost gives no verdict, with the code `route_shape_unproven`: both sides are read by pattern, so the check cannot prove that the field is gone. A handler has lost a field when it no longer names it, or when it wrote the field out in a `return` and now writes out all that it returns without it. When a changed file gives the route to another handler, the new handler is compared with the earlier one in the same way. The earlier one is looked up in the file that the import names and in those that it passes the name on from (`export .. from`, or an import in a Python package), in the class of an object that the file makes (`const users = new Users()`), and for Go in the package of the file or in one that its `go.mod` names. If it cannot be found there, any field that a client reads and the new one does not return is reported with this code. Some such changes are not noticed: a handler inside a wrapper call that becomes another one in the same wrapper, one inline function that replaces another, a method of the same name on another local object whose class the file does not write out, and a handler that only a re-export file points elsewhere. A field that it still names in any other case, or that a function it calls removed, is not noticed. `devmap breaking-check` names the route and the field. Files over 1 MiB are not in the index and are left out of this comparison without a message.
- **Another base commit.** When diff-check compared against a commit other than the merge base, the gate degrades with `diff_check_base_mismatch` and keeps the findings.
- **Merge results** withhold secret-spelled paths.

### Independent reviews (`llm_review`)

```bash
devcouncil review subject [--json] [--project-root DIR]
devcouncil review record --file RECORD.json [--json] [--project-root DIR]
devcouncil review list --task ID [--criterion AC] [--json] [--project-root DIR]
```

Exit codes for `review` and `task`: 0 done, 1 the command could not do it, 2 a usage error or a refused project root.

An `llm_review` acceptance criterion is proved the way the Elephant-Goldfish Model proves a design: reviewers in fresh contexts that never saw the author's deliberation, judging against a written standard. DevCouncil does not run reviewers (that is the harness's job, for example Manvi); it records what a harness reports and decides whether that report vouches for the content being verified.

- `subject` names the working tree's content: `tree-sha256:<digest>`, a SHA-256 over every file verify would judge — its path, kind, executable bit and the SHA-256 of its bytes as they are on disk (a symlink's target text, a submodule's commit). Which files is git's answer: tracked, untracked and deleted, minus ignored files and tool state (`.devcouncil/`, `.devmap/`), read through a scratch index built from `HEAD`'s tree with `core.ignorecase` off — so the person's index (assume-unchanged, skip-worktree, staged state) plays no part and a case-only rename is a different set. What each file holds is read from disk, not from what `git add` would store, so line-ending conversion, `ident`, `working-tree-encoding`, `core.fileMode` and `core.symlinks` cannot make different bytes look the same. When the exclude files outside the tree carry rules — `.git/info/exclude` and the excludes file git actually uses (`core.excludesFile` from any scope, includes followed, or the XDG default) — a digest of them is appended (`tree-sha256:<digest>-x<rules>`); the same content can therefore have different subjects on machines with different global excludes, and a review is recorded and verified on one machine. The same content has the same subject committed or not and in any clone (`devcouncil/verify/subject.go`). It is refused, never guessed, when part of the content is beyond it: a nested repository or gitlink `HEAD` does not have (a planted `.git` file is one); a submodule with changes of its own (tracked or untracked, whether or not `.gitmodules` names it); a gitlink directory populated without its own repository, or whose repository's working tree is elsewhere; a tracked symlink whose target lies outside the repository, inside `.git`, in tool state, or on an ignored path; an ignored `.gitignore` (any letter case, including one staged only in the person's index) in a directory that is not itself ignored; or a sparse checkout. Verify names the content again after its commands run and matches no review if it changed. Naming the tree reads every file (about 1 s on this repository), and only a task claiming an `llm_review` criterion pays it.
- `keygen` makes an ed25519 signing key: `devcouncil review keygen --key-id ID --out KEY.json` writes the private key `0600` (keep it outside the repository) and prints the line to add to `.devcouncil/review_signers.json`, the trusted-signers file. That file is under `.devcouncil/`, which the write gate refuses to let an agent modify, so the set of trusted signers is not the agent's to change.
- `record` stores one review (`dc.ReviewRecord`, schema 2, `dc/review.go`): `task_id`, `acceptance_criterion_id`, `subject_hash`, `criterion_sha256` (`dc.CriterionDigest`: the criterion's id, method and description, so a criterion re-planned after its review is not discharged by it), `harness`, `rubric` (`path` in the repository and the `sha256` of its bytes), `isolation.probe` (`passed` / `failed` / `not_run`), `reviewers` (distinct ids, each `completed` / `failed` / `cancelled`), `findings` (`blocker` / `major` / `nit`, each `open` / `fixed` / `contested`; contested needs a `note`), `verdict` (`passed` / `failed`; `passed` is refused when any `blocker` finding is `open`), and `key_id` + `signature` (an ed25519 signature over the rest). `--sign-key KEY.json` signs an unsigned record; without it the record must already carry the harness's signature. Unknown fields, enum near-misses, a contested finding without a note, and a missing or malformed signature are refused before anything is stored. The receipt says whether the record's subject is the working tree now (`matches_working_tree`).
- `list` shows a task's reviews, newest first; a row whose stored bytes no longer decode is shown with its error, never skipped.
- **When a review discharges a criterion:** verify computes the subject and uses the newest review of that criterion whose `subject_hash` equals it. It discharges only if the review's `signature` checks against a key in `.devcouncil/review_signers.json`, the explicit `verdict` is `passed`, the criterion is the one reviewed (`criterion_sha256`), the isolation probe `passed`, at least two reviewers `completed`, the rubric at `rubric.path` resolves inside the repository and hashes to `rubric.sha256`, and no `blocker` finding is `open`. Any other outcome — no review, an unsigned or untrusted-key or tampered review, a `failed` verdict, only reviews of other content (named in the evidence), an unreadable newest match, no signers configured, or a store/subject error — is a `llm_review_unproven` gap, blocking when the criterion is required. With no trusted signers it fails closed: nothing discharges.
- **Who may record — the signature is the boundary.** The harness that ran the reviewers holds the signing key, outside the repository, and signs the record (in process via `dc.ReviewRecord.Sign` then `store.Client.ReviewAppend`, or a person runs `devcouncil review record --sign-key`). verify trusts only a record signed by a key in `.devcouncil/review_signers.json`, which the agent cannot write. An agent cannot forge a review it cannot sign, however it reaches the writer — so the boundary does not depend on filtering shell commands. The hard policy rule `command.harness_only` still refuses `devcouncil review record` / `dcstore review-append` / `dcstore serve` in an agent's shell as a tripwire, matching the binary in command position past wrappers and reading quoted command lines handed to a shell or interpreter; but because a broad `allowed_commands` lets an agent reach those binaries many ways (a renamed copy, `go run`, a command on stdin), that rule is defence in depth, not the control. A criterion id defined differently by two linked requirements blocks as ambiguous rather than being dispatched on either definition.
- Reviews are stored append-only in dc-store's `reviews` table (dc-store schema 12).

### Signed stub waivers

```bash
devcouncil review waive-stub --path P --reason R [--task ID] --sign-key KEY.json [--json] [--project-root DIR]
```

An `allow-stub: <reason>` comment declares a stub, and the agent under verification can write that comment. The stub therefore keeps blocking until a person signs a waiver for it.

- **The command** signs one waiver with the same key file as `review record --sign-key` (make one with `review keygen`) and adds it to `.devcouncil/stub_waivers.json`. The key's public half must already be in `.devcouncil/review_signers.json`; a waiver by any other key is refused and not recorded, because verify would not honour it. Repeating a waiver the file already holds changes nothing.
- `--path` is the stub's file, relative to the repository root. `--reason` is the reason its `allow-stub` comment gives; use the full text, because a waiver matches every stub in the file whose finding contains it. The recorded reason leaves out comment punctuation at either end, such as a closing `)` or `/`, because findings leave it out too. The command says when the file has no such comment (`marker_found` in `--json`).
- `--task` limits the waiver to one task. Without it the waiver covers every task. `devcouncil pr-gate` judges a change as task `PR`, so a waiver for another task does not apply there.
- **The file** is `{"waivers": [{"task_id", "path", "reason", "key_id", "signature"}]}`, with `task_id` left out when the waiver covers every task. The signature is ed25519 over the entry's other fields, so an edited entry no longer matches. A file that does not parse waives nothing. To withdraw a waiver, delete its entry.
- **Who may run it:** a person. The policy rule `command.harness_only` refuses it in an agent's shell, as it does `review record`, and the write gate refuses an agent's writes to `.devcouncil/`. As with reviews, the control is the signature: the private key stays outside the repository.

### Threat model

The actor is the AI agent whose work is under verification. It can write repository files (the change being reviewed) and run shell commands under its task's `allowed_commands`; its writes to `.devcouncil/` are refused by a hard gate rule. The protected asset is the `reviews` table that verify reads to discharge an `llm_review` criterion. The control is an ed25519 signature: the private key lives outside the repository where the agent's gate refuses to read it, the trusted public keys live in agent-unwritable `.devcouncil/`, and the signature covers the whole record (subject, criterion digest, rubric hash, reviewers, findings). A shared secret (HMAC) was rejected because the verifier runs where the agent can reach, so the secret would be readable; a shell allowlist was rejected because it is a denylist over spellings and cannot be complete.

### DevMap Shorthands

```bash
dev map [args...]      # Runs `devmap`. Bare invocation runs: devmap build --manifest
dev graph [args...]    # Alias for `dev map`
dev ast [args...]      # Execs `devmap ast`
```

### Unified Code Search (`search` and `grep`)

```bash
devcouncil search QUERY [--type symbol|structural|literal|regex] [--path DIR] [--max N] [--json] [--project-root DIR]
devcouncil grep PATTERN [--json] [--path DIR] [--max N] [--ignore-case] [--project-root DIR]
```

- `devcouncil search`: Routes queries across `devmap` and `dcgrep` into a unified `UnifiedSearchResult` envelope (`matches`, `routing_type`, `engine_used`, `total`, `shown`, `truncated`, plus `stale`, `degraded` and `note` when `devmap search` qualifies a symbol answer; text mode prints `note` and `degraded` lines to stderr). When `--type` is omitted, identifier-shaped queries (`^[A-Za-z_][A-Za-z0-9_]*$`) try `devmap search` first and fall back to `dcgrep` literal search when no symbol matches; queries containing regex metacharacters route to `dcgrep` regex search; `--type structural` (or `ast`) routes to `devmap ast`.
- `devcouncil grep`: Direct `dcgrep` client search (missing binary exits 1 with an explicit error, never an empty match list).

### Specification Hierarchy (`spec`)

```bash
devcouncil spec init <feature-name> [--project-root DIR]
devcouncil spec validate <feature-name|feature-dir> [--strict] [--json] [--project-root DIR]
devcouncil spec validate --all [--strict] [--json] [--project-root DIR]
devcouncil spec export-tasks <feature-name|feature-dir> [--target-status STATUS] [--dry-run] [--json] [--project-root DIR]
```

- `init`: Scaffolds a 7-layer specification directory under `specs/###-<feature-name>/` (`spec.md`, `plan.md`, `research.md`, `data-model.md`, `contracts/`, `tasks.md`, and root `constitution.md` reference).
- `validate`: Statically validates the specification against schema and constitutional rules (`[NEEDS CLARIFICATION]` markers, user stories, tasks, success metrics, and unedited `spec init` placeholder text). `--strict` makes the strict-mode rules blocking: missing or incomplete acceptance scenarios, a missing `tasks.md`, and `scaffold_placeholder` (placeholder text `spec init` wrote into `spec.md`, `plan.md` or `tasks.md` and nobody replaced).
- `validate --all`: Validates every `specs/NNN-*` directory (other entries under `specs/`, such as a README or a Lean project, are ignored) through the same path as the single-spec form. It exits 0 only when every spec is valid, and exits 1 when any spec fails or when `specs/` is missing or holds no `NNN-` spec, since a gate that found nothing to check has not passed. `--json` prints an envelope with `valid`, `specs_root`, `strict`, `total`, `valid_count`, `invalid_count`, `error` (when there was nothing to check) and `specs` (one validation result per spec). Combining `--all` with a feature name exits 2. As a repository gate:

  ```bash
  devcouncil spec validate --all --strict --project-root "$PWD"
  ```

  `--project-root` must be absolute; a relative value such as `.` is refused.
- `export-tasks`: Parses `tasks.md` into DAG-ordered workbench tasks and scope envelopes (persisting to `.devcouncil/state.sqlite` unless `--dry-run` is passed).

### Declarative DAG Workflows (`workflow`)

```bash
devcouncil workflow run <path/to/workflow.yaml> [--var key=value] [--feature-id ID] [--project-root DIR]
devcouncil workflow status <run_id> [--json] [--project-root DIR]
devcouncil workflow resume <run_id> --decision approve|reject [--input key=value] [--project-root DIR]
```

- `run`: Parses a YAML/JSON workflow definition, validates topological ordering and cycle freedom via Kahn's algorithm, and executes steps with persistent atomic checkpointing under `.devcouncil/workflows/runs/<run_id>.json`. Pauses cleanly at interactive/policy gates (`status: "paused_at_gate"`).
- `status`: Displays step outcomes, gate prompts, and run metadata for `<run_id>`.
- `resume`: Resumes a workflow paused at a gate or recovers a crashed execution from its last persisted step checkpoint.

---

## 2. Code Intelligence Engine (`devmap`)

High-performance multi-language code graph and symbol analysis engine (extract → resolve → analyze → store → query → serve).

```bash
# Build & Lifecycle
devmap build --manifest     # Generate repo_map.json and code_graph.json
devmap seed [--stacked [--no-gc-bases]] [--sync-delta]   # Seed or stack a linked worktree's index (`stack_lease.json` + `delta.sqlite`); `--stacked` then runs a bounded collection of `<common_git_dir>/devmap/bases/`
devmap seed --gc-bases   # Collect base snapshots: superseded generations, a removed donor's entries, entries past 7 days or 1 GiB, abandoned `.stage-*` dirs
devmap cache pack|unpack|status|push|pull  # Deterministic store/CSR archive & relay transport (`GITPULSE_RELAY_URL` / `GITPULSE_RELAY_TOKEN`)
devmap build --full         # Cold rebuild: re-parse every source, ignore the extraction cache
devmap build --verify-rows  # Incremental extraction, but re-derive every stored edge's validity
devmap build --manifest --force  # Also replace a foreign repo map / code graph (`--force` requires `--manifest`)
devmap build --lsp          # Opt-in language server extraction pass (drains & redacts child stderr)
                            # Resolution budget controls (degrades gracefully unless refused):
                            #   --resolve-candidate-visits <N>
                            #   --resolve-retained-candidate-bytes <BYTES>
                            #   --resolve-ambiguity-evidence-bytes <BYTES>
                            #   --resolve-degraded-candidates <N>
                            #   --refuse-on-resolve-limit
                            # Ctrl-C cancels a build: first one stops at the next file with nothing
                            # committed and exits 130; a second one exits 130 at once
                            # Refuses damaged stores with remediation steps instead of exiting 0
devmap serve                # Watcher + IPC (not `build --watch`)
devmap status [--json]      # Generation, readiness, resolution caps, search_index_damaged probe
devmap --version            # Prints version, store schema, code graph schema, extract schema, build hash
devmap version              # Subcommand equivalent of --version
devmap doctor               # No `--fix`; FIFO-safe config checks and Codex plugin preflight
devmap paths [--json]       # Emits resolved root, db_path, stack_lease_path, stacked_exists, binary diagnostics
devmap freshness            # Working-tree head/inventory/content digests (--expect-* checks staleness)
devmap history
devmap snapshots
devmap repair
devmap workspace            # Manage workspace registry and cross-repo queries
devmap savings              # Estimated map vs file-read token savings

# Code Exploration & Navigation
devmap search <QUERY> [--semantic]
devmap ask "<QUERY>"        # Plain-language TF-IDF + Personalized PageRank find
devmap explore <NAME>
devmap skeleton <FILE>      # Signatures and spans in a file without bodies
devmap literals <QUERY>     # String-literal search across indexed sites and consts
devmap deps <FILE> [--min-rung deterministic|high|speculative]
devmap trace <SRC> <DST>
devmap impact <TARGET> [--layers]
devmap neighbors <TARGETS…> [--depth N]
devmap affected <TARGETS…>
devmap dead [--json]
devmap clones [--kind exact|structural]
devmap doc-drift [PATH…] [--exclude PREFIX]… [--no-default-excludes] [--budget N]   # Markdown references to code that is gone or moved
devmap preview --file <FILE> [--content <PATH|->]

# Git + Code Graph Bidirectional Analysis
devmap blast [--since <REV>] [--at <LOC>]   # Forward change impact (inbound edges)
devmap suspects <SYMPTOM> --since <REV>     # Backward regression attribution (outbound edges)

# Structural, Route & Proof Analysis
devmap cypher '<QUERY>'
devmap pdg <FILE> [--taint]
devmap routes [--filter <PATH>]
devmap shape-check [--filter <PATH>]
devmap api-impact <ROUTE>
devmap ast <QUERY> [--kind <KIND>] [--language <LANG>]
devmap lean-tcb             # Audit Lean 4 (.lean) Trusted Computing Base boundaries

# Session Insights & Gaps
devmap gap-record --tool <TOOL> --gap-id <ID> --reason <REASON>
devmap session-report [--last]

# Visualizers, Host Integration & Servers
devmap map-html             # Subsystem map (.devmap/map.html or .devcouncil/map.html); see code-graph.md
devmap html                 # Symbol graph HTML
devmap mcp                  # DevMap MCP stdio (read-only tools; see generated catalog below)
devmap mcp --answers full   # MCP answers as the CLI prints them, for a program; the default `compact` shape is cut for a model
devmap mcp --http <ADDR>   # MCP 2026-07-28 over HTTP (bare port = 127.0.0.1); also serves GET /map_preview.html and GET /code_graph.html, read-only; see HOST_INTEGRATION.md
devmap export               # GraphML
devmap integrate <HOST>     # Register DevMap guides, Cursor rules, skills, and MCP
devmap skills               # Install embedded DevMap skills
devmap agents               # Install Antigravity agents/rules from --agents-stdin
devmap claude               # Emit/validate DevMap Claude Code plugin/hooks
devmap hook                 # Host-neutral hook entrypoint (stdin JSON)
devmap logs [--tail N] [--path] [--hook]   # Durable log of mcp/serve/hook, kept 7 days; see LOGS-devmap.md
```

### Complete `devmap` Subcommand Reference

<!-- BEGIN GENERATED: devmap-commands -->
Live `devmap` CLI subcommands (68 commands from `Cli::command()` in `rust/devmap-cli/src/cli.rs`):

| Subcommand | Aliases | Summary |
|---|---|---|
| `devmap build` | — | Cold or incremental build of the code-intelligence graph |
| `devmap cache` | — | Pack, unpack, inspect, push, or pull remote devmap store/CSR caches |
| `devmap seed` | — | Seed or stack a linked worktree's index from a registered checkout |
| `devmap search` | — | Find symbols by name (FTS5 prefix or `--semantic` TF-IDF). |
| `devmap ask` | — | Plain-language find over names, docstrings, and the call graph. |
| `devmap ask-evidence` | — | Alias for `ask --evidence` matching MCP `devmap_ask_evidence`. |
| `devmap deps` | `dependencies` | Outbound dependencies of a file or symbol. |
| `devmap impact` | — | Inbound callers and blast radius of a file or symbol. |
| `devmap neighbors` | — | Callers and callees for several targets in one invocation. |
| `devmap trace` | — | Call graph reachable from a symbol, or a path between two symbols. |
| `devmap dead` | `dead-symbols` | Dead-symbol candidates with per-row confidence — not one flat delete list. |
| `devmap skeleton` | — | Definitions in one file as signature plus span — never the body. |
| `devmap signatures` | — | Extract stateless comment-immune AST declaration and exact body signatures for files. |
| `devmap repo-map` | — | Token-budgeted, PageRank-ranked whole-repository symbol map. |
| `devmap suspects` | — | Which commits since `--since` could have caused a symptom. |
| `devmap blast` | — | What a change affects: the symbols, files, modules and tests downstream of the lines it touched. |
| `devmap diff-check` | — | Range-level breaking-change check over `<since>..HEAD` in one store session. |
| `devmap diff-fingerprint` | — | Deterministic AST diff fingerprint over `<base>..<head>` (Type-1, Type-2, and MinHash sketch). |
| `devmap slice-pr` | — | Budgeted pull-request context slice: diff hunks, touched symbol bodies, and distance-ranked callers and callees packed within a token cap. |
| `devmap explore` | — | Definitions matching a query, with source, callers, callees and a layered blast radius — the whole neighbourhood in one invocation. |
| `devmap literals` | — | Where a string constant is written. |
| `devmap doc-drift` | — | Markdown references to code that is gone or has moved. |
| `devmap arch-check` | — | Detect subsystem-level dependency cycles, enforce declarative boundary rules (`.devcouncil/boundaries.toml`), and diff structural coupling across retained generations. |
| `devmap affected` | `affected-tests` | Test files reachable through the inbound blast radius of some targets. |
| `devmap preview` | — | Ask what an unsaved edit would do to the graph, without writing it. |
| `devmap prgate-bundle` | — | Run all PR gate analyses (blast, diff-check, breaking-check, diagnostics, previews, shape-check, and batched access provenance) in one pinned store session. |
| `devmap access` | — | Read and write access provenance for a symbol, field, or file. |
| `devmap writers` | — | Writer set for a symbol, field, global, or file. |
| `devmap workspace` | — | Manage the workspace registry and query across every repository in it. |
| `devmap federate` | — | Cross-repo org graph federation across a multi-repo workspace manifest |
| `devmap savings` | — | Report what the map cost against what reading files would have. |
| `devmap clones` | — | Report duplicated symbol bodies in the latest generation. |
| `devmap architecture` | — | Query architectural layers, subsystem boundaries, entry points, and cross-subsystem edges from normalized store tables (merged with live worktree delta overlays). |
| `devmap bloat` | — | Oversized symbols and god files measured from persisted symbol spans and `body_nodes`. |
| `devmap intel` | — | Structural graph intelligence: god nodes, circular imports, and churn hotspots. |
| `devmap diagnostics` | — | Unified, diff-scoped structural diagnostics over a single index generation: dead symbols (with clusters and exclusions), unwired candidates, clones, and graph intelligence (`god_nodes`, `hotspots`, `circular_imports`). |
| `devmap manifest` | — | Write the consumer artifacts: `repo_map.json` and its symbol-level companion `code_graph.json`. |
| `devmap map-html` | — | Render the repo map as one self-contained, offline HTML page. |
| `devmap freshness` | — | The three freshness digests for a working tree, and — with the `--expect-*` flags — whether a map stamped with given values is stale. |
| `devmap status` | — | Index health. With `--auto-rebuild`, SessionStart hooks rebuild when `rebuild_required` is set (payload-obsolete or schema-behind) instead of only reporting stale — bounded by the hook's own timeout. |
| `devmap doctor` | — | Binary and store health for hosts that install or verify `devmap`. |
| `devmap session-report` | — | Write a session insights report from the MCP query log. |
| `devmap gap-record` | — | Record a DevMap gap — a question the index could not answer — in the ledger `session-report` reads. |
| `devmap paths` | — | Where this repository's state lives — the state directory, the store, the artifacts, the workspace registry — resolved exactly as every other command resolves them, and reported without opening anything. |
| `devmap history` | — | Longitudinal view: how the map has moved across recent builds. |
| `devmap repair` | — | Repair store schema, full-text index, pending queue, or page size. |
| `devmap snapshots` | — | Semantic snapshots of symbols in the latest generation. |
| `devmap serve` | — | Serve queries over IPC, watching the tree for changes. |
| `devmap mcp` | — | Speak the Model Context Protocol on stdin/stdout, for an agent host. |
| `devmap pdg` | — | Control and data dependency graphs for the functions in a file. |
| `devmap cypher` | — | Run a small openCypher subset over the graph. |
| `devmap ast` | — | Find symbols by kind, language and name, from the parsed index. |
| `devmap export` | — | Write the graph as GraphML, for Gephi, yEd, Cytoscape or networkx. |
| `devmap routes` | — | HTTP routes, their handlers, and the clients that call them. |
| `devmap shape-check` | — | Compare what a handler returns against what its callers read. |
| `devmap api-impact` | — | What changing one route reaches: callers, shape, and a risk band. |
| `devmap breaking-check` | — | Evaluate breaking changes (symbol deltas, transitive callers, route contracts) over a git range. |
| `devmap semantic-conflicts` | — | Compare two git branches/revisions or worktrees for semantic conflicts. |
| `devmap merge-queue-plan` | — | Plan an N-by-N merge queue across branches/revisions or worktrees. A repository whose path contains `:` (`;` on Windows) gets a degraded plan: its merges are not checked with `git merge-tree`. |
| `devmap lean-tcb` | — | Audit Lean 4 (`.lean`) Trusted Computing Base (TCB) boundaries and soundness holes. |
| `devmap html` | — | Render the graph as one self-contained HTML file. |
| `devmap hook` | — | Host-neutral hook entry point for Claude Code, Cursor, and Codex. |
| `devmap logs` | — | Where the background modes' durable log lives, and what is in it. |
| `devmap claude` | — | Emit and check Dev Map's own Claude Code integration. |
| `devmap agents` | — | Install Antigravity agents and rules from a caller document on stdin. |
| `devmap skills` | — | Install the five embedded DevMap skills into a host skill directory. |
| `devmap integrate` | — | Register DevMap with a host: guides, Cursor rule, skills, global MCP. |
| `devmap version` | — | Report build and schema versions. |
<!-- END GENERATED: devmap-commands -->

### Complete DevMap MCP Tool Reference

<!-- BEGIN GENERATED: devmap-mcp-tools -->
Live `devmap mcp` read-only tool catalog (**39** tools total; **11** in `DEVMAP_MCP_TOOLS=core`, from `TOOLS` in `rust/devmap-serve/src/mcp.rs`):

| MCP Tool | IPC Tag | Category | Profile | Summary |
|---|---|---|---|---|
| `devmap_status` | `status` | Status | `all`, `core` | — |
| `devmap_search` | `search` | Navigation | `all`, `core` | name |
| `devmap_ask` | `ask` | Navigation | `all` | behavior hits |
| `devmap_ask_evidence` | `ask_evidence` | Navigation | `all`, `core` | hits+source+tests |
| `devmap_dependencies` | `deps` | Navigation | `all` | outbound |
| `devmap_impact` | `impact` | Impact | `all`, `core` | callers |
| `devmap_trace` | `trace` | Navigation | `all`, `core` | call paths |
| `devmap_neighbors` | `neighbors` | Impact | `all` | batch callers+callees |
| `devmap_dead_symbols` | `dead` | Diff/audit | `all`, `core` | unused code |
| `devmap_skeleton` | `skeleton` | Navigation | `all` | outline |
| `devmap_clones` | `clones` | Diff/audit | `all`, `core` | duplicate bodies |
| `devmap_bloat` | `bloat` | Diff/audit | `all` | — |
| `devmap_intel` | `intel` | Diff/audit | `all` | — |
| `devmap_diagnostics` | `diagnostics` | Diff/audit | `all`, `core` | graph health |
| `devmap_preview` | `preview` | Impact | `all` | unsaved edit |
| `devmap_explore` | `explore` | Navigation | `all`, `core` | neighborhood |
| `devmap_literals` | `literals` | Navigation | `all` | strings |
| `devmap_doc_drift` | `doc_drift` | Diff/audit | `all` | — |
| `devmap_arch_check` | `arch_check` | Diff/audit | `all` | arch rules |
| `devmap_affected_tests` | `affected` | Impact | `all`, `core` | tests |
| `devmap_suspects` | `suspects` | Diff/audit | `all` | regression commits |
| `devmap_blast` | `blast` | Diff/audit | `all` | diff/line impact |
| `devmap_routes` | `routes` | Routes | `all` | — |
| `devmap_api_impact` | `api_impact` | Routes | `all` | — |
| `devmap_cypher` | `cypher` | Diff/audit | `all` | — |
| `devmap_workspace_search` | `workspace_search` | Workspace | `all` | — |
| `devmap_workspace_links` | `workspace_links` | Workspace | `all` | — |
| `devmap_federate_impact` | `federate_impact` | Workspace | `all` | — |
| `devmap_architecture` | `architecture` | Navigation | `all`, `core` | layers |
| `devmap_semantic_conflicts` | `semantic_conflicts` | Diff/audit | `all` | branch/worktree overlap |
| `devmap_merge_queue_plan` | `merge_queue_plan` | Diff/audit | `all` | — |
| `devmap_workspace_clones` | `workspace_clones` | Workspace | `all` | — |
| `devmap_workspace_dead` | `workspace_dead` | Workspace | `all` | — |
| `devmap_access` | `access` | Impact | `all` | field access |
| `devmap_writers` | `writers` | Impact | `all` | field writers |
| `devmap_diff_check` | `diff_check` | Diff/audit | `all` | — |
| `devmap_breaking_check` | `breaking_check` | Diff/audit | `all` | — |
| `devmap_shape_check` | `shape_check` | Routes | `all` | — |
| `devmap_repo_map` | `repo_map` | Navigation | `all` | — |
<!-- END GENERATED: devmap-mcp-tools -->

Unknown: `query`, `view`, `demo`, `graph-html`, `doctor --fix`, `build --watch`, `build --if-stale`.

---

## 3. Analysis & State Suite (`dcstore`, `dcverify`, `dcgrep`)

### Task & Lease Store (`dcstore`)

Provides atomic mutual-exclusion leases and persistent SQLite task storage:

```bash
dcstore [--version|-V|-v|version]
dcstore --db <PATH> health
dcstore --db <PATH> acquire --task <ID> --owner <OWNER> --client-id <CLIENT> --ttl-seconds <N>
dcstore --db <PATH> renew --task <ID> --token <TOKEN> --ttl-seconds <N>
dcstore --db <PATH> release --task <ID> --token <TOKEN>
dcstore --db <PATH> diagnose
dcstore --db <PATH> active
dcstore --db <PATH> list
dcstore --db <PATH> task --task <ID>
dcstore --db <PATH> ready
dcstore --db <PATH> scope-append --task <ID> --record <JSON>
dcstore --db <PATH> serve
dcstore --db <PATH> local-repository
dcstore --db <PATH> requirements
dcstore --db <PATH> evidence-append --task <ID> --record <JSON>
dcstore --db <PATH> evidence-list --task <ID>
dcstore --db <PATH> review-append --task <ID> --acceptance-criterion-id <AC> --subject-hash <SUBJECT> --record <JSON>
dcstore --db <PATH> reviews --task <ID> [--acceptance-criterion-id <AC>]
dcstore --db <PATH> gaps
dcstore --db <PATH> gaps-clear
dcstore --db <PATH> gaps-replace
dcstore --db <PATH> gap-history
dcstore --db <PATH> gap-upsert
dcstore --db <PATH> run-record
dcstore --db <PATH> runs
dcstore --db <PATH> run-get --id <RUN_ID>
dcstore --db <PATH> handoff
dcstore --db <PATH> handoff-get --id <HANDOFF_ID>
dcstore --db <PATH> work
```

`review-append` and `reviews` store the [independent review](#independent-reviews-llm_review) record (dc-store schema 12), while `work` serves the workbench profile store (workbench schema 20). `review-append` refuses an unknown task, a subject hash outside `a-z0-9:-`, and a record that is not one JSON object; `reviews` embeds each record as the object it was stored as, or `null` beside a `record_error`.

### Deterministic Verifier (`dcverify`, `dcjsoncheck`)

Diff parser, scope classifier, rigor gate evaluator, and independent evidence checker (`dcverify`), plus schema-validated JSON check runner (`dcjsoncheck`):

```bash
dcverify [--version|-V|-v|version]
dcverify health
dcverify check --planned "src/service.go" --root /path/to/repo < unified.diff
# Optional: --coverage /path/to/profile (Go coverprofile or LCOV)
dcverify evidence-check --contract <PATH> --bundle <PATH> [options]
dcjsoncheck [--version|-V|-v|version]
```

### Ripgrep Engine Search (`dcgrep`)

Ignore-aware high-speed repository search with optional trigram index:

```bash
dcgrep [--help|-h|help]
dcgrep [--version|-V|-v|version]
dcgrep health
dcgrep search < request.json
dcgrep files < request.json
dcgrep index < request.json
dcgrep rank < request.json    # BM25/learned ranking with completeness contract & decoupled ceilings
```

### Credential Redaction (`dcredact`)

`dc-redact`'s credential table behind the same JSON-on-stdio contract as `dcgrep`, for apps that redact text but do not link the Rust crate (the library stays dependency-free; the process contract is the separate `dc-redact-cli` package):

```bash
dcredact [--version|-V|-v|version]
dcredact health
dcredact [redact] < request.json    # {"text":"..."}
```

- Exit 0 prints exactly one object: `{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":true,"text":<redact_secrets_with_mode(text, StrictEgress)>,"redacted_lines":N,"redacted_spans":N,"kinds":[...],"input_bytes":N,"output_bytes":N}`. `text` is redacted under the library's strict egress profile: on top of the default detectors it withholds a value assigned to a credential name, a URL password or an auth header even when the value looks like a placeholder (`"<prod-token-9f8e>"`, `"{{live_key_9f8e}}"`, `"fake-password-123"`), the whole value of an `Authorization`, `Cookie` or `Set-Cookie` header whatever its scheme, and the rest of the line after a quote that opens a credential's value and never closes. A reference (`password = get_password()`, `password=$DB_PASSWORD`) is left as written, and redacting the output again changes nothing. `redaction_ran` is always true in a success, so "redacted, nothing found" (`redacted_lines: 0`) is distinguishable from "never examined". `redacted_lines` counts rewritten lines; `redacted_spans` counts the replacements made (a line with two keys counts two). On a line that did not converge within the library's 16-pass cap and was redacted whole, it counts the spans of every pass plus one for the whole-line replacement, so there it is a lower bound on the credentials the line held (a chain of 20 joined JWTs reports 17); `kinds` names every vendor shape a detection matched, sorted and de-duplicated, and on such a line is likewise a lower bound. `redacted_spans` is an additive field and `schema_version` stays 1.
- Exit 2 prints `{"ok":false,"redaction_ran":false,"error":"..."}` and never carries `text`: oversize text (`text` over 1 MiB, or a request over 8 MiB read), a malformed or unknown-field request, an unknown command, or a redaction that did not converge (re-scanned before it is returned). Transport failure (closed stdout) is exit 1, as for the other components.
- `health` reports `schema_version` and the two size limits. Install it with `devcouncil install dcredact` (also in `all` and `analysis`).

---

## 4. Retired Commands

With Phase 7 and the transition to native Go and Rust binaries, legacy Python CLI commands have been retired. Invoking them via the Go binary exits 2 with `unknown command`:

| Retired Command | Historical Function | Current Architecture / Replacement |
|---|---|---|
| `dev setup` / `dev init` | Python repo setup & doctor | Run `devmap build --manifest` + `devcouncil integrate <host> --apply`. |
| `dev plan` / `dev approve` | Multi-agent LLM debate & tasks | Managed by upstream agent harnesses (e.g. **Manvi**) or interactive prompts. |
| `dev run` / `dev e2e` / `dev go` | Python subprocess coding agent runner | Run agents natively via MCP (**Hero Loop**) or via **Manvi**. |
| `dev prompt` / `dev handoff` | Formatted text prompt generation | Handled over MCP via task checkout contexts and skills. |
| `dev status` / `dev checkout` / `dev tasks` | Python orientation and lease bootstrap | Go unknown command (exit 2). Policy `NoTaskAllowedCommands` no longer allowlists them (TASK-P7-9; `policy/command.go` admits only `git status`, `git diff`, `echo`, `true`, `:`, `dev map` and the read-only `dev tool` fallbacks, held to the dispatch table by `TestPolicyNamesOnlyLiveCommands`). Use `devcouncil mcp` tools, `devcouncil task show` / `devcouncil doctor`, or `devmap status`. |
| `dev check` / `dev check --verify` | Python LLM audit / demo check | Use `devcouncil verify TASK_ID --mode enforce --json` for an existing task, or `dcverify`. |
| `dev wiki` / `dev okf` / `dev design` | Markdown wiki & OKF bundle generator | Managed guides are available with `devmap build --manifest --guides`; they do not replace the full wiki/OKF feature set. |
| `dev dashboard` | Textual dashboard UI | Use DevMap HTML exports (`devmap html`, `devmap map-html`) or the consuming harness UI. |
| `dev cost` | Python model pricing ledger | Retired. (`devcouncil doctor` is a different, live command: it reports the task store.) Environment health checks: `devmap doctor` and binary health flags. |

For detailed rationale on the retirement decisions, see [PHASE7_LONG_TAIL.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/PHASE7_LONG_TAIL.md). The follow-up ledger, frozen at its last tracked commit, is [TODO.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/TODO.md); open rows live in the task store.
