import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { diffSchemas, nextSemver, prepareReleaseFiles, renderReleaseNotes } from "./release-train.mjs";

describe("release-train", () => {
  it("computes patch, minor, and major SemVer bumps", () => {
    assert.equal(nextSemver("0.2.5", "patch"), "0.2.6");
    assert.equal(nextSemver("0.2.5", "minor"), "0.3.0");
    assert.equal(nextSemver("0.2.5", "major"), "1.0.0");
    assert.throws(() => nextSemver("v0.2.5", "patch"));
  });

  it("detects breaking vs non-breaking schema diffs", () => {
    const base = {
      description: "ignored",
      devmap_store: { current_schema_version: 30, min_reader_schema_version: 30 },
      dc_store: { schema_version: 11, workbench_schema: 17 },
      dc_grep: { schema_version: 1, cache_schema: 4 },
    };
    const same = { ...base, description: "different prose" };
    assert.deepEqual(diffSchemas(base, same), { changed: false, breaking: false, changedKeys: [] });

    const cacheOnly = { ...base, dc_grep: { schema_version: 1, cache_schema: 5 } };
    assert.deepEqual(diffSchemas(base, cacheOnly), {
      changed: true,
      breaking: false,
      changedKeys: ["dc_grep.cache_schema"],
    });

    const storeBump = {
      ...base,
      devmap_store: { current_schema_version: 34, min_reader_schema_version: 30 },
    };
    assert.deepEqual(diffSchemas(base, storeBump), {
      changed: true,
      breaking: true,
      changedKeys: ["devmap_store.current_schema_version"],
    });
  });

  it("updates rust/Cargo.toml, package.json, package-lock.json, version.go, and docs/releases/vX.Y.Z.md", () => {
    const dir = mkdtempSync(path.join(tmpdir(), "dc-release-train-"));
    try {
      mkdirSync(path.join(dir, "rust"), { recursive: true });
      mkdirSync(path.join(dir, "backend", "go_orchestrator", "devcouncil", "version"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "Cargo.toml"),
        '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "0.2.5"\nedition = "2021"\n',
      );
      writeFileSync(path.join(dir, "package.json"), JSON.stringify({ name: "devcouncil", version: "0.2.5" }, null, 2));
      writeFileSync(
        path.join(dir, "package-lock.json"),
        JSON.stringify({ name: "devcouncil", version: "0.2.5", packages: { "": { version: "0.2.5" } } }, null, 2),
      );
      writeFileSync(
        path.join(dir, "backend", "go_orchestrator", "devcouncil", "version", "version.go"),
        'package version\n\nconst Version = "0.2.5"\n',
      );

      const plan = {
        shouldRelease: true,
        reasons: ["schema-versions changed: devmap_store.current_schema_version"],
        currentVersion: "0.2.5",
        latestTag: "v0.2.3",
        commitLag: 120,
        maxCommits: 50,
        schemaDiff: { changed: true, breaking: true, changedKeys: ["devmap_store.current_schema_version"] },
        bump: "minor",
        nextVersion: "0.3.0",
        nextTag: "v0.3.0",
        schemas: {
          devmap_store: { current_schema_version: 34, min_reader_schema_version: 30 },
          devmap_formats: { extraction_schema_version: "118", code_graph_schema_version: 2, stack_lease_format: 2 },
          dc_store: { schema_version: 11, workbench_schema: 18 },
          dc_verify: { schema_version: 2, evidence_schema_version: 1 },
          dc_grep: { schema_version: 1, cache_schema: 4 },
        },
        recentSubjects: ["abc1234 feat: bump store schema to 34"],
      };

      const touched = prepareReleaseFiles(dir, plan);
      assert.deepEqual(touched, [
        "rust/Cargo.toml",
        "package.json",
        "package-lock.json",
        "backend/go_orchestrator/devcouncil/version/version.go",
        "docs/releases/v0.3.0.md",
      ]);

      assert.match(readFileSync(path.join(dir, "rust", "Cargo.toml"), "utf8"), /version = "0\.3\.0"/);
      assert.equal(JSON.parse(readFileSync(path.join(dir, "package.json"), "utf8")).version, "0.3.0");
      assert.equal(JSON.parse(readFileSync(path.join(dir, "package-lock.json"), "utf8")).packages[""].version, "0.3.0");
      assert.match(
        readFileSync(path.join(dir, "backend", "go_orchestrator", "devcouncil", "version", "version.go"), "utf8"),
        /const Version = "0\.3\.0"/,
      );
      const notes = readFileSync(path.join(dir, "docs", "releases", "v0.3.0.md"), "utf8");
      assert.ok(notes.includes("0.3.0"));
      assert.ok(notes.includes("v0.3.0"));
      assert.ok(notes.includes("current **34**"));
      assert.equal(notes, renderReleaseNotes(plan));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
