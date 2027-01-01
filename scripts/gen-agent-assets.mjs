#!/usr/bin/env node
/**
 * Deterministic generator for agent-facing skills, host rules, and static MCP configs.
 *
 * Canonical sources of truth:
 *   - protocols/devmap/tools.v1.json                  (DevMap MCP tools, CLI fallbacks, profiles)
 *   - backend/go_orchestrator/dc/toolspecs.go         (DevCouncil MCP tools)
 *   - agents/rules/devcouncil.template.md             (Shared Cursor + Antigravity host rule body)
 *
 * Generated targets:
 *   - agents/antigravity/rule.md
 *   - backend/go_orchestrator/devcouncil/agents/library/rules/devcouncil.md
 *   - backend/go_orchestrator/devcouncil/integrate/integrate.go (cursorRule constant)
 *   - rust/devmap-cli/skills/devmap/SKILL.md
 *   - rust/devmap-cli/skills/devmap-debugging/SKILL.md
 *   - rust/devmap-cli/skills/devmap-exploring/SKILL.md
 *   - rust/devmap-cli/skills/devmap-impact/SKILL.md
 *   - rust/devmap-cli/skills/devmap-refactoring/SKILL.md
 *   - antigravity/config/mcp_config.json
 *   - antigravity/config/mcp_config.yaml
 *   - antigravity/config/agent_config.py (DEVCOUNCIL_TOOLS and DEVMAP_TOOLS lists)
 *   - backend/go_orchestrator/devcouncil/skills/library/devcouncil.md (MCP tools roster)
 *
 * Usage:
 *   node scripts/gen-agent-assets.mjs           # write all generated targets
 *   node scripts/gen-agent-assets.mjs --check   # fail with exit 1 if any target drifted
 *   node scripts/gen-agent-assets.mjs --list    # list all generated targets
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..");

export const DEVMAP_MANIFEST_REL = path.join("protocols", "devmap", "tools.v1.json");
export const DEVCOUNCIL_TOOLSPECS_REL = path.join(
  "backend",
  "go_orchestrator",
  "dc",
  "toolspecs.go",
);
export const HOST_RULE_TEMPLATE_REL = path.join("agents", "rules", "devcouncil.template.md");

export const ANTIGRAVITY_RULE_REL = path.join("agents", "antigravity", "rule.md");
export const ANTIGRAVITY_LIBRARY_RULE_REL = path.join(
  "backend",
  "go_orchestrator",
  "devcouncil",
  "agents",
  "library",
  "rules",
  "devcouncil.md",
);
export const INTEGRATE_GO_REL = path.join(
  "backend",
  "go_orchestrator",
  "devcouncil",
  "integrate",
  "integrate.go",
);
export const ANTIGRAVITY_MCP_JSON_REL = path.join("antigravity", "config", "mcp_config.json");
export const ANTIGRAVITY_MCP_YAML_REL = path.join("antigravity", "config", "mcp_config.yaml");
export const ANTIGRAVITY_AGENT_CONFIG_PY_REL = path.join(
  "antigravity",
  "config",
  "agent_config.py",
);
export const DEVCOUNCIL_SKILL_REL = path.join(
  "backend",
  "go_orchestrator",
  "devcouncil",
  "skills",
  "library",
  "devcouncil.md",
);

export const DEVMAP_SKILLS_REL = {
  devmap: path.join("rust", "devmap-cli", "skills", "devmap", "SKILL.md"),
  debugging: path.join("rust", "devmap-cli", "skills", "devmap-debugging", "SKILL.md"),
  exploring: path.join("rust", "devmap-cli", "skills", "devmap-exploring", "SKILL.md"),
  impact: path.join("rust", "devmap-cli", "skills", "devmap-impact", "SKILL.md"),
  refactoring: path.join("rust", "devmap-cli", "skills", "devmap-refactoring", "SKILL.md"),
};

export class AssetGenError extends Error {}

/** Reads and validates protocols/devmap/tools.v1.json. */
export function loadDevmapManifest(root = repoRoot) {
  const full = path.join(root, DEVMAP_MANIFEST_REL);
  if (!existsSync(full)) {
    throw new AssetGenError(`missing canonical DevMap manifest: ${DEVMAP_MANIFEST_REL}`);
  }
  const manifest = JSON.parse(readFileSync(full, "utf8"));
  if (!Array.isArray(manifest.tools) || manifest.tools.length === 0) {
    throw new AssetGenError(`${DEVMAP_MANIFEST_REL}: tools array is empty or missing`);
  }
  if (!Array.isArray(manifest.guide_recommended) || manifest.guide_recommended.length === 0) {
    throw new AssetGenError(`${DEVMAP_MANIFEST_REL}: guide_recommended array is empty or missing`);
  }
  return manifest;
}

