import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import {
  DEFAULT_REPO_ROOT,
  checkGoModContent,
  checkGoToolchainRepo,
  findGoModFiles,
  parseGoModDirectives,
} from "./check-go-toolchain.mjs";

/**
 * Writes a synthetic repo tree for testing.
 * @param {Record<string, string>} files
 * @returns {string}
 */
function makeTempRepo(files) {
  const dir = mkdtempSync(path.join(tmpdir(), "devcouncil-go-toolchain-"));
  for (const [rel, content] of Object.entries(files)) {
    const full = path.join(dir, rel);
    mkdirSync(path.dirname(full), { recursive: true });
    writeFileSync(full, content, "utf8");
  }
  return dir;
}

describe("parseGoModDirectives", () => {
  it("parses go and toolchain directives while ignoring inline comments", () => {
    const mod = [
      "module example.com/app",
      "",
      "go 1.27.0 // language floor",
      "",
      "toolchain go1.27.5 // CI and release toolchain",
    ].join("\n");
    assert.deepEqual(parseGoModDirectives(mod), {
      goDirective: "1.27.0",
      toolchainDirective: "go1.27.5",
    });
  });
});

describe("checkGoModContent", () => {
  it("accepts go 1.27.0 with patch-pinned toolchain go1.27.5", () => {
    const mod = "module example.com/app\n\ngo 1.27.0\n\ntoolchain go1.27.5\n";
    assert.deepEqual(checkGoModContent(mod, "backend/go_orchestrator/go.mod"), []);
  });

  it("accepts minor-only go 1.27 with patch-pinned toolchain go1.27.5", () => {
    const mod = "module example.com/app\n\ngo 1.27\n\ntoolchain go1.27.5\n";
    assert.deepEqual(checkGoModContent(mod, "backend/go_orchestrator/go.mod"), []);
  });

  it("accepts pre-1.27 minor-only module without toolchain", () => {
    const mod = "module devcouncil/tools/mcp-conformance\n\ngo 1.24\n";
    assert.deepEqual(checkGoModContent(mod, "tools/mcp-conformance/go.mod"), []);
  });

  it("rejects patch-pinned go directive without toolchain", () => {
    const mod = "module github.com/bharathvbcr/DevCouncil/backend/go_orchestrator\n\ngo 1.27.5\n";
    const errors = checkGoModContent(mod, "backend/go_orchestrator/go.mod");
    assert.equal(errors.length, 2);
    assert.match(errors[0], /must not patch-pin the language floor/);
    assert.match(errors[1], /must declare a patch-pinned 'toolchain/);
  });

  it("rejects go 1.27.0 when toolchain directive is missing", () => {
    const mod = "module github.com/bharathvbcr/DevCouncil/backend/go_orchestrator\n\ngo 1.27.0\n";
    const errors = checkGoModContent(mod, "backend/go_orchestrator/go.mod");
    assert.equal(errors.length, 1);
    assert.match(errors[0], /must declare a patch-pinned 'toolchain/);
  });

  it("rejects non-patch-pinned or mismatched toolchain directives", () => {
    for (const tc of ["default", "local", "go1.27"]) {
      const mod = `module example.com/app\n\ngo 1.27.0\n\ntoolchain ${tc}\n`;
      const errors = checkGoModContent(mod, "backend/go_orchestrator/go.mod");
      assert.equal(errors.length, 1, tc);
      assert.match(errors[0], /must be a patch-pinned Go release/);
    }

    const wrongMinor = "module example.com/app\n\ngo 1.27.0\n\ntoolchain go1.26.10\n";
    assert.match(
      checkGoModContent(wrongMinor, "backend/go_orchestrator/go.mod")[0],
      /minor series/,
    );

    const equalPatch = "module example.com/app\n\ngo 1.27.0\n\ntoolchain go1.27.0\n";
    assert.match(
      checkGoModContent(equalPatch, "backend/go_orchestrator/go.mod")[0],
      /must be newer/,
    );
  });
});

describe("checkGoToolchainRepo", () => {
  it("exempts rust/testdata/ fixture modules while checking production modules", () => {
    const dir = makeTempRepo({
      "backend/go_orchestrator/go.mod": "module example.com/orch\n\ngo 1.27.0\n\ntoolchain go1.27.5\n",
      "tools/mcp-conformance/go.mod": "module example.com/mcp\n\ngo 1.24\n",
      "rust/testdata/accuracy/go/app/go.mod": "module example.com/app\n\ngo 1.26.2\n",
    });
    try {
      const files = findGoModFiles(dir);
      assert.deepEqual(files, ["backend/go_orchestrator/go.mod", "tools/mcp-conformance/go.mod"]);
      const res = checkGoToolchainRepo(dir);
      assert.deepEqual(res.errors, []);
      assert.equal(res.checked, 2);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("passes on the live DevCouncil repository", () => {
    const res = checkGoToolchainRepo(DEFAULT_REPO_ROOT);
    assert.deepEqual(res.errors, []);
    assert.ok(res.files.includes("backend/go_orchestrator/go.mod"));
    assert.ok(res.files.includes("benchmarks/agenttokens/go.mod"));
    assert.ok(res.files.includes("benchmarks/ergonomics/go.mod"));
    assert.ok(res.files.includes("benchmarks/plots/go.mod"));
    assert.ok(res.files.includes("benchmarks/prgate-eval/go.mod"));
    assert.ok(res.files.includes("benchmarks/prslice/go.mod"));
    assert.ok(res.files.includes("tools/accuracy/go.mod"));
    assert.ok(!res.files.some((f) => f.startsWith("rust/testdata/")));
  });
});
