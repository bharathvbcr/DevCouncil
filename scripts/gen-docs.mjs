#!/usr/bin/env node
/**
 * Deterministic documentation generator and freshness checker for DevCouncil.
 *
 * Reads live code registries directly from source files (no network, no
 * timestamps, normalized LF line endings) and renders marker-delimited
 * (`<!-- BEGIN GENERATED: <id> -->` ... `<!-- END GENERATED: <id> -->`)
 * sections in:
 *   - docs/cli-reference.md
 *   - docs/hero-loop.md
 *   - docs/project-status.md
 *   - docs/devmap/README.md
 *
 * Authoritative sources:
 *   - backend/go_orchestrator/cmd/devcouncil/main.go (`commands`)
 *   - backend/go_orchestrator/dc/toolspecs.go (`canonicalSharedTools` / `SharedToolSpecs()`)
 *   - rust/devmap-cli/src/cli.rs (`enum Commands` under `Cli`)
 *   - rust/devmap-serve/src/mcp.rs (`TOOLS` and `CORE_TOOL_NAMES`)
 *   - rust/devmap-store/src/schema.rs (`CURRENT_SCHEMA_VERSION`, `MIN_READER_SCHEMA_VERSION`)
 *   - rust/devmap-extract/src/cache.rs (`EXTRACTION_SCHEMA_VERSION`)
 *
 * Usage:
 *   node scripts/gen-docs.mjs          # regenerate docs in place
 *   node scripts/gen-docs.mjs --check  # exit 1 if any generated block differs
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { renderStackDocsForRoot, runStackDocsCli } from "./stack-docs.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const REPO_ROOT = path.resolve(__dirname, "..");

function readUtf8(filePath) {
  return fs.readFileSync(filePath, "utf8").replace(/\r\n/g, "\n");
}

export function escapeTableCell(text) {
  return String(text ?? "")
    .replace(/\r?\n/g, " ")
    .replace(/\\/g, "\\\\")
    .replace(/\|/g, "\\|")
    .replace(/\s+/g, " ")
    .trim();
}

function pascalToKebab(name) {
  return name
    .replace(/([a-z0-9])([A-Z])/g, "$1-$2")
    .replace(/([A-Z]+)([A-Z][a-z])/g, "$1-$2")
    .toLowerCase();
}

/**
 * Parse `var commands = map[string]func(args []string) int{ ... }` from
 * `backend/go_orchestrator/cmd/devcouncil/main.go`.
 */
export function parseGoCommands(src) {
  const match = src.match(/var\s+commands\s*=\s*map\[string\]func\([^)]*\)\s*int\s*\{([\s\S]*?)\n\}/);
  if (!match) {
    throw new Error("Could not locate `var commands = map[string]func(...) int` in main.go");
  }
  const entries = [];
  const lineRe = /^\s*"([^"]+)"\s*:\s*([^,\n]+),/gm;
  let m;
  while ((m = lineRe.exec(match[1])) !== null) {
    entries.push({ name: m[1], handler: m[2].trim() });
  }
  if (entries.length === 0) {
    throw new Error("Parsed zero entries from Go `commands` map");
  }
  return entries;
}

/**
 * Parse `var canonicalSharedTools = []SharedToolSpec{ ... }` from
 * `backend/go_orchestrator/dc/toolspecs.go`.
 */