/** Parses canonical devcouncil_* tool names in declaration order from dc/toolspecs.go. */
export function loadDevcouncilToolNames(root = repoRoot) {
  const full = path.join(root, DEVCOUNCIL_TOOLSPECS_REL);
  if (!existsSync(full)) {
    throw new AssetGenError(`missing canonical DevCouncil toolspecs: ${DEVCOUNCIL_TOOLSPECS_REL}`);
  }
  const source = readFileSync(full, "utf8");
  const start = source.indexOf("var canonicalSharedTools = []SharedToolSpec{");
  if (start === -1) {
    throw new AssetGenError(
      `${DEVCOUNCIL_TOOLSPECS_REL}: could not find canonicalSharedTools declaration`,
    );
  }
  const end = source.indexOf("\n}\n", start);
  if (end === -1) {
    throw new AssetGenError(
      `${DEVCOUNCIL_TOOLSPECS_REL}: unterminated canonicalSharedTools block`,
    );
  }
  const block = source.slice(start, end);
  const names = [];
  const re = /Name:\s*"(devcouncil_[a-z0-9_]+)"/g;
  let match;
  while ((match = re.exec(block)) !== null) {
    names.push(match[1]);
  }
  if (names.length === 0) {
    throw new AssetGenError(`${DEVCOUNCIL_TOOLSPECS_REL}: no devcouncil_* tools parsed`);
  }
  const unique = new Set(names);
  if (unique.size !== names.length) {
    throw new AssetGenError(`${DEVCOUNCIL_TOOLSPECS_REL}: duplicate tool names found`);
  }
  return names;
}

function toolByName(manifest, name) {
  const entry = manifest.tools.find((t) => t.name === name);
  if (!entry) {
    throw new AssetGenError(`${DEVMAP_MANIFEST_REL}: required tool '${name}' not found`);
  }
  return entry;
}

function cliJson(entry) {
  if (entry.cli.includes("|") || entry.cli.includes("--json")) {
    return entry.cli;
  }
  return `${entry.cli} --json`;
}

function numberWord(n) {
  const words = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
  ];
  return words[n] ?? String(n);
}

/** Renders the shared host-rule body and host-specific frontmatter. */
export function renderHostRule(template, manifest, host) {
  const guideTools = manifest.guide_recommended
    .map((name) => {
      toolByName(manifest, name);
      if (name === "devmap_ask_evidence") {
        return "`devmap_ask_evidence` (a behaviour whose name you do not know: files, source and tests in one answer)";
      }
      return `\`${name}\``;
    })
    .join(", ");

  const isCursor = host === "cursor";
  const isAntigravity = host === "antigravity";
  if (!isCursor && !isAntigravity) {
    throw new AssetGenError(`unsupported host for host rule: ${host}`);
  }

  const frontmatter = isCursor
    ? [
        "---",
        "description: DevCouncil navigation, and the task loop when you want it",
        "alwaysApply: true",
        "---",
      ].join("\n")
    : [
        "---",
        "description: DevCouncil navigation, and the task loop when you want it",
        "trigger: always_on",
        "---",
      ].join("\n");

  const skillsNote = isCursor
    ? "Engineering skills live under `.cursor/skills/` and `.claude/skills/` (`devcouncil skills scaffold`)."
    : "Engineering skills live under `.agents/skills` (`devcouncil skills scaffold`).";

  const agentsSection = isAntigravity
    ? [
        "",
        "## Agents",
        "",
        "The session agent `devcouncil` delegates file-changing work to `devcouncil-implementer`, diff review to `devcouncil-reviewer`, and gap reporting to `devcouncil-verifier`. Delegate review and verification so they do not share the implementer's context.",
      ].join("\n")
    : "";

  const body = template
    .replace("{{GUIDE_TOOLS}}", guideTools)
    .replace("{{SKILLS_NOTE}}", skillsNote)
    .replace("{{AGENTS_SECTION}}", agentsSection)
    .trimEnd();

  return `${frontmatter}\n\n${body}\n`;
}

/** Formats a string as a gofmt-clean Go raw+backtick string expression. */
export function formatGoBacktickString(value) {
  const parts = value.split("`");
  const tokens = [];
  for (let i = 0; i < parts.length; i += 1) {
    if (i % 2 === 0) {
      tokens.push(`\`${parts[i]}\``);
    } else {
      tokens.push(`"\`${parts[i]}\`"`);
    }
  }
  return tokens.join(" + ");
}

