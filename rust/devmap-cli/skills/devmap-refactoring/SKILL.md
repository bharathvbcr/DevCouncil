---
name: devmap-refactoring
description: Use DevMap to plan and verify renames, extractions, moves, splits, and
  structural code changes.
---

# Refactoring with DevMap

Query directly first with `--root <absolute repo path>`. Use `devmap status --summary` (< 2 KiB) for quick index checks, run `devmap paths --json` only when resolving an unfamiliar checkout's `repo_map` path (do not assume `.devcouncil` rather than `.devmap`), and reserve `devmap status --json` (~27 KB) for on-demand diagnostics when investigating a missing, stale, or partially parsed index (in Code Mode pick `query_ready`, `is_fresh`, `rebuild_required`, `schema_outdated`, and `degraded_reason`). Rebuild with `devmap build --manifest` when needed and authorized.

Lead with the CLI: `devmap <cmd> … --json --root <absolute repo path>` works in any host and reads this checkout's own store. The `devmap_*` MCP tools named below are the alternative when the MCP server is connected and targets this checkout; on those calls (and `waylode_codeintel_*` (or the old `gitpulse_codeintel_*`)) always pass `repo_path` (the absolute repository path) and check `repository.root` in the envelope before trusting the answer — Cursor shares one `devmap mcp` process across tabs. A host need not expose every CLI capability or MCP tool; check `devmap --help` and the tool schemas.

1. Explore and assess impact with `devmap explore <name> --json` (MCP `devmap_explore`) and `devmap impact <target> --json` (MCP `devmap_impact`).
2. Find all references using `devmap search <name> --json` (MCP `devmap_search`), `devmap literals <query> --json` (CLI by default; MCP `devmap_literals` requires `--tools all`), and direct source inspection, including registries, generated bindings, and dynamic calls the graph may miss.
3. Use `devmap preview --file <file> --content <path|->` (CLI by default; MCP `devmap_preview` requires `--tools all`) where supported, and check `devmap dead --json` (MCP `devmap_dead_symbols`) / `devmap clones --json` (MCP `devmap_clones`) when retiring or consolidating code. Do not invent a graph-coordinated rename command; use language tooling or a suitable available fallback when required.
4. Inspect the resolved map's unwired candidates before adding a module, and verify its real callers after the edit.
5. Review the complete diff and run candidate tests from `devmap affected <target> --json` (MCP `devmap_affected_tests`) plus the repository's required checks.

Read `shown`, `total`, `truncated`, `walk_incomplete`, and `unresolved_namesakes`; say which references remain unverified. Prefer DevMap where it answers the question and explain any fallback. Explicit user and repository requirements take precedence.
