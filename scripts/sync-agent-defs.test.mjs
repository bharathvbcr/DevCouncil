import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import {
  AgentDefError,
  ANTIGRAVITY_HOST_NOTES,
  ANTIGRAVITY_LIBRARY_DIR,
  ANTIGRAVITY_PRIMARY_SOURCE,
  ANTIGRAVITY_ROLES,
  ANTIGRAVITY_RULE_LIMIT,
  ANTIGRAVITY_RULE_SOURCE,
  BANNER,
  CLAUDE_AGENTS_DIR,
  CODEX_AGENTS_DIR,
  CODEX_HOST_NOTES,
  MCP_TOOL_PREFIXES,
  PLUGIN_AGENTS_DIR,
  drift,
  expandTools,
  familyOf,
  grantPairs,
  parseAgentMarkdown,
  pinnedGrants,
  plan,
  renderAntigravityAgent,
  renderCodexToml,
  repoRoot,
  rewriteToolsBlock,
  splitToolId,
  tomlMultiline,
  write,
} from "./sync-agent-defs.mjs";
import { comparePrefixes, observedPrefixes } from "./mcp-served-tools.mjs";

/** A definition shaped like the real ones: wrapped `description` and `tools`. */
const WRAPPED = `---
name: devcouncil-reviewer
description: Reviews the working-tree diff against DevCouncil policy and the code
  graph. Use for a structural, policy-aware code review before merge.
tools: Read, Grep, Glob, Bash, mcp__devcouncil__devcouncil_get_diff,
  mcp__devcouncil__devcouncil_policy_check_write,
  mcp__plugin_devmap_devmap__devmap_impact
---

You are the DevCouncil reviewer subagent.

Use \`devcouncil_get_diff\` for the change set.
`;

function scratchRepo(files) {
  const root = mkdtempSync(path.join(tmpdir(), "agent-defs-"));
  for (const [relative, contents] of Object.entries(files)) {
    const absolute = path.join(root, relative);
    mkdirSync(path.dirname(absolute), { recursive: true });
    writeFileSync(absolute, contents);
  }
  return root;
}

describe("parseAgentMarkdown", () => {
  it("folds YAML continuation lines instead of rejecting them", () => {
    const def = parseAgentMarkdown(WRAPPED, "reviewer.md");
    assert.equal(def.name, "devcouncil-reviewer");
    assert.equal(
      def.description,
      "Reviews the working-tree diff against DevCouncil policy and the code graph. " +
        "Use for a structural, policy-aware code review before merge.",
    );
    assert.deepEqual(def.tools, [
      "Read",
      "Grep",
      "Glob",
      "Bash",
      "mcp__devcouncil__devcouncil_get_diff",
      "mcp__devcouncil__devcouncil_policy_check_write",
      "mcp__plugin_devmap_devmap__devmap_impact",
    ]);
    assert.match(def.body, /^You are the DevCouncil reviewer subagent\./);
  });

  it("rejects a definition it cannot parse rather than emitting an empty agent", () => {
    assert.throws(() => parseAgentMarkdown("no frontmatter", "x.md"), AgentDefError);
    assert.throws(() => parseAgentMarkdown("---\nname: x\n", "x.md"), AgentDefError);
    assert.throws(() => parseAgentMarkdown("---\nname: x\n---\n\n", "x.md"), AgentDefError);
    assert.throws(() => parseAgentMarkdown("---\nname: X_Y\ndescription: d\n---\n\nb\n", "x.md"), AgentDefError);
    assert.throws(() => parseAgentMarkdown("---\nname: x\n---\n\nb\n", "x.md"), AgentDefError);
    assert.throws(
      () => parseAgentMarkdown("---\nname: x\nname: y\ndescription: d\n---\n\nb\n", "x.md"),
      AgentDefError,
    );
    assert.throws(() => parseAgentMarkdown("---\n  orphan: 1\n---\n\nb\n", "x.md"), AgentDefError);
  });
});