export function parseGoToolSpecs(src) {
  const match = src.match(/var\s+canonicalSharedTools\s*=\s*\[\]SharedToolSpec\s*\{([\s\S]*?)\n\}/);
  if (!match) {
    throw new Error("Could not locate `var canonicalSharedTools` in toolspecs.go");
  }
  const tools = [];
  const blockRe = /Name:\s*"([^"]+)",\s*\n\s*Description:\s*"((?:[^"\\]|\\.)*)",/g;
  let m;
  while ((m = blockRe.exec(match[1])) !== null) {
    tools.push({
      name: m[1],
      description: JSON.parse(`"${m[2]}"`),
    });
  }
  if (tools.length === 0) {
    throw new Error("Parsed zero tools from Go `canonicalSharedTools`");
  }
  return tools;
}

/**
 * Parse `pub(crate) enum Commands { ... }` from `rust/devmap-cli/src/cli.rs`.
 */
export function parseRustCliCommands(src) {
  const match = src.match(/pub\(crate\)\s+enum\s+Commands\s*\{([\s\S]*?)\n\}/);
  if (!match) {
    throw new Error("Could not locate `pub(crate) enum Commands` in cli.rs");
  }
  const lines = match[1].split("\n");
  const commands = [];
  let docLines = [];
  let explicitName = null;
  let aliases = [];

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (line === "") {
      continue;
    }
    if (line.startsWith("///")) {
      docLines.push(line.replace(/^\/\/\/\s?/, ""));
      continue;
    }
    if (line.startsWith("//")) {
      continue;
    }
    if (line.startsWith("#[")) {
      const nameMatch = line.match(/name\s*=\s*"([^"]+)"/);
      if (nameMatch) {
        explicitName = nameMatch[1];
      }
      for (const am of line.matchAll(/alias\s*=\s*"([^"]+)"/g)) {
        aliases.push(am[1]);
      }
      continue;
    }
    const variantMatch = line.match(/^([A-Z][A-Za-z0-9_]*)\s*(?:\(|,|\{)/);
    if (variantMatch) {
      const variant = variantMatch[1];
      const cliName = explicitName ?? pascalToKebab(variant);
      // Use the first paragraph of the doc comment as a concise summary.
      const summaryParts = [];
      for (const dl of docLines) {
        if (dl.trim() === "") break;
        summaryParts.push(dl.trim());
      }
      commands.push({
        variant,
        name: cliName,
        aliases,
        summary: summaryParts.join(" "),
      });
      docLines = [];
      explicitName = null;
      aliases = [];
    }
  }
  if (commands.length === 0) {
    throw new Error("Parsed zero variants from Rust `enum Commands` in cli.rs");
  }
  return commands;
}

/**
 * Parse `const TOOLS: &[ToolDef]` from `rust/devmap-serve/src/mcp.rs` and
 * resolve the core tool profile from `pub const CORE_TOOL_NAMES` (if present)
 * or `protocols/devmap/tools.v1.json` (used by `core_tool_names()`).
 */
export function parseDevmapMcpTools(src, toolsManifestSrc = null) {
  const toolsMatch = src.match(/const\s+TOOLS:\s*&\[ToolDef\]\s*=\s*&\[([\s\S]*?)\n\];/);
  if (!toolsMatch) {
    throw new Error("Could not locate `const TOOLS: &[ToolDef]` in mcp.rs");
  }
  const coreSet = new Set();
  const coreMatch = src.match(/pub\s+const\s+CORE_TOOL_NAMES:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\n\];/);
  if (coreMatch) {
    for (const cm of coreMatch[1].matchAll(/"([^"]+)"/g)) {
      coreSet.add(cm[1]);
    }
  } else if (toolsManifestSrc) {
    const manifest = JSON.parse(toolsManifestSrc);
    if (!Array.isArray(manifest.tools)) {
      throw new Error("Invalid `protocols/devmap/tools.v1.json`: missing `tools` array");
    }
    for (const entry of manifest.tools) {
      if (
        Array.isArray(entry.profiles) &&
        entry.profiles.includes("core") &&
        typeof entry.name === "string"
      ) {
        coreSet.add(entry.name);
      }
    }
    if (coreSet.size === 0) {
      throw new Error("Parsed zero core tools from `protocols/devmap/tools.v1.json`");
    }
  } else {
    throw new Error("Could not locate `pub const CORE_TOOL_NAMES` in mcp.rs");
  }

  const categoryLabels = {
    Status: "Status",
    Navigation: "Navigation",
    Impact: "Impact",
    DiffAudit: "Diff/audit",
    Routes: "Routes",
    Workspace: "Workspace",
  };

  const tools = [];
  const defRe =
    /ToolDef\s*\{\s*name:\s*"([^"]+)",\s*cmd:\s*"([^"]+)",\s*category:\s*ToolCategory::([A-Za-z]+),\s*blurb:\s*"([^"]*)",/g;
  let m;
  while ((m = defRe.exec(toolsMatch[1])) !== null) {
    tools.push({
      name: m[1],
      ipcCmd: m[2],
      category: categoryLabels[m[3]] ?? m[3],
      blurb: m[4],
      core: coreSet.has(m[1]),
    });
  }
  if (tools.length === 0) {
    throw new Error("Parsed zero ToolDef entries from `TOOLS` in mcp.rs");
  }
  return { tools, coreCount: coreSet.size };
}

/**
 * Parse schema version constants from `devmap-store/src/schema.rs` and
 * `devmap-extract/src/cache.rs`.
 */
