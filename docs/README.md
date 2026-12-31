# DevCouncil documentation

Native components for code intelligence, task state, verification and search.
Start with standalone DevMap; add the Go host and other Rust components when
needed. These guides describe the current native source, not the retired Python
CLI. [Project overview](../README.md) · [Website](https://devcouncil.vbcr.dev/)

## Start here

| I want to… | Read |
|---|---|
| Install and map my first repository | [Quickstart](quickstart.md) |
| Connect an editor or coding agent | [Coding CLI integration](coding-cli-integration.md) |
| Find symbols, callers, impact and candidate tests, or read the repository map page | [Code graph guide](code-graph.md) |
| Search text, regex, symbols or AST structure through one router | [Ranked search](lexical-search.md) and `devcouncil search` in [CLI reference](cli-reference.md) |
| Choose a binary, library or host boundary | [Architecture](architecture.md); what runs in-process on Gusset: [Gusset candidates](gusset-candidates.md) |
| Understand DevCouncil's design principles and deliberate refusals | [Engineering philosophy](PHILOSOPHY.md) |
| Scaffold 7-layer specs, run DAG workflows, or use tasks, leases and verification | [Specifications index](../specs/README.md), [Task workflow](workflow.md) and [MCP task loop](hero-loop.md) |
| Look up commands and flags | [CLI reference](cli-reference.md) |
| Find out why `devmap mcp`, `serve` or `hook` failed | [Logs](LOGS-devmap.md) (Go binary: [LOGS-devcouncil.md](LOGS-devcouncil.md)) |
| Understand limitations and retired commands | [Project status](project-status.md) |

## Evidence and operations

- [DevMap parity matrix](parity/devmap.md): versioned, source-cited capability matrix comparing DevMap against 10 peers (5 code-intelligence tools and 5 local code-graph tools) across 9 dimensions ([source JSON](parity/devmap.json)); PR review parity is tracked separately in [PR review parity](parity/pr-review.md).
- [DevMap comparison](devmap/comparison.md): recorded competitor measurements and limits.
- [Research ledger](research/README.md): tracked research prototypes, `DEVMAP_EXP_*` / Cargo `exp-*` flag contract, and baseline studies.
- [Adoption gaps and launch plan](https://github.com/bharathvbcr/DevCouncil/blob/fa7d62420af6685fe5f59c35b2d3b1665a3e6ca3/docs/launch/adoption-gaps.md): the 2026-11-22 audits, the wedge, and the installer release checklist.
- [Benchmark plots](../benchmarks/README.md#plots-of-every-recorded-run): every recorded benchmark run as a chart, regenerated from the result JSON.
- [Repository input and verification boundaries](SECURITY_BOUNDARIES.md): executable selection, filesystem handling and unavailable evidence.
- [Repository hygiene](repository-hygiene.md): generated state, caches and cleanup ownership.
- [Security overview](security.md): security documentation and disclosure context.
- [Comments and subshells security impact](shell-comments-and-subshells-security-impact.md): the lines whose comment or `$((…) )` hid a command from the command gate.
- [Verification sandbox security impact](verify-sandbox-security-impact.md): draft, awaiting approval, for Docker/Nix isolation of verification commands.
- [Analysis reads security impact](git-analysis-security-impact.md): what a repository under analysis can no longer make DevCouncil run, and the owner decisions behind it (ft-ff2153d9).
- [Repository map gate security impact](repo-map-gate-security-impact.md): which unplanned writes DevMap's declared subsystems now allow, what makes a map trusted, and the `devmap status` run that decides it (issue #16).
- [`cmd /C` drive path security impact](cmd-c-drive-paths-security-impact.md): what the command gate now admits inside a `cmd /C` string (issue #71).
- [Shell parser security impact](shell-parser-security-impact.md): the shell parser that reads a line beside the command gate, what it can refuse, and what is still open because neither reader finds it.
- [Model routing boundary](model-routing.md): configure models in the consuming harness.
- [Rust workspace](../rust/README.md): native engine development and verification.
- [Native migration decisions](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/PHASE7_LONG_TAIL.md) and [task ledger](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/TODO.md), frozen at their last tracked commit; open rows live in the task store.

## Reading status correctly

Source inspection establishes implementation and call paths. Tests qualify the
cases they exercise. Neither alone certifies an editor session, every platform,
or a live release. Query results can be fresh and still have coverage gaps.
Verification can return a result with checks skipped; inspect that metadata.

The [archived audits](https://github.com/bharathvbcr/DevCouncil/tree/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/archive) (no longer in the tree), dated audit reports, and release notes retain
historical evidence. Prefer the guides above for current setup. In particular,
old Python versions and old benchmark binaries are not the native runtime's
current version. Resolve installed identity with `devmap --version` and
`devcouncil --version`; source versions live in `rust/Cargo.toml`, the Go host's
version declaration, and `package.json` for the separate npm launcher.
