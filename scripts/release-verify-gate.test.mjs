import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

const REPO_ROOT = fileURLToPath(new URL("..", import.meta.url));
const GATE_SCRIPT = path.join(REPO_ROOT, "scripts", "release-verify-gate.sh");
const WORKFLOW_DIR = path.join(REPO_ROOT, ".github", "workflows");

function git(cwd, ...args) {
  const res = spawnSync(
    "git",
    [
      "-C",
      cwd,
      "-c",
      "user.name=test",
      "-c",
      "user.email=test@example.invalid",
      "-c",
      "commit.gpgsign=false",
      ...args,
    ],
    { encoding: "utf8" },
  );
  assert.equal(res.status, 0, `git ${args.join(" ")} failed: ${res.stderr}`);
  return res.stdout.trim();
}

function makeTempRepo(t, commits) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "dc-release-gate-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  git(dir, "init", "-q");
  let lastSha = "";
  for (const [idx, files] of commits.entries()) {
    for (const [rel, body] of Object.entries(files)) {
      const full = path.join(dir, rel);
      mkdirSync(path.dirname(full), { recursive: true });
      writeFileSync(full, body, "utf8");
    }
    git(dir, "add", "-A");
    git(dir, "commit", "-q", "-m", `commit-${idx}`);
    lastSha = git(dir, "rev-parse", "HEAD");
  }
  return { dir, sha: lastSha };
}

function makeFakeGh(t, responsesByWorkflow, { failOn = null } = {}) {
  const binDir = mkdtempSync(path.join(os.tmpdir(), "dc-fake-gh-"));
  t.after(() => rmSync(binDir, { recursive: true, force: true }));
  const dataFile = path.join(binDir, "responses.json");
  writeFileSync(dataFile, JSON.stringify({ responsesByWorkflow, failOn }), "utf8");
  const ghPath = path.join(binDir, "gh");
  writeFileSync(
    ghPath,
    `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
const wfIdx = args.indexOf("--workflow");
const wf = wfIdx >= 0 ? args[wfIdx + 1] : "";
const { responsesByWorkflow, failOn } = JSON.parse(fs.readFileSync(${JSON.stringify(dataFile)}, "utf8"));
if (failOn && (failOn === "*" || failOn === wf)) {
  console.error("simulated gh API error for " + wf);
  process.exit(1);
}
const rows = responsesByWorkflow[wf] || [];
for (const r of rows) {
  console.log([r.databaseId, r.headSha, r.status, r.conclusion, r.url].join("\\t"));
}
`,
    "utf8",
  );
  chmodSync(ghPath, 0o755);
  return binDir;
}

