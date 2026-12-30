# Project status

The current source is a native Go/Rust component suite. The Python CLI and
its orchestration surfaces are retired. This page describes implementation
availability; it does not certify every platform, editor session or release.
[Documentation index](README.md)

## Current surfaces

<!-- BEGIN GENERATED: project-status-surfaces -->
| Surface | Live Registry Count / Version | Source of Truth |
|---|---|---|
| DevMap CLI subcommands | 68 subcommands | `rust/devmap-cli/src/cli.rs` (`Cli::command()`) |
| DevMap MCP server | 39 tools (11 core) | `rust/devmap-serve/src/mcp.rs` (`TOOLS`, `CORE_TOOL_NAMES`) |
| DevMap SQLite store | Schema 48 (reader floor 48), extraction schema 160 | `rust/devmap-store/src/schema.rs` (`CURRENT_SCHEMA_VERSION`) |
| Go host CLI | 29 subcommands | `backend/go_orchestrator/cmd/devcouncil/main.go` (`commands`) |
| Go host MCP server | 9 tools | `backend/go_orchestrator/dc/toolspecs.go` (`SharedToolSpecs()`) |
<!-- END GENERATED: project-status-surfaces -->

| Surface | Implementation | Practical boundary |
|---|---|---|
| Code intelligence | Rust `devc-map` (`dc-map` / `devmap`) pipeline, CLI, 39-tool MCP, watcher, `doc-drift`, `lean-tcb`, `cache` (relay pack/unpack/push/pull), `seed --stacked` (`stack_lease.json`, format 3), `prgate-bundle`, `federate`, 11-tier resolution ladder (`rung`), Blake3 CAS AST store (`cas`), per-worktree delta overlay (`overlay`), and `devmap-store::csr` zero-copy `mmap` CSR storage (`DC_GRAPH_VERSION` 2) | Static evidence (extraction schema 160; resolution reuse epoch 53, `zst2`; host contract 4; source identity folds byte length); store schema 48 (reader floor 48); warm-state default cap 6 GiB (idle timeout 300 s); resolution budgets; Go `go.mod` import-origin scoping; damaged store refusal; FIFO-safe matcher config read & Codex plugin preflight; queries can be capped |
| Go host | `devc` / `devcouncil` / `dev` CLI (`spec`, `workflow`, `search`, `task`, `verify`, `review`, `pr-gate`, `integrate`, `skills`) and 9-tool task MCP | Task tooling, 7-layer specification lifecycle, resumable DAG workflows, unified search routing, PR Gate & hosted app (`prgate`/`prgateapp` with `last_reviewed_sha`, GraphQL thread auto-resolution, suggestion blocks), Ed25519 PR-write approval tickets (`policy/approval_ticket.go`), integration, skills and verification; no autonomous model loop |
| Task state | Rust `devc-store` (`dc-store` / `dcstore`) | Cooperating-client leases (schema 12, partial unique index `ux_task_leases_active`), workbench tasks & cross-repo queue/sync/outbox (`workbench_schema` 20), constitution gates (`constitution_gates`), and durable records |
| Verification | Go task checks, secondary judge model verification (`verify/secondary_model.go`), plus Rust `devc-verify` (`dc-verify` / `dcverify`, `dcjsoncheck`) rigor and `dc-evidence` acceptance evaluator | Deep scans (untracked, submodules), opaque stubs, anti-reward-hacking gates (`runner_hijack`, `lean_tcb`, `unattested_test_run`, `oracle_tampering`), prompt-input write protection, CDATA prompt-injection sanitization, no diff/panic secret echo |
| Search | Go `devcouncil search` router + Rust `devc-grep` (`dc-grep` / `dcgrep`) & `devc-map` (`devmap`) | Unified routing across symbol/structural (`devmap`) and literal/regex (`dcgrep`); ignore-aware search and optional trigram index; decoupled ceilings, 64 MiB lexical bound, completeness contract |
| Subprocess & load control | Rust `dc-proc`, Go `proc`, and Go `devcouncil/scheduler` | 5 s default deadline, `/dev/null` stdin, process-group `SIGTERM`/`SIGKILL` escalation and daemon reaping; load-aware non-blocking FIFO job scheduler for heavy builds/benchmarks |
| Host adapters | Six hosts, one Rust table (`devmap integrate`); the Go host passes its server over `--servers-stdin`; Antigravity bundle (`antigravity/`) | Different outputs by host; Codex gets `[mcp_servers.devcouncil]` merged into the project `.codex/config.toml` without rewriting other bytes; Antigravity ships MCP bridge, 5 lifecycle hooks, 3 sidecars, and skills |
| Engineering skills | Embedded/scaffolded instructions | Guidance, not enforced permission or proof of host loading |
| Sandbox selector | `--sandbox local` (default) or `readonly` (`bwrap-ro` on Linux, `seatbelt-ro` on macOS); MCP verification always runs with `local` | `readonly` protects the repository from writes, not the host; it is refused where `bwrap` or `sandbox-exec` is missing or blocked, and every other value is refused (`verify.ParseSandbox`, exit 2); Docker/Nix isolation is not implemented; the container sandbox is parked: an approved design (security-impact statement approved 2026-10-08, `docs/verify-sandbox-security-impact.md`), not scheduled; reopen only when a CI job with docker runs the real container test (task `dc-verify-isolated-sandbox`). The local env scrub is implemented; a repository's `verify.env_allow` refuses names matching the credential name rule in `verify/env.go` (KEY/SECRET/TOKEN/..., DSN, PAT, JWT, PASS/PWD, webhook, PROXY, connection strings, datastore and package-index `*_URL`/`*_URI`); a name rule, not a guarantee |