/** Updates the `const cursorRule = ...` declaration inside integrate.go. */
export function renderIntegrateGo(existingGo, cursorRuleText) {
  const startRe = /^const cursorRule = /m;
  const startMatch = startRe.exec(existingGo);
  if (!startMatch) {
    throw new AssetGenError(`${INTEGRATE_GO_REL}: could not find 'const cursorRule = '`);
  }
  const startIdx = startMatch.index;
  // Find the next top-level comment or declaration after cursorRule.
  const nextMarker = "\n// Run configures one host.";
  const endIdx = existingGo.indexOf(nextMarker, startIdx);
  if (endIdx === -1) {
    throw new AssetGenError(
      `${INTEGRATE_GO_REL}: could not find end of cursorRule before '// Run configures one host.'`,
    );
  }
  const replacement = `const cursorRule = ${formatGoBacktickString(cursorRuleText)}\n`;
  return existingGo.slice(0, startIdx) + replacement + existingGo.slice(endIdx);
}

const COMPACT_PREFLIGHT =
  "Query directly first with `--root <absolute repo path>`. Use `devmap status --summary` (< 2 KiB) for quick index checks, run `devmap paths --json` only when resolving an unfamiliar checkout's `repo_map` path (do not assume `.devcouncil` rather than `.devmap`), and reserve `devmap status --json` (~27 KB) for on-demand diagnostics when investigating a missing, stale, or partially parsed index (in Code Mode pick `query_ready`, `is_fresh`, `rebuild_required`, `schema_outdated`, and `degraded_reason`). Rebuild with `devmap build --manifest` when needed and authorized.";

const SHARED_CLI_MCP_LEAD =
  "Lead with the CLI: `devmap <cmd> … --json --root <absolute repo path>` works in any host and reads this checkout's own store. The `devmap_*` MCP tools named below are the alternative when the MCP server is connected and targets this checkout; on those calls (and `waylode_codeintel_*` (or the old `gitpulse_codeintel_*`)) always pass `repo_path` (the absolute repository path) and check `repository.root` in the envelope before trusting the answer — Cursor shares one `devmap mcp` process across tabs. A host need not expose every CLI capability or MCP tool; check `devmap --help` and the tool schemas.";

/** Descriptions for the primary DevMap skill routing table, keyed by manifest tool name. */
const SKILL_TABLE_ROWS = [
  ["devmap_explore", "Definition, callers, and callees"],
  ["devmap_search", "Find a symbol name"],
  ["devmap_ask_evidence", "Where a behaviour lives, with source and tests"],
  ["devmap_literals", "Find literal strings, error messages, or config keys"],
  ["devmap_dependencies", "Dependencies"],
  ["devmap_impact", "Blast radius of a symbol or file"],
  ["devmap_trace", "Call chain"],
  ["devmap_affected_tests", "Candidate tests"],
  ["devmap_suspects", "Rank recent commits suspected of a regression"],
  ["devmap_blast", "Blast radius of recent git changes"],
  ["devmap_architecture", "Subsystem architecture and layer boundaries"],
  ["devmap_diagnostics", "Unified structural diagnostics (dead, clones, health)"],
  ["devmap_dead_symbols", "Dead-code candidates"],
  ["devmap_clones", "Duplicate / clone clusters"],
  ["devmap_doc_drift", "Docs that name code which moved or is gone"],
  ["devmap_preview", "Proposed edit"],
];

