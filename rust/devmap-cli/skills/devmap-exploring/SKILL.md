---
name: devmap-exploring
description: Use DevMap to explain code structure, architecture, callers, and execution
  paths.
---

# Exploring with DevMap

Query directly first with `--root <absolute repo path>`. Use `devmap status --summary` (< 2 KiB) for quick index checks, run `devmap paths --json` only when resolving an unfamiliar checkout's `repo_map` path (do not assume `.devcouncil` rather than `.devmap`), and reserve `devmap status --json` (~27 KB) for on-demand diagnostics when investigating a missing, stale, or partially parsed index (in Code Mode pick `query_ready`, `is_fresh`, `rebuild_required`, `schema_outdated`, and `degraded_reason`). Rebuild with `devmap build --manifest` when needed and authorized.

Lead with the CLI: `devmap <cmd> … --json --root <absolute repo path>` works in any host and reads this checkout's own store. The `devmap_*` MCP tools named below are the alternative when the MCP server is connected and targets this checkout; on those calls (and `waylode_codeintel_*` (or the old `gitpulse_codeintel_*`)) always pass `repo_path` (the absolute repository path) and check `repository.root` in the envelope before trusting the answer — Cursor shares one `devmap mcp` process across tabs. A host need not expose every CLI capability or MCP tool; check `devmap --help` and the tool schemas.

1. When you know the behaviour but not the name, run `devmap ask --evidence "<question>" --json` (MCP `devmap_ask_evidence`): ranked files with their source, the call edges between the hits, and the tests that reach them. Read its source before opening the same files again.
2. Run `devmap explore <name> --json` (MCP `devmap_explore`) for definitions, callers, callees, and blast radius, or `devmap literals <query> --json` (CLI by default; MCP `devmap_literals` requires `--tools all`) for literal strings and error keys.
3. Use `devmap trace <a> <b> --json` (MCP `devmap_trace`) for a specific entry-to-symbol path and `devmap architecture --json` (MCP `devmap_architecture`) for subsystem boundaries.
4. Use the resolved map's subsystems, entry points, and critical files for ownership.
5. Confirm the explanation against source and call sites. Graph paths describe static relationships, not proof that a path executed.

Read `shown`, `total`, `truncated`, `walk_incomplete`, and `unresolved_namesakes`. Increase query bounds only within supported limits. When DevMap cannot answer, explain the limitation and use source inspection or a suitable available fallback, subject to user and repository instructions.