function runGate({ repoDir, sha, fakeGhDir, ghRepo = "bharathvbcr/DevCouncil", githubOutput = "" }) {
  return spawnSync("bash", [GATE_SCRIPT], {
    cwd: REPO_ROOT,
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${fakeGhDir}:${process.env.PATH ?? ""}`,
      RELEASE_COMMIT: sha,
      GH_REPO: ghRepo,
      REPO_ROOT: repoDir,
      WORKFLOW_DIR,
      ...(githubOutput ? { GITHUB_OUTPUT: githubOutput } : {}),
    },
  });
}

describe("scripts/release-verify-gate.sh", () => {
  it("rejects malformed commit SHAs before calling gh", (t) => {
    const fakeGh = makeFakeGh(t, {}, { failOn: "*" });
    for (const badSha of ["", "abc123", "A".repeat(40), "g".repeat(40), `${"0".repeat(39)};`]) {
      const res = runGate({ repoDir: REPO_ROOT, sha: badSha, fakeGhDir: fakeGh });
      assert.notEqual(res.status, 0, `expected failure for ${badSha}`);
    }
  });

  it("fails closed when gh API query errors", (t) => {
    const { dir, sha } = makeTempRepo(t, [{ "README.md": "v1\n" }, { "docs/releases/v0.2.5.md": "notes\n" }]);
    const fakeGh = makeFakeGh(t, {}, { failOn: "ci.yml" });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 1);
    assert.match(res.stderr, /could not list ci\.yml runs/);
  });

  it("fails when ci.yml has no completed successful run on the tagged commit", (t) => {
    const { dir, sha } = makeTempRepo(t, [{ "README.md": "v1\n" }, { "docs/releases/v0.2.5.md": "notes\n" }]);
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 1, headSha: sha, status: "in_progress", conclusion: "", url: "https://example/1" },
        { databaseId: 2, headSha: sha, status: "completed", conclusion: "failure", url: "https://example/2" },
      ],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 1);
    assert.match(res.stderr, /no successful ci\.yml run/);
  });

  it("passes on a docs-only commit when ci.yml is green and path-filtered workflows did not run", (t) => {
    const { dir, sha } = makeTempRepo(t, [
      { "README.md": "v1\n" },
      { "docs/releases/v0.2.5.md": "# v0.2.5\n" },
    ]);
    const outFile = path.join(dir, "github_output.txt");
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 10, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ci/10" },
      ],
      "rust.yml": [],
      "analysis-plane.yml": [],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh, githubOutput: outFile });
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /ci\.yml passed/);
    assert.match(res.stdout, /rust\.yml skipped/);
    assert.match(res.stdout, /analysis-plane\.yml skipped/);
    assert.equal(readFileSync(outFile, "utf8").trim(), "run_url=https://example/ci/10");
  });

  it("fails on a Rust commit when rust.yml or analysis-plane.yml has no passing run", (t) => {
    const { dir, sha } = makeTempRepo(t, [
      { "README.md": "v1\n" },
      { "rust/devmap-store/src/schema.rs": "pub const CURRENT_SCHEMA_VERSION: i64 = 34;\n" },
    ]);
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 10, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ci/10" },
      ],
      "rust.yml": [],
      "analysis-plane.yml": [],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 1);
    assert.match(res.stderr, /no successful rust\.yml run.*rust\/devmap-store\/src\/schema\.rs/);
  });

  it("passes on a Rust commit when ci.yml, rust.yml, and analysis-plane.yml all succeeded", (t) => {
    const { dir, sha } = makeTempRepo(t, [
      { "README.md": "v1\n" },
      { "rust/devmap-store/src/schema.rs": "pub const CURRENT_SCHEMA_VERSION: i64 = 34;\n" },
    ]);
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 10, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ci/10" },
      ],
      "rust.yml": [
        { databaseId: 11, headSha: sha, status: "completed", conclusion: "success", url: "https://example/rust/11" },
      ],
      "analysis-plane.yml": [
        { databaseId: 12, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ap/12" },
      ],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /rust\.yml passed/);
    assert.match(res.stdout, /analysis-plane\.yml passed/);
  });

  it("fails when a path-filtered workflow ran and failed even on a docs-only commit", (t) => {
    const { dir, sha } = makeTempRepo(t, [
      { "README.md": "v1\n" },
      { "docs/releases/v0.2.5.md": "# v0.2.5\n" },
    ]);
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 10, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ci/10" },
      ],
      "rust.yml": [
        { databaseId: 11, headSha: sha, status: "completed", conclusion: "failure", url: "https://example/rust/11" },
      ],
      "analysis-plane.yml": [],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 1);
    assert.match(res.stderr, /no successful rust\.yml run/);
  });

  it("fails closed on a root/shallow commit with no parent when a path-filtered workflow has 0 runs", (t) => {
    const { dir, sha } = makeTempRepo(t, [{ "docs/releases/v0.2.5.md": "# v0.2.5\n" }]);
    const fakeGh = makeFakeGh(t, {
      "ci.yml": [
        { databaseId: 10, headSha: sha, status: "completed", conclusion: "success", url: "https://example/ci/10" },
      ],
      "rust.yml": [],
      "analysis-plane.yml": [],
    });
    const res = runGate({ repoDir: dir, sha, fakeGhDir: fakeGh });
    assert.equal(res.status, 1);
    assert.match(res.stderr, /parent of .* is unavailable/);
  });
});