/** Renders all five rust/devmap-cli/skills/<name>/SKILL.md files from tools.v1.json. */
export function renderDevmapSkills(manifest) {
  const coreTools = manifest.tools
    .filter((t) => Array.isArray(t.profiles) && t.profiles.includes("core"))
    .map((t) => t.name);

  const coreList = coreTools.map((n) => `\`${n}\``).join(", ");

  const coreSet = new Set(coreTools);
  const mcpRef = (entry) =>
    coreSet.has(entry.name)
      ? `MCP \`${entry.name}\``
      : `CLI by default; MCP \`${entry.name}\` requires \`--tools all\``;

  // Include every curated row plus any additional core tool added to the manifest.
  const included = new Set();
  const rows = [];
  for (const [name, question] of SKILL_TABLE_ROWS) {
    const entry = toolByName(manifest, name);
    included.add(name);
    const cliCol =
      name === "devmap_preview"
        ? `\`${cliJson(entry)}\` (or \`devmap preview --help\` for installed syntax)`
        : `\`${cliJson(entry)}\``;
    const mcpCol = coreSet.has(name)
      ? `\`${entry.name}\``
      : `CLI only by default (\`${entry.name}\` requires \`--tools all\`)`;
    rows.push(`| ${question} | ${cliCol} | ${mcpCol} |`);
  }
  for (const name of coreTools) {
    if (included.has(name)) continue;
    const entry = toolByName(manifest, name);
    const cliCol =
      name === "devmap_status"
        ? `\`devmap status --summary\` (< 2 KiB, quick check) or \`${cliJson(entry)}\` (~27 KB, full diagnostics)`
        : `\`${cliJson(entry)}\``;
    rows.push(`| ${entry.ipc_cmd} | ${cliCol} | \`${entry.name}\` |`);
  }

  const tSearch = toolByName(manifest, "devmap_search");
  const tExplore = toolByName(manifest, "devmap_explore");
  const tAskEvidence = toolByName(manifest, "devmap_ask_evidence");
  const tLiterals = toolByName(manifest, "devmap_literals");
  const tTrace = toolByName(manifest, "devmap_trace");
  const tImpact = toolByName(manifest, "devmap_impact");
  const tAffected = toolByName(manifest, "devmap_affected_tests");
  const tSuspects = toolByName(manifest, "devmap_suspects");
  const tBlast = toolByName(manifest, "devmap_blast");
  const tArchitecture = toolByName(manifest, "devmap_architecture");
  const tPreview = toolByName(manifest, "devmap_preview");
  const tDead = toolByName(manifest, "devmap_dead_symbols");
  const tClones = toolByName(manifest, "devmap_clones");

  const devmapSkill = `---
name: devmap
description: Use DevMap first for code navigation, callers, blast radius, traces,
  dead code, and code structure. Report incomplete evidence and use a justified fallback
  when necessary.
---

# Code navigation with DevMap

${COMPACT_PREFLIGHT}

${SHARED_CLI_MCP_LEAD} Both standalone \`devmap mcp\` and the Dev Map plugin default to the ${coreTools.length} \`core\` MCP tools (${coreList}, \`DEVMAP_MCP_TOOLS=core\`); use the CLI column for the rest, or launch \`devmap mcp --tools all\` (\`DEVMAP_MCP_TOOLS=all\`) to expose all MCP tools.

| Question | CLI | DevMap MCP, when available |
|---|---|---|
${rows.join("\n")}

Read \`available\` or \`resolution\`, \`reason\`, \`shown\`, \`total\`, \`truncated\`, \`walk_incomplete\`, and \`unresolved_namesakes\` wherever present. Dead rows carry their own confidence. 0.9 means no inbound evidence *and* the symbol's language has earned the confident tier against a labelled fixture and a labelled corpus record; any other language's would-be 0.9 row comes back at 0.4 with \`confident_tier_unproven\`. Rows at 0.4 are unconfirmed — \`only_ambiguous_callers\`, unresolved namesake, coverage-capped, \`confident_tier_unproven\`, \`external_supertype\` (a method on a class inheriting from a library type whose contract DevMap does not know, which may call it by name), \`object_literal_member\` (reached through the object, by key), or \`exported_unreferenced\` (an export the manifest or the language proves module-private) — and carry \`evidence\` with the unbound-site count and the first \`first_path:first_line\` to check. \`excluded\` counts, per language, the uncalled symbols never examined (\`not_examined\` for visibility, \`exempt\` by reason): an empty or short list over a mostly-exported corpus is not "no dead code". \`NoNamesake\` is an explained ledger gap, not a dead finding. A partial walk can omit callers even when \`truncated\` is false. An evidence pack's \`related_tests\` and \`role\` come from call edges and test-runner annotations, not from running anything. Candidate tests are not measured test coverage; direct callers may be affected, not necessarily broken. Check source and actual tests before claiming a cause or safe deletion.

## Code Mode (hosts with a JavaScript REPL tool)

Where the agent writes JavaScript in a REPL (Claude Code's Code Mode), call the CLI as \`$\` shell commands, fan independent queries out with \`Promise.all\`, and return only what you need to read. \`$\` passes an array value as separate arguments. Both answers carry \`total\`, \`truncated\` and \`walk_incomplete\`; return them with the rows — \`total\` is what shows that a sliced list is a sample. Use \`devmap status --summary\` (< 2 KiB) for quick index checks; \`devmap status --json\` is large (about 27 KB), so call it only on demand for deep diagnostics and pick the fields you need (\`query_ready\`, \`is_fresh\`, \`rebuild_required\`, \`schema_outdated\`, \`degraded_reason\`) instead of returning it whole.

\`\`\`js
const R = '/abs/repo';
const q = (args) => $\`devmap \${args} --json --root \${R}\`.json();
const [imp, aff] = await Promise.all([q(['impact', 'Sym']), q(['affected', 'Sym'])]);
({
  impact: imp.items?.slice(0, 20),
  tests: aff.tests?.items,
  total: [imp.total, aff.tests?.total],
  truncated: [imp.truncated, aff.tests?.truncated],
  walk_incomplete: [imp.walk_incomplete, aff.tests?.walk_incomplete],
})
\`\`\`

Without Code Mode, run the same commands one at a time.

Prefer DevMap for the questions it can answer. If a required capability is absent, the index is unusable, or the answer is materially incomplete, state the specific limitation and use direct source inspection. Do not run a second index routinely. Follow explicit user and repository requirements. Check \`devmap --help\` and connected tool schemas before declaring a capability absent; CLI and MCP capabilities differ.

Report gaps in the task's audit or response. Record each with \`devmap gap-record --tool <tool> --gap-id <id> --reason <why>\`, which appends to the ledger \`devmap session-report\` reads; never write that file directly. Beyond that command, a skill does not authorize creating telemetry files, starting watchers, rebuilding repeatedly, or changing another host's configuration.
`;

  const debuggingSkill = `---
name: devmap-debugging
description: Use DevMap when tracing a bug, locating an error source, or investigating
  why code fails.
---

# Debugging with DevMap

${COMPACT_PREFLIGHT}

${SHARED_CLI_MCP_LEAD}

1. Reproduce the symptom with a bounded command or existing test and record the actual failure.
2. Use \`${cliJson(tSearch)}\` (${mcpRef(tSearch)}) and \`${cliJson(tExplore)}\` (${mcpRef(tExplore)}) to locate suspect symbols and callers. When the symptom names a behaviour rather than a symbol, \`${cliJson(tAskEvidence)}\` (${mcpRef(tAskEvidence)}) returns the likely code with its source and the tests that reach it. For literal error text or config keys that are not symbols, run \`${cliJson(tLiterals)}\` (${mcpRef(tLiterals)}) before grepping source.
3. Use \`${cliJson(tTrace)}\` (${mcpRef(tTrace)}) when the call chain is the question. Confirm execution through call sites, logs, or instrumentation.
4. Challenge the diagnosis, then add a regression that fails before the fix.
5. Run \`${cliJson(tImpact)}\` (${mcpRef(tImpact)}) before editing and \`${cliJson(tAffected)}\` (${mcpRef(tAffected)}) for candidate tests; include the repository's required checks.

For a recent regression, start with \`${cliJson(tSuspects)}\` (${mcpRef(tSuspects)}) and \`${cliJson(tBlast)}\` (${mcpRef(tBlast)}) before falling back to raw \`git diff\` and \`git log\`. Read \`shown\`, \`total\`, \`truncated\`, \`walk_incomplete\`, and \`unresolved_namesakes\`; an unresolved dynamic call or namesake is an evidence gap. If DevMap cannot answer a required question, state why and use source inspection or an available fallback. Explicit user and repository requirements take precedence.
`;

  const exploringSkill = `---
name: devmap-exploring
description: Use DevMap to explain code structure, architecture, callers, and execution
  paths.
---

# Exploring with DevMap

${COMPACT_PREFLIGHT}

${SHARED_CLI_MCP_LEAD}

1. When you know the behaviour but not the name, run \`${cliJson(tAskEvidence)}\` (${mcpRef(tAskEvidence)}): ranked files with their source, the call edges between the hits, and the tests that reach them. Read its source before opening the same files again.
2. Run \`${cliJson(tExplore)}\` (${mcpRef(tExplore)}) for definitions, callers, callees, and blast radius, or \`${cliJson(tLiterals)}\` (${mcpRef(tLiterals)}) for literal strings and error keys.
3. Use \`${cliJson(tTrace)}\` (${mcpRef(tTrace)}) for a specific entry-to-symbol path and \`${cliJson(tArchitecture)}\` (${mcpRef(tArchitecture)}) for subsystem boundaries.
4. Use the resolved map's subsystems, entry points, and critical files for ownership.
5. Confirm the explanation against source and call sites. Graph paths describe static relationships, not proof that a path executed.

Read \`shown\`, \`total\`, \`truncated\`, \`walk_incomplete\`, and \`unresolved_namesakes\`. Increase query bounds only within supported limits. When DevMap cannot answer, explain the limitation and use source inspection or a suitable available fallback, subject to user and repository instructions.
`;

  const impactSkill = `---
name: devmap-impact
description: Use DevMap before changing code to identify callers, dependencies, candidate
  tests, and the limits of blast-radius evidence.
---

# Impact analysis with DevMap

${COMPACT_PREFLIGHT}

${SHARED_CLI_MCP_LEAD}

1. Run \`${cliJson(tImpact)}\` (${mcpRef(tImpact)}) on the exact symbol or file, or \`${cliJson(tBlast)}\` (${mcpRef(tBlast)}) for the blast radius of recent git changes.
2. Inspect direct callers first, then transitive paths. Explain what may change; a dependency does not by itself prove a break.
3. Run \`${cliJson(tAffected)}\` (${mcpRef(tAffected)}) to locate candidate tests and inspect their assertions. These are graph-reachable tests, not a coverage guarantee.
4. Use \`${cliJson(tPreview)}\` (${mcpRef(tPreview)}; check \`devmap preview --help\` for installed syntax) to check proposed source when useful.
5. Review \`git diff\` against the intended scope and run relevant tests plus required repository checks.

Read \`shown\`, \`total\`, \`truncated\`, \`walk_incomplete\`, and \`unresolved_namesakes\`. Never turn an incomplete or unavailable answer into a zero-risk verdict. For capabilities not exposed by this host, state the gap and use source inspection or an available fallback; follow user and repository requirements.
`;

  const refactoringSkill = `---
name: devmap-refactoring
description: Use DevMap to plan and verify renames, extractions, moves, splits, and
  structural code changes.
---

# Refactoring with DevMap

${COMPACT_PREFLIGHT}

${SHARED_CLI_MCP_LEAD}

1. Explore and assess impact with \`${cliJson(tExplore)}\` (${mcpRef(tExplore)}) and \`${cliJson(tImpact)}\` (${mcpRef(tImpact)}).
2. Find all references using \`${cliJson(tSearch)}\` (${mcpRef(tSearch)}), \`${cliJson(tLiterals)}\` (${mcpRef(tLiterals)}), and direct source inspection, including registries, generated bindings, and dynamic calls the graph may miss.
3. Use \`${cliJson(tPreview)}\` (${mcpRef(tPreview)}) where supported, and check \`${cliJson(tDead)}\` (${mcpRef(tDead)}) / \`${cliJson(tClones)}\` (${mcpRef(tClones)}) when retiring or consolidating code. Do not invent a graph-coordinated rename command; use language tooling or a suitable available fallback when required.
4. Inspect the resolved map's unwired candidates before adding a module, and verify its real callers after the edit.
5. Review the complete diff and run candidate tests from \`${cliJson(tAffected)}\` (${mcpRef(tAffected)}) plus the repository's required checks.

Read \`shown\`, \`total\`, \`truncated\`, \`walk_incomplete\`, and \`unresolved_namesakes\`; say which references remain unverified. Prefer DevMap where it answers the question and explain any fallback. Explicit user and repository requirements take precedence.
`;

  return {
    [DEVMAP_SKILLS_REL.devmap]: devmapSkill,
    [DEVMAP_SKILLS_REL.debugging]: debuggingSkill,
    [DEVMAP_SKILLS_REL.exploring]: exploringSkill,
    [DEVMAP_SKILLS_REL.impact]: impactSkill,
    [DEVMAP_SKILLS_REL.refactoring]: refactoringSkill,
  };
}