describe("tomlMultiline", () => {
  it("keeps one and two consecutive quotes as they are", () => {
    assert.ok(tomlMultiline('say "nothing exists" here').includes('say "nothing exists" here'));
    assert.ok(tomlMultiline('a ""b').includes('a ""b'));
  });

  it("breaks up any run that would close the string early", () => {
    for (const run of ['"""', '""""', '"""""', '""""""']) {
      const rendered = tomlMultiline(`x${run}y`);
      const inner = rendered.slice(4, -3);
      assert.ok(!/(?<!\\)"{3}/.test(inner), `run of ${run.length} left a live delimiter: ${inner}`);
    }
  });

  it("escapes a trailing quote so it cannot abut the delimiter", () => {
    assert.ok(tomlMultiline('ends with "').endsWith('\\""""'));
  });

  it("escapes backslashes", () => {
    assert.ok(tomlMultiline("a\\b").includes("a\\\\b"));
  });
});

describe("renderCodexToml", () => {
  const def = parseAgentMarkdown(WRAPPED, "reviewer.md");
  const rendered = renderCodexToml(def, path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md"));

  it("marks the file generated and names its source", () => {
    assert.ok(rendered.startsWith(BANNER));
    assert.ok(rendered.includes(path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md")));
    assert.ok(rendered.includes("npm run agents:sync"));
  });

  it("carries the body through unchanged", () => {
    assert.ok(rendered.includes("You are the DevCouncil reviewer subagent."));
    assert.ok(rendered.includes("Use `devcouncil_get_diff` for the change set."));
  });

  it("adds the host facts the shared body deliberately omits", () => {
    assert.ok(rendered.includes("there is no `waylode` or `gitpulse` CLI for it"));
    assert.ok(rendered.includes("`waylode-mcp call <tool> key=value` answers from the shell"));
    assert.ok(rendered.includes("no `tools` allowlist field"));
    assert.ok(rendered.includes(CODEX_HOST_NOTES));
  });

  it("emits no `tools` key, because a Codex role has no such field", () => {
    assert.ok(!/^tools\s*=/m.test(rendered));
  });
});

describe("plan / write / drift", () => {
  it("writes both targets and then reports no drift", () => {
    const root = scratchRepo({ [path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md")]: WRAPPED });
    try {
      const { names, outputs } = plan(root);
      assert.deepEqual(names, ["devcouncil-reviewer"]);
      // Three, not two: WRAPPED pins `devmap_impact` to one of its server's
      // three prefixes, so the source is a target as well. Claude Code reads
      // the source directly, so it is the copy that most needs widening.
      assert.deepEqual(
        outputs.map((o) => o.relative).sort(),
        [
          path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md"),
          path.join(CODEX_AGENTS_DIR, "devcouncil-reviewer.toml"),
          path.join(PLUGIN_AGENTS_DIR, "devcouncil-reviewer.md"),
        ].sort(),
      );

      assert.equal(drift(root).length, 3, "nothing is generated yet, so every target is drift");
      assert.equal(write(root).length, 3);
      assert.deepEqual(drift(root), []);
      assert.equal(write(root).length, 0, "a second run rewrites nothing");

      const plugin = readFileSync(
        path.join(root, PLUGIN_AGENTS_DIR, "devcouncil-reviewer.md"),
        "utf8",
      );
      const source = readFileSync(
        path.join(root, CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md"),
        "utf8",
      );
      assert.equal(plugin, source, "the plugin copy is the source, byte for byte");
      assert.notEqual(source, WRAPPED, "the pinned grant in the source was widened in place");
      assert.ok(
        plugin.includes("mcp__devmap__devmap_impact"),
        "the copy must carry the widened grant, not the pinned one it was written from",
      );
      assert.ok(!plugin.includes(BANNER), "a banner would be read as part of the agent's prompt");
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("reports a hand-edited copy as stale", () => {
    const root = scratchRepo({ [path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md")]: WRAPPED });
    try {
      write(root);
      const target = path.join(root, CODEX_AGENTS_DIR, "devcouncil-reviewer.toml");
      writeFileSync(target, `${readFileSync(target, "utf8")}\n# hand edit\n`);
      const changed = drift(root);
      assert.equal(changed.length, 1);
      assert.equal(changed[0].relative, path.join(CODEX_AGENTS_DIR, "devcouncil-reviewer.toml"));
      assert.equal(changed[0].missing, false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("reports a deleted copy as missing rather than skipping it", () => {
    const root = scratchRepo({ [path.join(CLAUDE_AGENTS_DIR, "devcouncil-reviewer.md")]: WRAPPED });
    try {
      write(root);
      rmSync(path.join(root, PLUGIN_AGENTS_DIR, "devcouncil-reviewer.md"));
      const changed = drift(root);
      assert.equal(changed.length, 1);
      assert.equal(changed[0].missing, true);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("refuses an absent source instead of calling it 'nothing to do'", () => {
    const root = scratchRepo({ "README.md": "no agents here\n" });
    try {
      assert.throws(() => plan(root), AgentDefError);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("refuses a definition whose frontmatter name disagrees with its filename", () => {
    const root = scratchRepo({
      [path.join(CLAUDE_AGENTS_DIR, "devcouncil-verifier.md")]: WRAPPED,
    });
    try {
      assert.throws(() => plan(root), AgentDefError);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

describe("MCP grant prefix expansion", () => {
  it("splits a plugin tool id on its LAST separator, not its first", () => {
    // `mcp__plugin_gitpulse_gitpulse__` contains a `__` of its own. Splitting on
    // the first would call the server "plugin" and the tool
    // "gitpulse_gitpulse__devmap_impact", and every downstream family lookup
    // would miss.
    assert.deepEqual(splitToolId("mcp__plugin_gitpulse_gitpulse__devmap_impact"), {
      prefix: "mcp__plugin_gitpulse_gitpulse__",
      tool: "devmap_impact",
    });
    assert.deepEqual(splitToolId("mcp__devmap__devmap_impact"), {
      prefix: "mcp__devmap__",
      tool: "devmap_impact",
    });
    assert.equal(splitToolId("Read"), null, "a built-in carries no prefix");
    assert.equal(splitToolId("mcp__"), null, "a truncated id is not a split");
    assert.equal(splitToolId("mcp__x"), null, "an id with no closing separator is not a split");
  });

  it("widens one prefix to every prefix its server is served under", () => {
    const expanded = expandTools(["Read", "mcp__plugin_devmap_devmap__devmap_impact"]);
    assert.deepEqual(expanded, [
      "Read",
      "mcp__devmap__devmap_impact",
      "mcp__plugin_devmap_devmap__devmap_impact",
      "mcp__plugin_waylode_waylode__devmap_impact",
      "mcp__plugin_gitpulse_gitpulse__devmap_impact",
    ]);
    assert.deepEqual(pinnedGrants(expanded), [], "the widened grant is not pinned");
  });

  it("grants a renamed tool under both spellings, new first, each on its own server", () => {
    // The Waylode server lists `waylode_<x>`; the GitPulse one lists
    // `gitpulse_<x>`. A grant is matched against the listed name, so pairing
    // either name with either prefix would grant nothing on one of them.
    const want = [
      "mcp__plugin_waylode_waylode__waylode_insights",
      "mcp__plugin_gitpulse_gitpulse__gitpulse_insights",
    ];
    assert.deepEqual(expandTools(["mcp__plugin_gitpulse_gitpulse__gitpulse_insights"]), want);
    assert.deepEqual(expandTools(["mcp__plugin_waylode_waylode__waylode_insights"]), want);
    assert.deepEqual(
      expandTools(want.slice().reverse()),
      want,
      "a grant that already names both spellings is a fixed point",
    );
    assert.deepEqual(pinnedGrants(want), []);
    assert.deepEqual(
      pinnedGrants(["mcp__plugin_gitpulse_gitpulse__gitpulse_insights"]),
      [{ tool: "gitpulse_insights", missing: ["mcp__plugin_waylode_waylode__"] }],
      "an old-only grant is reported as missing the new server",
    );
    assert.equal(familyOf("waylode_insights"), "waylode");
    assert.equal(familyOf("gitpulse_insights"), "gitpulse");
    assert.deepEqual(
      grantPairs("gitpulse_insights").map((p) => p.prefix + p.tool),
      want,
    );
    assert.equal(grantPairs("mcp_nothing"), null);
  });

  it("reports which prefix a pinned grant is missing", () => {
    const pinned = pinnedGrants(["mcp__devmap__devmap_search"]);
    assert.equal(pinned.length, 1);
    assert.equal(pinned[0].tool, "devmap_search");
    assert.deepEqual(pinned[0].missing, [
      "mcp__plugin_devmap_devmap__",
      "mcp__plugin_waylode_waylode__",
      "mcp__plugin_gitpulse_gitpulse__",
    ]);
  });

  it("is idempotent, so a synced grant never reports drift again", () => {
    const once = expandTools(["Bash", "mcp__devmap__devmap_search"]);
    assert.deepEqual(expandTools(once), once);
    assert.deepEqual(expandTools([...once].reverse()), once, "order of input does not matter");
  });

  it("does not drop an MCP tool from an unknown family", () => {
    // Widening must never narrow. A server this script has no prefix table for
    // still has to reach the agent it was granted to.
    const expanded = expandTools(["mcp__somethingelse__frobnicate", "mcp__devmap__devmap_search"]);
    assert.ok(expanded.includes("mcp__somethingelse__frobnicate"));
    assert.ok(expanded.includes("mcp__plugin_gitpulse_gitpulse__devmap_search"));
  });

  it("de-duplicates rather than emitting a tool twice", () => {
    const expanded = expandTools([
      "Read",
      "Read",
      "mcp__devmap__devmap_search",
      "mcp__plugin_devmap_devmap__devmap_search",
    ]);
    assert.equal(new Set(expanded).size, expanded.length, `duplicates in ${expanded}`);
  });

  it("rewrites only the tools block, leaving a folded description untouched", () => {
    const rewritten = rewriteToolsBlock(WRAPPED, expandTools(["Read", "mcp__devmap__devmap_impact"]));
    assert.ok(
      rewritten.includes(
        "description: Reviews the working-tree diff against DevCouncil policy and the code\n  graph.",
      ),
      "the folded description must survive byte for byte",
    );
    assert.ok(rewritten.endsWith("Use `devcouncil_get_diff` for the change set.\n"));
  });

  it("round-trips: what it writes parses back to exactly what it was given", () => {
    const expanded = expandTools([
      "Read",
      "Grep",
      "Glob",
      "Bash",
      "mcp__devcouncil__devcouncil_get_diff",
      "mcp__plugin_devmap_devmap__devmap_impact",
      "mcp__plugin_gitpulse_gitpulse__gitpulse_insights",
    ]);
    const rewritten = rewriteToolsBlock(WRAPPED, expanded);
    const reparsed = parseAgentMarkdown(rewritten, "<round-trip>");
    assert.deepEqual(reparsed.tools, expanded);
    assert.ok(
      !reparsed.tools.some((t) => t === ""),
      "a dangling comma would parse back as an empty tool name",
    );
  });

  it("wraps long grants onto continuation lines the parser folds", () => {
    const many = expandTools([
      "mcp__devmap__devmap_search",
      "mcp__devmap__devmap_explore",
      "mcp__devmap__devmap_impact",
      "mcp__devmap__devmap_trace",
      "mcp__devmap__devmap_affected_tests",
    ]);
    const rewritten = rewriteToolsBlock(WRAPPED, many);
    const toolLines = rewritten
      .split("\n---\n")[0]
      .split("\n")
      .filter((l) => /^tools:/.test(l) || /^\s+mcp__/.test(l));
    assert.ok(toolLines.length > 1, "15 ids cannot fit on one line");
    for (const line of toolLines.slice(1)) {
      assert.ok(/^\s/.test(line), `continuation line must open with whitespace: ${line}`);
    }
    assert.deepEqual(parseAgentMarkdown(rewritten, "<wrap>").tools, many);
  });

  it("returns the source unchanged when the grant is already widened", () => {
    const widened = rewriteToolsBlock(WRAPPED, expandTools(["Read", "mcp__devmap__devmap_impact"]));
    const again = rewriteToolsBlock(widened, expandTools(["Read", "mcp__devmap__devmap_impact"]));
    assert.equal(again, widened, "a no-op rewrite must not churn the file");
  });

  it("refuses a definition with no tools block to rewrite", () => {
    const noTools = WRAPPED.replace(
      /tools:.*?\n(?=---)/s,
      "",
    );
    assert.throws(() => rewriteToolsBlock(noTools, ["Read"]), AgentDefError);
  });

  it("detects a prefix a host serves that the table does not declare", () => {
    // The whole point of the live probe. Run only against the real table, this
    // comparison has never been shown to detect anything — so give it a table
    // that is deliberately missing the prefix this session actually exposes.
    const incomplete = { devmap: ["mcp__plugin_devmap_devmap__"] };
    const served = [
      "mcp__devmap__devmap_search",
      "mcp__plugin_devmap_devmap__devmap_search",
      "mcp__plugin_gitpulse_gitpulse__devmap_search",
    ];
    const { gaps } = comparePrefixes(observedPrefixes(served, incomplete), incomplete);
    assert.deepEqual(
      gaps.map((g) => g.prefix).sort(),
      ["mcp__devmap__", "mcp__plugin_gitpulse_gitpulse__"],
    );
  });

  it("does not call a declared-but-uninstalled prefix a gap", () => {
    // A grant naming a prefix this machine has no server for is inert. Failing
    // on it would make the check refuse every machine but the fullest one.
    const served = ["mcp__devmap__devmap_search"];
    const { gaps, declaredButAbsent } = comparePrefixes(observedPrefixes(served));
    assert.deepEqual(gaps, [], "a served prefix that IS declared is not a gap");
    assert.ok(
      declaredButAbsent.some((d) => d.prefix === "mcp__plugin_gitpulse_gitpulse__"),
      "the uninstalled prefix is reported separately, not as a failure",
    );
  });

  it("tracks both the old and the new server for the renamed tools", () => {
    const served = [
      "mcp__plugin_waylode_waylode__waylode_insights",
      "mcp__plugin_waylode_waylode__devmap_search",
      "mcp__plugin_gitpulse_gitpulse__gitpulse_insights",
    ];
    const live = observedPrefixes(served);
    assert.deepEqual([...live.get("waylode")], ["mcp__plugin_waylode_waylode__"]);
    assert.deepEqual([...live.get("gitpulse")], ["mcp__plugin_gitpulse_gitpulse__"]);
    assert.deepEqual(comparePrefixes(live).gaps, [], "both names are declared");

    // A table that only knows the old name does not even see the new server: its
    // tools belong to no tracked family, so the probe cannot report a gap for it.
    // That is why `waylode` must be a declared family (asserted below).
    const stale = { gitpulse: ["mcp__plugin_gitpulse_gitpulse__"] };
    const { gaps } = comparePrefixes(observedPrefixes(served, stale), stale);
    assert.deepEqual(gaps, []);
    assert.equal(
      observedPrefixes(["mcp__plugin_waylode_waylode__waylode_insights"], stale).size,
      0,
      "an undeclared family is invisible to the probe, so the table must carry `waylode`",
    );
    assert.ok(MCP_TOOL_PREFIXES.waylode, "MCP_TOOL_PREFIXES must declare the waylode family");
  });

  it("ignores a served family the table does not track at all", () => {
    const served = ["mcp__scholarlm-local__scholarlmGetAppDocs", "mcp__brightdata__scrape"];
    const live = observedPrefixes(served);
    assert.equal(live.size, 0, "an untracked family is not a devmap/gitpulse grant");
    assert.deepEqual(comparePrefixes(live).gaps, []);
  });

  it("renders an Antigravity role without a tools grant or a generated banner", () => {
    const rendered = renderAntigravityAgent(parseAgentMarkdown(WRAPPED, "reviewer.md"));
    const front = rendered.split("\n---\n")[0];
    assert.equal(/^tools:/m.test(front), false);
    assert.equal(front.includes("mcp__"), false);
    assert.match(front, /^mainAgent: false$/m);
    assert.match(front, /^model: pro$/m);
    assert.match(front, /^inheritCustomizations: true$/m);
    assert.match(front, /^inheritMcp: true$/m);
    assert.match(rendered, /You are the DevCouncil reviewer subagent\./);
    assert.ok(rendered.includes(ANTIGRAVITY_HOST_NOTES));
    assert.equal(rendered.includes(BANNER), false);
  });

  it("every declared family lists at least one prefix", () => {
    for (const [family, prefixes] of Object.entries(MCP_TOOL_PREFIXES)) {
      assert.ok(prefixes.length > 0, `${family} declares no prefix`);
      for (const prefix of prefixes) {
        assert.match(prefix, /^mcp__[a-z0-9_-]+__$/, `${prefix} is not a host tool prefix`);
      }
      assert.equal(new Set(prefixes).size, prefixes.length, `${family} repeats a prefix`);
    }
  });
});

describe("Antigravity library", () => {
  it("copies the primary and rule into the embed library and nowhere else", () => {
    const { outputs } = plan(repoRoot);
    const rels = outputs.map((output) => output.relative);
    assert.equal(rels.includes(path.join(CODEX_AGENTS_DIR, "devcouncil.toml")), false);
    assert.equal(rels.includes(path.join(PLUGIN_AGENTS_DIR, "devcouncil.md")), false);
    assert.equal(
      rels.filter((rel) => rel.endsWith(`${path.sep}rule.toml`) || rel.endsWith(`${path.sep}rule.md`)).length,
      0,
    );

    const primary = outputs.find(
      (output) => output.relative === path.join(ANTIGRAVITY_LIBRARY_DIR, "devcouncil.md"),
    );
    const rule = outputs.find(
      (output) => output.relative === path.join(ANTIGRAVITY_LIBRARY_DIR, "rules", "devcouncil.md"),
    );
    assert.ok(primary, "the library is missing the primary");
    assert.ok(rule, "the library is missing the rule");
    assert.equal(
      primary.contents,
      readFileSync(path.join(repoRoot, ANTIGRAVITY_PRIMARY_SOURCE), "utf8"),
    );
    assert.equal(rule.contents, readFileSync(path.join(repoRoot, ANTIGRAVITY_RULE_SOURCE), "utf8"));
    assert.equal(primary.contents.includes(BANNER), false);
    assert.equal(rule.contents.includes(BANNER), false);

    const front = primary.contents.split("\n---\n")[0];
    assert.match(front, /^description: Selectable DevCouncil session agent/m);
    assert.equal(front.includes("implementer"), false);
    assert.match(front, /^mainAgent: true$/m);
    assert.match(front, /^model: inherit$/m);
    assert.equal(/^tools:/m.test(front), false);
    for (const phrase of [
      "Do not check out a lease in order to run a command",
      "In `enforce`, verification is required",
      "In `off`, report the work unverified",
      "A check that did not run is not a pass",
      "devcouncil_policy_check_write",
      "task_id",
      "devcouncil-implementer",
      "devcouncil-reviewer",
      "devcouncil-verifier",
      "`branch` when implementation must not share",
      "`inherit` when review or verification must see",
      "Do not invoke `devcouncil` from itself",
      "registers `devmap` and `devcouncil`",
      "does not register Waylode",
      "unestablished situation",
    ]) {
      assert.ok(primary.contents.includes(phrase), `primary is missing ${phrase}`);
    }

    assert.match(rule.contents, /^trigger: always_on$/m);
    assert.equal(rule.contents.includes("alwaysOn"), false);
    assert.ok(Buffer.byteLength(rule.contents) < ANTIGRAVITY_RULE_LIMIT);
    assert.equal(rule.contents.includes("You are the DevCouncil implementer"), false);
    assert.equal(rule.contents.includes("handoff_paths"), false);
    for (const name of ["devcouncil", ...ANTIGRAVITY_ROLES]) {
      assert.ok(rule.contents.includes(name), `rule does not name ${name}`);
    }
    for (const phrase of ["no task lease", "opt-in", "Navigate with DevMap before reading or grepping"]) {
      assert.ok(rule.contents.includes(phrase), `rule is missing ${phrase}`);
    }
    for (const phrase of [
      "do not guess task state",
      "Use DevCouncil MCP tools for status, checkout, scope, and verify",
    ]) {
      assert.equal(rule.contents.includes(phrase), false, `rule mandates the task loop: ${phrase}`);
    }
  });

  it("keeps the role body and replaces only its frontmatter", () => {
    const { outputs } = plan(repoRoot);
    for (const role of ANTIGRAVITY_ROLES) {
      const rendered = outputs.find(
        (output) => output.relative === path.join(ANTIGRAVITY_LIBRARY_DIR, `${role}.md`),
      );
      assert.ok(rendered, `${role} was not rendered into the library`);
      const front = rendered.contents.split("\n---\n")[0];
      assert.equal(/^tools:/m.test(front), false, front);
      assert.equal(front.includes("mcp__"), false, front);
      assert.match(front, /^mainAgent: false$/m);
      assert.match(front, /^model: pro$/m);
      assert.match(front, /^commandExecutionPolicy: sandbox$/m);
      assert.ok(rendered.contents.includes(ANTIGRAVITY_HOST_NOTES));
      assert.equal(rendered.contents.includes(BANNER), false);
      const source = readFileSync(path.join(repoRoot, CLAUDE_AGENTS_DIR, `${role}.md`), "utf8");
      const body = parseAgentMarkdown(source, role).body;
      assert.ok(rendered.contents.includes(body), `${role} dropped its body`);
    }
  });

  it("reports no drift against this checkout", () => {
    assert.deepEqual(drift(repoRoot), []);
  });

  it("grants every devmap_* tool recommended in a .claude/agents/*.md body across all DevMap prefixes", () => {
    const dir = path.join(repoRoot, CLAUDE_AGENTS_DIR);
    const files = readdirSync(dir)
      .filter((f) => f.endsWith(".md"))
      .sort();
    assert.ok(files.length >= 3, `expected at least 3 Claude agent defs, found ${files.length}`);

    let checkedTools = 0;
    for (const file of files) {
      const rel = path.join(CLAUDE_AGENTS_DIR, file);
      const def = parseAgentMarkdown(readFileSync(path.join(repoRoot, rel), "utf8"), rel);
      const granted = new Set(def.tools);
      const recommended = new Set();
      for (const match of def.body.matchAll(/`(devmap_[a-z][a-z0-9_]*)`/g)) {
        recommended.add(match[1]);
      }
      assert.ok(recommended.size > 0, `${rel}: expected at least one recommended devmap_* tool`);
      for (const tool of recommended) {
        checkedTools += 1;
        for (const prefix of MCP_TOOL_PREFIXES.devmap) {
          const fullId = `${prefix}${tool}`;
          assert.ok(
            granted.has(fullId),
            `${rel} recommends \`${tool}\` in its body but omits \`${fullId}\` from its YAML tools allowlist`,
          );
        }
      }
    }
    assert.ok(checkedTools >= 15, `expected at least 15 checked devmap_* grants, got ${checkedTools}`);
  });
});