export function parseSchemaVersions(schemaSrc, cacheSrc) {
  const storeMatch = schemaSrc.match(/pub\s+const\s+CURRENT_SCHEMA_VERSION:\s*i32\s*=\s*(\d+);/);
  if (!storeMatch) {
    throw new Error("Could not locate `CURRENT_SCHEMA_VERSION` in schema.rs");
  }
  const floorMatch = schemaSrc.match(/pub\s+const\s+MIN_READER_SCHEMA_VERSION:\s*i32\s*=\s*(\d+);/);
  if (!floorMatch) {
    throw new Error("Could not locate `MIN_READER_SCHEMA_VERSION` in schema.rs");
  }
  const extractMatch = cacheSrc.match(/pub\s+const\s+EXTRACTION_SCHEMA_VERSION:\s*&str\s*=\s*"(\d+)";/);
  if (!extractMatch) {
    throw new Error("Could not locate `EXTRACTION_SCHEMA_VERSION` in cache.rs");
  }
  return {
    storeSchema: Number(storeMatch[1]),
    readerFloor: Number(floorMatch[1]),
    extractionSchema: Number(extractMatch[1]),
  };
}

export function loadRegistry(root = REPO_ROOT) {
  const goMain = readUtf8(path.join(root, "backend/go_orchestrator/cmd/devcouncil/main.go"));
  const goTools = readUtf8(path.join(root, "backend/go_orchestrator/dc/toolspecs.go"));
  const rustCli = readUtf8(path.join(root, "rust/devmap-cli/src/cli.rs"));
  const rustMcp = readUtf8(path.join(root, "rust/devmap-serve/src/mcp.rs"));
  const toolsManifestPath = path.join(root, "protocols/devmap/tools.v1.json");
  const toolsManifest = fs.existsSync(toolsManifestPath) ? readUtf8(toolsManifestPath) : null;
  const rustSchema = readUtf8(path.join(root, "rust/devmap-store/src/schema.rs"));
  const rustCache = readUtf8(path.join(root, "rust/devmap-extract/src/cache.rs"));

  const goCommandsAll = parseGoCommands(goMain);
  const goSubcommands = goCommandsAll.filter((c) => !c.name.startsWith("-"));
  const goToolSpecs = parseGoToolSpecs(goTools);
  const devmapCommands = parseRustCliCommands(rustCli);
  const { tools: devmapMcpTools, coreCount: devmapCoreCount } = parseDevmapMcpTools(
    rustMcp,
    toolsManifest,
  );
  const schemas = parseSchemaVersions(rustSchema, rustCache);

  return {
    goCommandsAll,
    goSubcommands,
    goToolSpecs,
    devmapCommands,
    devmapMcpTools,
    devmapCoreCount,
    schemas,
  };
}

function renderDevcouncilCommands(reg) {
  const lines = [
    `Live \`devcouncil\` / \`devc\` / \`dev\` subcommand dispatch table (${reg.goSubcommands.length} subcommands from \`backend/go_orchestrator/cmd/devcouncil/main.go\`):`,
    "",
    "| Subcommand | Dispatch Target |",
    "|---|---|",
  ];
  for (const cmd of reg.goSubcommands) {
    lines.push(`| \`devcouncil ${cmd.name}\` | \`${escapeTableCell(cmd.handler)}\` |`);
  }
  return lines.join("\n");
}

function renderGoMcpToolsTable(reg) {
  const lines = [
    `The Go host advertises and dispatches **${reg.goToolSpecs.length}** canonical \`devcouncil_*\` MCP tools (from \`SharedToolSpecs()\` in \`backend/go_orchestrator/dc/toolspecs.go\`):`,
    "",
    "| Tool | Purpose |",
    "|---|---|",
  ];
  for (const tool of reg.goToolSpecs) {
    lines.push(`| \`${tool.name}\` | ${escapeTableCell(tool.description)} |`);
  }
  return lines.join("\n");
}

function renderDevmapCommands(reg) {
  const lines = [
    `Live \`devmap\` CLI subcommands (${reg.devmapCommands.length} commands from \`Cli::command()\` in \`rust/devmap-cli/src/cli.rs\`):`,
    "",
    "| Subcommand | Aliases | Summary |",
    "|---|---|---|",
  ];
  for (const cmd of reg.devmapCommands) {
    const aliasText = cmd.aliases.length > 0 ? cmd.aliases.map((a) => `\`${a}\``).join(", ") : "—";
    lines.push(`| \`devmap ${cmd.name}\` | ${aliasText} | ${escapeTableCell(cmd.summary)} |`);
  }
  return lines.join("\n");
}