/** Updates tool lists in antigravity/config/mcp_config.json from canonical manifests. */
export function renderAntigravityMcpJson(existingJsonText, devmapTools, devcouncilTools) {
  const doc = JSON.parse(existingJsonText);
  if (!doc?.mcpServers?.devcouncil || !doc?.mcpServers?.devmap) {
    throw new AssetGenError(
      `${ANTIGRAVITY_MCP_JSON_REL}: missing mcpServers.devcouncil or mcpServers.devmap`,
    );
  }
  doc.mcpServers.devcouncil.tools = [...devcouncilTools];
  doc.mcpServers.devmap.tools = [...devmapTools];
  return `${JSON.stringify(doc, null, 2)}\n`;
}

/** Replaces a YAML server's `tools:` list under `mcpServers:` deterministically. */
export function replaceYamlServerTools(yamlText, serverKey, tools) {
  const lines = yamlText.split("\n");
  let inServer = false;
  let toolsLine = -1;
  let endLine = -1;

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    if (line.startsWith(`  ${serverKey}:`)) {
      inServer = true;
      continue;
    }
    if (inServer && line.startsWith("  ") && !line.startsWith("    ") && line.trim() !== "") {
      break;
    }
    if (inServer && line.trim() === "tools:") {
      toolsLine = i;
      endLine = i + 1;
      while (endLine < lines.length && /^\s*-\s+/.test(lines[endLine])) {
        endLine += 1;
      }
      break;
    }
  }
  if (toolsLine === -1) {
    throw new AssetGenError(
      `${ANTIGRAVITY_MCP_YAML_REL}: could not find tools list for server '${serverKey}'`,
    );
  }
  const rendered = tools.map((t) => `      - ${t}`);
  return [...lines.slice(0, toolsLine + 1), ...rendered, ...lines.slice(endLine)].join("\n");
}

