---
description: DevCouncil navigation, and the task loop when you want it
trigger: always_on
---

# DevCouncil

Navigate with DevMap before reading or grepping: `devmap_explore`, `devmap_search`, `devmap_ask_evidence` (a behaviour whose name you do not know: files, source and tests in one answer), `devmap_impact`, `devmap_trace`, `devmap_dead_symbols`, `devmap_affected_tests` — or the matching `devmap` CLI commands (use the `devmap` CLI for `devmap neighbors`, `devmap blast --since <rev>`, and `devmap suspects <symptom> --since <rev>`, or launch `devmap mcp --tools all` / `DEVMAP_MCP_TOOLS=all` for non-core MCP tools). On shared MCP servers (including `devmap_*`, `devcouncil_*`, and `waylode_codeintel_*`), always pass `repo_path` (the absolute repository root) and check `repository.root` in the envelope before trusting the answer. Run impact analysis before editing a symbol, and read `truncated` / `total` on every envelope before treating a list as complete. When DevMap cannot answer, record a gap with `devmap gap-record --tool <tool> --gap-id <id> --reason <why>` rather than switching to another index. It appends to `.devcouncil/codeintel/sessions/gaps.jsonl`; go through the command rather than writing that file, because the state directory is protected.

`.devcouncil/repo_map.json` is the file-level index (subsystems, entry_points, boundary_surfaces, critical_files).

## Product stack

DevCouncil is **components and modules** (`devmap`, `dcstore`, `dcverify`, `dcgrep`, and this host). **Manvi** wraps them into a coding-agent harness. Host apps such as **Waylode** (formerly GitPulse) use Manvi for policy, workbench and agent hosting, and DevCouncil components for code intelligence and related analysis. Take only the modules an app needs; update them independently.

## Tasks and gates are opt-in

DevCouncil host hooks are retired, so **interactive Shell and Write need no task lease**. Do not claim "Shell is gated", and do not check out a task in order to run a command. Use the `devcouncil_*` MCP tools when you actually want task state, scope or verification — and prefer them over guessing it. When one of them errors or times out, `dev tool call <same name> --args '<same JSON>'` answers it from the shell with the same text; say that you fell back. A host that uses MCP policy must honor its results. The `--write-gate` flag has been removed rather than kept as a refusal, and `integrations.<host>.write_gate` is no longer read: both named a pre-tool-use write gate that only the retired hooks ever installed. A copy left in an existing `config.yaml` is inert.

Engineering skills live under `.agents/skills` (`devcouncil skills scaffold`).

## Agents

The session agent `devcouncil` delegates file-changing work to `devcouncil-implementer`, diff review to `devcouncil-reviewer`, and gap reporting to `devcouncil-verifier`. Delegate review and verification so they do not share the implementer's context.