Native source versions are declared independently: currently 0.2.5 in the
Rust workspace (`rust/Cargo.toml`), the Go host
(`backend/go_orchestrator/devcouncil/version/version.go`) and the npm launcher
(`package.json`). Repository contributions are dual-licensed under `MIT OR Apache-2.0` with DCO 1.1 (`LICENSE`, `DCO.txt`). These are source
values, not proof of publication. Inspect `devmap --version`,
`devcouncil --version` and `devmap paths --json` for installed identity.
Old Python 0.4.x release notes belong to a different runtime lineage.

## What moved or retired

| Historical surface | Current direction |
|---|---|
| Python CLI / uv install | Native source installers and optional npm launcher |
| `dev plan`, `approve`, `go`, `run`, `e2e`, `campaign` | Agent/harness orchestration; use Manvi or the consuming agent |
| Python `dev map` engine | Go forwarding to native `devmap`; no Python build fallback |
| `dev check --verify` | `devcouncil verify TASK_ID --mode enforce --json` for existing tasks |
| Wiki / OKF / dashboard / corpus commands | Retired; managed guides and code navigation cover related needs, not full feature parity |
| Provider routing, advisor setup, debate roles | Configure in the consuming harness |
| DevCouncil lifecycle write/stop hooks | Retired no-op compatibility and cleanup controls |
| Old MCP file-write, shell, scope-update and rollback tools | Absent from the nine-tool Go host |
| Python SCA and GitHub Checks writers (`GAP-P7-SCA-LOST`, `GAP-P7-GITHUB-LOST`) | DevCouncil builds neither in Go. Waylode Insights Health (formerly GitPulse Insights, `src-tauri/src/analyzer/deps.rs`) runs local dependency audits on open, and Waylode (`src-tauri/src/workbench/verify_status.rs`, `src/lib/components/TaskVerification.svelte`) posts Manvi's task verdict as the `devcouncil/verify` commit status and optional PR comment via `gh api` (opt-in per repository, desktop action only; no Checks API run without a GitHub App) |

## Evidence and open work

The [native migration ledger](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/PHASE7_LONG_TAIL.md), [task ledger](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/TODO.md),
[Rust status](../rust/STATUS.md), and dated audit reports retain detailed
qualification history. Old fixture counts and “certified” Python workflows
must not be reused as certification of the current task MCP loop.

[Benchmark reports](devmap/comparison.md) are frozen measurements of named
executables, corpora and interfaces. A historical benchmark is not a current
release claim or a measure of overall agent task success.

For current commands use [CLI reference](cli-reference.md), installed help and
the live MCP catalog. For setup use [quickstart](quickstart.md). For a host
integration, validate files, reload the host, and separately qualify execution
on the intended platform.