/** Replaces a Python list assignment (`NAME = [...]`) in agent_config.py. */
export function replacePythonList(pyText, varName, items, commentLine = null) {
  const re = new RegExp(`^(${varName}\\s*=\\s*\\[)[\\s\\S]*?(^\\])`, "m");
  if (!re.test(pyText)) {
    throw new AssetGenError(`${ANTIGRAVITY_AGENT_CONFIG_PY_REL}: could not find ${varName} = [...]`);
  }
  const body = items.map((item) => `    "${item}",`).join("\n");
  let out = pyText.replace(re, `${varName} = [\n${body}\n]`);
  if (commentLine) {
    out = out.replace(
      /^# (?:Full|Core) \d+-tool .*?surface published by `devmap mcp` \(rust\/devmap-serve\/src\/mcp\.rs[^)]*\)\.$/m,
      commentLine,
    );
  }
  return out;
}

const DEVCOUNCIL_TOOL_ROLES = {
  devcouncil_next_task: "task",
  devcouncil_checkout_task: "task",
  devcouncil_renew_lease: "task",
  devcouncil_release_task: "task",
  devcouncil_get_diff: "inspection",
  devcouncil_get_gaps: "inspection",
  devcouncil_policy_check_write: "policy",
  devcouncil_policy_check_command: "policy",
  devcouncil_verify_task: "verification",
};

