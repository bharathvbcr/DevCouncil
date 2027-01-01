---
name: devmap-debugging
description: Use DevMap when tracing a bug, locating an error source, or investigating
  why code fails.
---

# Debugging with DevMap

Query directly first with `--root <absolute repo path>`. Use `devmap status --summary` (< 2 KiB) for quick index checks, run `devmap paths --json` only when resolving an unfamiliar checkout's `repo_map` path (do not assume `.devcouncil` rather than `.devmap`), and reserve `devmap status --json` (~27 KB) for on-demand diagnostics when investigating a missing, stale, or partially parsed index (in Code Mode pick `query_ready`, `is_fresh`, `rebuild_required`, `schema_outdated`, and `degraded_reason`). Rebuild with `devmap build --manifest` when needed and authorized.

Lead with the CLI: `devmap <cmd> … --json --root <absolute repo path>` works in any host and reads this checkout's own store. The `devmap_*` MCP tools named below are the alternative when the MCP server is connected and targets this checkout; on those calls (and `waylode_codeintel_*` (or the old `gitpulse_codeintel_*`)) always pass `repo_path` (the absolute repository path) and check `repository.root` in the envelope before trusting the answer — Cursor shares one `devmap mcp` process across tabs. A host need not expose every CLI capability or MCP tool; check `devmap --help` and the tool schemas.

1. Reproduce the symptom with a bounded command or existing test and record the actual failure.
2. Use `devmap search <name> --json` (MCP `devmap_search`) and `devmap explore <name> --json` (MCP `devmap_explore`) to locate suspect symbols and callers. When the symptom names a behaviour rather than a symbol, `devmap ask --evidence "<question>" --json` (MCP `devmap_ask_evidence`) returns the likely code with its source and the tests that reach it. For literal error text or config keys that are not symbols, run `devmap literals <query> --json` (CLI by default; MCP `devmap_literals` requires `--tools all`) before grepping source.
3. Use `devmap trace <a> <b> --json` (MCP `devmap_trace`) when the call chain is the question. Confirm execution through call sites, logs, or instrumentation.
4. Challenge the diagnosis, then add a regression that fails before the fix.
5. Run `devmap impact <target> --json` (MCP `devmap_impact`) before editing and `devmap affected <target> --json` (MCP `devmap_affected_tests`) for candidate tests; include the repository's required checks.

For a recent regression, start with `devmap suspects <symptom> --since <rev> --json` (CLI by default; MCP `devmap_suspects` requires `--tools all`) and `devmap blast --since <rev> --json` (CLI by default; MCP `devmap_blast` requires `--tools all`) before falling back to raw `git diff` and `git log`. Read `shown`, `total`, `truncated`, `walk_incomplete`, and `unresolved_namesakes`; an unresolved dynamic call or namesake is an evidence gap. If DevMap cannot answer a required question, state why and use source inspection or an available fallback. Explicit user and repository requirements take precedence.