function renderDevmapMcpTools(reg) {
  const lines = [
    `Live \`devmap mcp\` read-only tool catalog (**${reg.devmapMcpTools.length}** tools total; **${reg.devmapCoreCount}** in \`DEVMAP_MCP_TOOLS=core\`, from \`TOOLS\` in \`rust/devmap-serve/src/mcp.rs\`):`,
    "",
    "| MCP Tool | IPC Tag | Category | Profile | Summary |",
    "|---|---|---|---|---|",
  ];
  for (const tool of reg.devmapMcpTools) {
    const profile = tool.core ? "`all`, `core`" : "`all`";
    const summary = tool.blurb ? escapeTableCell(tool.blurb) : "—";
    lines.push(`| \`${tool.name}\` | \`${tool.ipcCmd}\` | ${tool.category} | ${profile} | ${summary} |`);
  }
  return lines.join("\n");
}

function renderProjectStatusSurfaces(reg) {
  return [
    "| Surface | Live Registry Count / Version | Source of Truth |",
    "|---|---|---|",
    `| DevMap CLI subcommands | ${reg.devmapCommands.length} subcommands | \`rust/devmap-cli/src/cli.rs\` (\`Cli::command()\`) |`,
    `| DevMap MCP server | ${reg.devmapMcpTools.length} tools (${reg.devmapCoreCount} core) | \`rust/devmap-serve/src/mcp.rs\` (\`TOOLS\`, \`CORE_TOOL_NAMES\`) |`,
    `| DevMap SQLite store | Schema ${reg.schemas.storeSchema} (reader floor ${reg.schemas.readerFloor}), extraction schema ${reg.schemas.extractionSchema} | \`rust/devmap-store/src/schema.rs\` (\`CURRENT_SCHEMA_VERSION\`) |`,
    `| Go host CLI | ${reg.goSubcommands.length} subcommands | \`backend/go_orchestrator/cmd/devcouncil/main.go\` (\`commands\`) |`,
    `| Go host MCP server | ${reg.goToolSpecs.length} tools | \`backend/go_orchestrator/dc/toolspecs.go\` (\`SharedToolSpecs()\`) |`,
  ].join("\n");
}

function renderDevmapArchitectureDiagram(reg) {
  return [
    "```mermaid",
    "flowchart TD",
    '    subgraph Source["Source Repository"]',
    '        Files["Working Tree Files<br/>(Rust, Go, TS, Python, Swift, etc.)"]',
    "    end",
    "",
    '    subgraph Extraction["1. Extraction (devmap-extract)"]',
    '        Scanner["Ignore-Aware File Scanner"]',
    '        TreeSitter["Tree-Sitter Language Parsers"]',
    '        ExtractedData["AST Symbols, Imports, Calls & Spans"]',
    "        Scanner --> TreeSitter --> ExtractedData",
    "    end",
    "",
    '    subgraph Resolution["2. Symbol Resolution (devmap-resolve)"]',
    '        SymTable["Symbol & Scope Hierarchy"]',
    '        EdgeResolver["Call & Import Reference Resolver"]',
    '        EvidenceTiers["Evidence Tier Assignment<br/>(Proven / Observed / Derived / Gap)"]',
    "        SymTable --> EdgeResolver --> EvidenceTiers",
    "    end",
    "",
    '    subgraph Analysis["3. Graph Intelligence (devmap-analyze)"]',
    '        CallGraph["Call Graph & Transitive Traversal"]',
    '        BlastRadius["Blast Radius & Impact Modeling"]',
    '        DeadCode["Dead Code & Liveness Candidate Classification"]',
    '        TestReach["Affected Test Reachability Analysis"]',
    "        CallGraph --> BlastRadius",
    "        CallGraph --> DeadCode",
    "        CallGraph --> TestReach",
    "    end",
    "",
    '    subgraph Storage["4. Canonical Store (devmap-store)"]',
    `        SQLiteStore[("devmap.sqlite<br/>(Schema ${reg.schemas.storeSchema}: Compressed Payloads, Nodes, Edges, Evidence, Gaps)")]`,
    '        ManifestExports["Artifact Exports<br/>(repo_map.json, code_graph.json, AGENTS.md)"]',
    "    end",
    "",
    '    subgraph Serving["5. Query & Consumer Interfaces"]',
    '        QueryEngine["devmap-query (Composed Graph Queries)"]',
    `        CLI["devmap CLI (${reg.devmapCommands.length} subcommands: explore, impact, affected, dead, blast, suspects, ...)"]`,
    '        Daemon["devmap serve (Warm Background Watcher)"]',
    `        MCP["devmap mcp (${reg.devmapMcpTools.length}-Tool Repository-Aware Stdio MCP)"]`,
    "    end",
    "",
    "    Files --> Scanner",
    "    ExtractedData --> SymTable",
    "    EvidenceTiers --> CallGraph",
    "    Analysis --> SQLiteStore",
    "    SQLiteStore --> ManifestExports",
    "    SQLiteStore --> QueryEngine",
    "    QueryEngine --> CLI",
    "    QueryEngine --> Daemon",
    "    QueryEngine --> MCP",
    "```",
  ].join("\n");
}