/** Renders the `## MCP tools (by role)` section of devcouncil.md from dc/toolspecs.go. */
export function renderDevcouncilSkill(existingMd, devcouncilTools) {
  const heading = "## MCP tools (by role)";
  const nextHeading = "## Subagents";
  const startIdx = existingMd.indexOf(heading);
  const endIdx = existingMd.indexOf(nextHeading);
  if (startIdx === -1 || endIdx === -1 || endIdx <= startIdx) {
    throw new AssetGenError(
      `${DEVCOUNCIL_SKILL_REL}: could not find '${heading}' .. '${nextHeading}' section`,
    );
  }

  const byRole = { task: [], inspection: [], policy: [], verification: [], other: [] };
  for (const name of devcouncilTools) {
    const role = DEVCOUNCIL_TOOL_ROLES[name] ?? "other";
    byRole[role].push(name);
  }
  // Keep task loop order readable when all four standard tools are present.
  const taskOrder = [
    "devcouncil_next_task",
    "devcouncil_checkout_task",
    "devcouncil_renew_lease",
    "devcouncil_release_task",
  ];
  byRole.task.sort((a, b) => {
    const ia = taskOrder.indexOf(a);
    const ib = taskOrder.indexOf(b);
    return (ia === -1 ? 999 : ia) - (ib === -1 ? 999 : ib);
  });

  const backtick = (list) => list.map((n) => `\`${n}\``).join(", ");
  const lines = [
    heading,
    "",
    `This host serves exactly ${numberWord(devcouncilTools.length)} (${devcouncilTools.length}) tools; \`tools/list\` is generated from`,
    "`dc/toolspecs.go` (via `devcouncil/registry.go`'s `toolSpecs()`), so it can report no others.",
    "Every tool accepts an optional `repo_path` (alias `root`) argument naming the",
    "absolute repository path so a single global `devcouncil mcp` server can serve",
    "multiple repositories.",
    "",
    `**Task loop:** ${backtick(byRole.task)}`,
    "",
    `**Inspection:** ${backtick(byRole.inspection)}`,
    "",
    `**Policy:** ${backtick(byRole.policy)} — preflight checks that answer whether a`,
    "write or shell command would be allowed; they do not perform the write or run the command",
    "",
    "Pass `task_id` (and `operation`: `create`, `modify` or `delete` for writes) to have the path",
    "or command judged against that task's planned scope. Without `task_id` the answer stops at",
    "`task.absent` after the secret, restricted, outside-root, and hard-safety rules.",
    "",
    `**Verification:** ${backtick(byRole.verification)} (a lease is required in \`enforce\` mode)`,
  ];

  if (byRole.other.length > 0) {
    lines.push("", `**Additional:** ${backtick(byRole.other)}`);
  }

  lines.push(
    "",
    "Nothing else is served. Read files and run commands with your host's own tools,",
    "read persisted state from `.devcouncil/` or `dev verify TASK-ID --json`, and take",
    "`next_actions` from the `devcouncil_verify_task` result.",
    "",
    "",
  );

  return existingMd.slice(0, startIdx) + lines.join("\n") + existingMd.slice(endIdx);
}

