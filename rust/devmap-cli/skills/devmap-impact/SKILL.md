---
name: devmap-impact
description: Use DevMap before changing code to identify callers, dependencies, candidate
  tests, and the limits of blast-radius evidence.
---

# Impact analysis with DevMap

Query directly first with `--root <absolute repo path>`. Use `devmap status --summary` (< 2 KiB) for quick index checks, run `devmap paths --json` only when resolving an unfamiliar checkout's `repo_map` path (do not assume `.devcouncil` rather than `.devmap`), and reserve `devmap status --json` (~27 KB) for on-demand diagnostics when investigating a missing, stale, or partially parsed index (in Code Mode pick `query_ready`, `is_fresh`, `rebuild_required`, `schema_outdated`, and `degraded_reason`). Rebuild with `devmap build --manifest` when needed and authorized.

Lead with the CLI: `devmap <cmd> … --json --root <absolute repo path>` works in any host and reads this checkout's own store. The `devmap_*` MCP tools named below are the alternative when the MCP server is connected and targets this checkout; on those calls (and `waylode_codeintel_*` (or the old `gitpulse_codeintel_*`)) always pass `repo_path` (the absolute repository path) and check `repository.root` in the envelope before trusting the answer — Cursor shares one `devmap mcp` process across tabs. A host need not expose every CLI capability or MCP tool; check `devmap --help` and the tool schemas.

1. Run `devmap impact <target> --json` (MCP `devmap_impact`) on the exact symbol or file, or `devmap blast --since <rev> --json` (CLI by default; MCP `devmap_blast` requires `--tools all`) for the blast radius of recent git changes.
2. Inspect direct callers first, then transitive paths. Explain what may change; a dependency does not by itself prove a break.
3. Run `devmap affected <target> --json` (MCP `devmap_affected_tests`) to locate candidate tests and inspect their assertions. These are graph-reachable tests, not a coverage guarantee.
4. Use `devmap preview --file <file> --content <path|->` (CLI by default; MCP `devmap_preview` requires `--tools all`; check `devmap preview --help` for installed syntax) to check proposed source when useful.
5. Review `git diff` against the intended scope and run relevant tests plus required repository checks.

Read `shown`, `total`, `truncated`, `walk_incomplete`, and `unresolved_namesakes`. Never turn an incomplete or unavailable answer into a zero-risk verdict. For capabilities not exposed by this host, state the gap and use source inspection or an available fallback; follow user and repository requirements.