export function replaceMarkedSection(doc, id, body) {
  const begin = `<!-- BEGIN GENERATED: ${id} -->`;
  const end = `<!-- END GENERATED: ${id} -->`;
  const startIdx = doc.indexOf(begin);
  if (startIdx < 0) {
    throw new Error(`Missing marker: ${begin}`);
  }
  const afterBegin = startIdx + begin.length;
  const endIdx = doc.indexOf(end, afterBegin);
  if (endIdx < 0) {
    throw new Error(`Missing marker: ${end}`);
  }
  return `${doc.slice(0, afterBegin)}\n${body}\n${doc.slice(endIdx)}`;
}

export function renderDocsForRoot(root = REPO_ROOT) {
  const reg = loadRegistry(root);
  const targets = [
    {
      relPath: "docs/cli-reference.md",
      sections: [
        ["devcouncil-commands", renderDevcouncilCommands(reg)],
        ["devcouncil-mcp-tools", renderGoMcpToolsTable(reg)],
        ["devmap-commands", renderDevmapCommands(reg)],
        ["devmap-mcp-tools", renderDevmapMcpTools(reg)],
      ],
    },
    {
      relPath: "docs/hero-loop.md",
      sections: [["devcouncil-mcp-tools", renderGoMcpToolsTable(reg)]],
    },
    {
      relPath: "docs/project-status.md",
      sections: [["project-status-surfaces", renderProjectStatusSurfaces(reg)]],
    },
    {
      relPath: "docs/devmap/README.md",
      sections: [["devmap-architecture-diagram", renderDevmapArchitectureDiagram(reg)]],
    },
  ];

  const results = [];
  for (const target of targets) {
    const absPath = path.join(root, target.relPath);
    const original = readUtf8(absPath);
    let updated = original;
    for (const [id, body] of target.sections) {
      updated = replaceMarkedSection(updated, id, body);
    }
    results.push({
      relPath: target.relPath,
      absPath,
      original,
      updated,
      changed: original !== updated,
    });
  }
  return { registry: reg, results };
}

function main(argv) {
  if (argv.includes("--repo") || argv.includes("--root") || argv.includes("--manifest-root")) {
    return runStackDocsCli(argv);
  }
  const check = argv.includes("--check");
  const { results } = renderDocsForRoot(REPO_ROOT);
  const stack = renderStackDocsForRoot({ root: REPO_ROOT, manifestRoot: REPO_ROOT, repoName: "DevCouncil" });
  const drifted = results.filter((r) => r.changed);
  const stackDrifted = stack.results.filter((r) => r.changed);

  if (check) {
    const problems = [
      ...drifted.map((item) => item.relPath),
      ...stack.missingMarkers,
      ...stackDrifted.map((item) => `${item.relPath} (stack manifest)`),
      ...stack.claimIssues,
    ];
    if (problems.length > 0) {
      console.error("Generated documentation is out of date:");
      for (const item of problems) {
        console.error(`  - ${item}`);
      }
      console.error("Run `npm run gen:docs` to regenerate.");
      return 1;
    }
    return 0;
  }

  if (stack.missingMarkers.length > 0) {
    console.error("Cannot regenerate stack docs; missing generated markers:");
    for (const m of stack.missingMarkers) {
      console.error(`  - ${m}`);
    }
    return 1;
  }

  for (const item of [...drifted, ...stackDrifted]) {
    fs.writeFileSync(item.absPath, item.updated, "utf8");
    console.log(`Updated ${item.relPath}`);
  }
  if (drifted.length === 0 && stackDrifted.length === 0) {
    console.log("All generated docs are up to date.");
  }
  return 0;
}

if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(__filename)) {
  process.exit(main(process.argv.slice(2)));
}