/** Computes every generated artifact without touching disk. */
export function plan(root = repoRoot) {
  const manifest = loadDevmapManifest(root);
  const devcouncilTools = loadDevcouncilToolNames(root);
  const devmapCoreTools = manifest.tools
    .filter((t) => Array.isArray(t.profiles) && t.profiles.includes("core"))
    .map((t) => t.name);

  const templatePath = path.join(root, HOST_RULE_TEMPLATE_REL);
  if (!existsSync(templatePath)) {
    throw new AssetGenError(`missing canonical host-rule template: ${HOST_RULE_TEMPLATE_REL}`);
  }
  const hostRuleTemplate = readFileSync(templatePath, "utf8");

  const antigravityRule = renderHostRule(hostRuleTemplate, manifest, "antigravity");
  const cursorRule = renderHostRule(hostRuleTemplate, manifest, "cursor");

  const outputs = [
    { relative: ANTIGRAVITY_RULE_REL, contents: antigravityRule },
    { relative: ANTIGRAVITY_LIBRARY_RULE_REL, contents: antigravityRule },
  ];

  const integrateGoPath = path.join(root, INTEGRATE_GO_REL);
  if (!existsSync(integrateGoPath)) {
    throw new AssetGenError(`missing Go integrate source: ${INTEGRATE_GO_REL}`);
  }
  outputs.push({
    relative: INTEGRATE_GO_REL,
    contents: renderIntegrateGo(readFileSync(integrateGoPath, "utf8"), cursorRule),
  });

  const skills = renderDevmapSkills(manifest);
  for (const [relative, contents] of Object.entries(skills)) {
    outputs.push({ relative, contents });
  }

  const mcpJsonPath = path.join(root, ANTIGRAVITY_MCP_JSON_REL);
  if (!existsSync(mcpJsonPath)) {
    throw new AssetGenError(`missing Antigravity MCP JSON: ${ANTIGRAVITY_MCP_JSON_REL}`);
  }
  outputs.push({
    relative: ANTIGRAVITY_MCP_JSON_REL,
    contents: renderAntigravityMcpJson(
      readFileSync(mcpJsonPath, "utf8"),
      devmapCoreTools,
      devcouncilTools,
    ),
  });

  const mcpYamlPath = path.join(root, ANTIGRAVITY_MCP_YAML_REL);
  if (existsSync(mcpYamlPath)) {
    let yaml = readFileSync(mcpYamlPath, "utf8");
    yaml = replaceYamlServerTools(yaml, "devcouncil", devcouncilTools);
    yaml = replaceYamlServerTools(yaml, "devmap", devmapCoreTools);
    outputs.push({ relative: ANTIGRAVITY_MCP_YAML_REL, contents: yaml });
  }

  const agentConfigPyPath = path.join(root, ANTIGRAVITY_AGENT_CONFIG_PY_REL);
  if (existsSync(agentConfigPyPath)) {
    let py = readFileSync(agentConfigPyPath, "utf8");
    py = replacePythonList(py, "DEVCOUNCIL_TOOLS", devcouncilTools);
    py = replacePythonList(
      py,
      "DEVMAP_TOOLS",
      devmapCoreTools,
      `# Core ${devmapCoreTools.length}-tool default surface published by \`devmap mcp\` (rust/devmap-serve/src/mcp.rs; pass \`--tools all\` or \`DEVMAP_MCP_TOOLS=all\` for all ${manifest.tools.length} tools).`,
    );
    outputs.push({ relative: ANTIGRAVITY_AGENT_CONFIG_PY_REL, contents: py });
  }

  const devcouncilSkillPath = path.join(root, DEVCOUNCIL_SKILL_REL);
  if (!existsSync(devcouncilSkillPath)) {
    throw new AssetGenError(`missing DevCouncil skill: ${DEVCOUNCIL_SKILL_REL}`);
  }
  outputs.push({
    relative: DEVCOUNCIL_SKILL_REL,
    contents: renderDevcouncilSkill(readFileSync(devcouncilSkillPath, "utf8"), devcouncilTools),
  });

  return { outputs };
}

/** Returns drifted or missing targets compared to disk. */
export function drift(root = repoRoot) {
  const { outputs } = plan(root);
  const changed = [];
  for (const output of outputs) {
    const absolute = path.join(root, output.relative);
    const actual = existsSync(absolute) ? readFileSync(absolute, "utf8") : null;
    if (actual !== output.contents) {
      changed.push({ relative: output.relative, missing: actual === null });
    }
  }
  return changed;
}

/** Writes all changed generated targets to disk. */
export function write(root = repoRoot) {
  const { outputs } = plan(root);
  const written = [];
  for (const output of outputs) {
    const absolute = path.join(root, output.relative);
    mkdirSync(path.dirname(absolute), { recursive: true });
    const actual = existsSync(absolute) ? readFileSync(absolute, "utf8") : null;
    if (actual === output.contents) continue;
    writeFileSync(absolute, output.contents);
    written.push(output.relative);
  }
  return written;
}

function main(argv) {
  const root = process.env.DEVCOUNCIL_ASSET_GEN_ROOT ?? repoRoot;
  try {
    if (argv.includes("--list")) {
      const { outputs } = plan(root);
      for (const output of outputs) console.log(output.relative);
      return 0;
    }
    if (argv.includes("--check")) {
      const changed = drift(root);
      if (changed.length === 0) {
        console.log("generated agent assets are in sync with canonical manifests");
        return 0;
      }
      for (const { relative, missing } of changed) {
        console.error(`${missing ? "missing" : "stale"}: ${relative}`);
      }
      console.error("\nRun `npm run assets:gen` to regenerate.");
      return 1;
    }
    const written = write(root);
    if (written.length === 0) console.log("generated agent assets already in sync");
    for (const relative of written) console.log(`wrote ${relative}`);
    return 0;
  } catch (error) {
    if (error instanceof AssetGenError) {
      console.error(`asset generation error: ${error.message}`);
      return 2;
    }
    throw error;
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exit(main(process.argv.slice(2)));
}
