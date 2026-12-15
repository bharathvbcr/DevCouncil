import assert from "node:assert/strict";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import {
  ANTIGRAVITY_LIBRARY_RULE_REL,
  ANTIGRAVITY_MCP_JSON_REL,
  ANTIGRAVITY_RULE_REL,
  DEVCOUNCIL_SKILL_REL,
  DEVCOUNCIL_TOOLSPECS_REL,
  DEVMAP_MANIFEST_REL,
  DEVMAP_SKILLS_REL,
  HOST_RULE_TEMPLATE_REL,
  INTEGRATE_GO_REL,
  drift,
  loadDevcouncilToolNames,
  loadDevmapManifest,
  plan,
  renderDevcouncilSkill,
  renderDevmapSkills,
  renderHostRule,
  repoRoot,
  write,
} from "./gen-agent-assets.mjs";

function cloneFixtureRepo() {
  const root = mkdtempSync(path.join(tmpdir(), "gen-agent-assets-"));
  const files = [
    DEVMAP_MANIFEST_REL,
    DEVCOUNCIL_TOOLSPECS_REL,
    HOST_RULE_TEMPLATE_REL,
    ANTIGRAVITY_RULE_REL,
    ANTIGRAVITY_LIBRARY_RULE_REL,
    INTEGRATE_GO_REL,
    ANTIGRAVITY_MCP_JSON_REL,
    DEVCOUNCIL_SKILL_REL,
    ...Object.values(DEVMAP_SKILLS_REL),
  ];
  for (const rel of files) {
    const dest = path.join(root, rel);
    mkdirSync(path.dirname(dest), { recursive: true });
    cpSync(path.join(repoRoot, rel), dest);
  }
  return root;
}

describe("gen-agent-assets", () => {
  it("reports zero drift against this checkout", () => {
    assert.deepEqual(drift(repoRoot), []);
  });

  it("loads all 32 DevMap tools and 9 DevCouncil tools from canonical manifests", () => {
    const manifest = loadDevmapManifest(repoRoot);
    const core = manifest.tools.filter((t) => t.profiles.includes("core"));
    assert.equal(core.length, 11);
    assert.ok(manifest.tools.length >= 32);

    const dcTools = loadDevcouncilToolNames(repoRoot);
    assert.equal(dcTools.length, 9);
    assert.ok(dcTools.includes("devcouncil_policy_check_command"));
  });

  it("renders shared host rule body with host-specific frontmatter", () => {
    const manifest = loadDevmapManifest(repoRoot);
    const template = readFileSync(path.join(repoRoot, HOST_RULE_TEMPLATE_REL), "utf8");
    const cursor = renderHostRule(template, manifest, "cursor");
    const antigravity = renderHostRule(template, manifest, "antigravity");

    assert.match(cursor, /^---\ndescription: .*\nalwaysApply: true\n---\n/);
    assert.match(antigravity, /^---\ndescription: .*\ntrigger: always_on\n---\n/);
    for (const rule of [cursor, antigravity]) {
      assert.ok(rule.includes("devmap gap-record --tool <tool> --gap-id <id> --reason <why>"));
      assert.ok(!rule.includes("record a gap in "));
      assert.ok(rule.includes("repo_path"));
      assert.ok(rule.includes("repository.root"));
    }
  });

  it("renders DevMap skills with all core tools, compact pre-flight, and literal/regression routing", () => {
    const manifest = loadDevmapManifest(repoRoot);
    const skills = renderDevmapSkills(manifest);
    const main = skills[DEVMAP_SKILLS_REL.devmap];
    const debugging = skills[DEVMAP_SKILLS_REL.debugging];
    const impact = skills[DEVMAP_SKILLS_REL.impact];

    for (const tool of manifest.tools.filter((t) => t.profiles.includes("core"))) {
      assert.ok(main.includes(`\`${tool.name}\``), `devmap/SKILL.md missing core tool ${tool.name}`);
    }
    assert.ok(!main.includes("Resolve this checkout with `devmap paths --json`, then check `devmap status --json`"));
    assert.ok(debugging.includes("devmap literals"));
    assert.ok(debugging.includes("devmap_literals"));
    assert.ok(debugging.includes("devmap suspects"));
    assert.ok(debugging.includes("devmap_suspects"));
    assert.ok(debugging.includes("devmap blast --since"));
    assert.ok(debugging.includes("devmap_blast"));
    assert.ok(debugging.includes("unresolved_namesakes"));
    assert.ok(impact.includes("devmap_impact"));
    assert.ok(impact.includes("devmap_blast"));
    assert.ok(impact.includes("unresolved_namesakes"));
  });

  it("propagates a newly added tool in one generation pass and detects drift", () => {
    const root = cloneFixtureRepo();
    try {
      assert.deepEqual(drift(root), []);

      // Add a new core tool to tools.v1.json and a new tool to toolspecs.go.
      const manifestPath = path.join(root, DEVMAP_MANIFEST_REL);
      const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
      manifest.tools.push({
        name: "devmap_synthetic_probe",
        ipc_cmd: "synthetic_probe",
        cli: "devmap synthetic-probe",
        profiles: ["all", "core"],
        key_params: [],
      });
      writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);

      const toolspecsPath = path.join(root, DEVCOUNCIL_TOOLSPECS_REL);
      const toolspecs = readFileSync(toolspecsPath, "utf8").replace(
        '\n}\n\nfunc cloneSharedToolSpec',
        '\t{\n\t\tName: "devcouncil_synthetic_check",\n\t},\n}\n\nfunc cloneSharedToolSpec',
      );
      writeFileSync(toolspecsPath, toolspecs);

      const stale = drift(root).map((d) => d.relative);
      assert.ok(stale.includes(DEVMAP_SKILLS_REL.devmap));
      assert.ok(stale.includes(ANTIGRAVITY_MCP_JSON_REL));
      assert.ok(stale.includes(DEVCOUNCIL_SKILL_REL));

      write(root);
      assert.deepEqual(drift(root), []);

      const updatedMainSkill = readFileSync(path.join(root, DEVMAP_SKILLS_REL.devmap), "utf8");
      assert.ok(updatedMainSkill.includes("`devmap_synthetic_probe`"));

      const updatedMcp = JSON.parse(
        readFileSync(path.join(root, ANTIGRAVITY_MCP_JSON_REL), "utf8"),
      );
      assert.ok(updatedMcp.mcpServers.devmap.tools.includes("devmap_synthetic_probe"));
      assert.ok(updatedMcp.mcpServers.devcouncil.tools.includes("devcouncil_synthetic_check"));

      const updatedDcSkill = readFileSync(path.join(root, DEVCOUNCIL_SKILL_REL), "utf8");
      assert.ok(updatedDcSkill.includes("ten (10) tools"));
      assert.ok(updatedDcSkill.includes("`devcouncil_synthetic_check`"));
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("renders devcouncil.md with exact count and every tool from dc/toolspecs.go", () => {
    const dcTools = loadDevcouncilToolNames(repoRoot);
    const existing = readFileSync(path.join(repoRoot, DEVCOUNCIL_SKILL_REL), "utf8");
    const rendered = renderDevcouncilSkill(existing, dcTools);
    assert.ok(rendered.includes("nine (9) tools"));
    for (const tool of dcTools) {
      assert.ok(rendered.includes(`\`${tool}\``), `missing ${tool}`);
    }
    assert.ok(plan(repoRoot).outputs.length >= 10);
  });
});
