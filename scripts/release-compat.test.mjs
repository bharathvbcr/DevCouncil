import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildCompatManifest,
  REQUIRED_ANALYSIS_BINARIES,
  validateCompatManifest,
} from "./release-compat.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

describe("DevCouncil release-compat.json contract", () => {
  it("builds a valid manifest with schemas from protocols/schema-versions/v1.json and all five analysis binaries", () => {
    const dir = mkdtempSync(path.join(tmpdir(), "dc-release-compat-"));
    try {
      writeFileSync(path.join(dir, "devmap-cli-installer.sh"), "#!/bin/sh\n", "utf8");
      writeFileSync(path.join(dir, "devmap-cli-installer.ps1"), "# ps1\n", "utf8");
      writeFileSync(path.join(dir, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz"), "archive-bytes", "utf8");
      writeFileSync(path.join(dir, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz.sha256"), "ignored", "utf8");

      const commit = "cc203919bf8bde1f95d77e65649f8249374d5753";
      const manifest = buildCompatManifest({
        root: REPO_ROOT,
        tag: "v0.2.5",
        commit,
        artifactsDir: dir,
        generatedAt: "2026-12-15T00:00:00Z",
      });

      const expectedSchemas = JSON.parse(
        readFileSync(path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json"), "utf8"),
      );

      assert.equal(manifest.schema_version, 1);
      assert.equal(manifest.tag, "v0.2.5");
      assert.equal(manifest.version, "0.2.5");
      assert.equal(manifest.commit, commit);
      assert.deepEqual(manifest.schemas.dc_store, expectedSchemas.dc_store);
      assert.deepEqual(manifest.schemas.devmap_store, expectedSchemas.devmap_store);
      assert.deepEqual(manifest.analysis_binaries, [...REQUIRED_ANALYSIS_BINARIES]);
      assert.ok(manifest.analysis_binaries.includes("dcredact"));
      assert.ok(manifest.companion_binaries.includes("dcredact"));
      assert.equal(manifest.installers.length, 2);
      assert.equal(manifest.archives.length, 1);
      assert.doesNotThrow(() => validateCompatManifest(manifest, "v0.2.5"));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects manifests missing dcredact, invalid tags, or malformed SHAs", () => {
    const dir = mkdtempSync(path.join(tmpdir(), "dc-release-compat-bad-"));
    try {
      writeFileSync(path.join(dir, "devmap-cli-installer.sh"), "#!/bin/sh\n", "utf8");
      writeFileSync(path.join(dir, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz"), "archive", "utf8");
      const valid = buildCompatManifest({
        root: REPO_ROOT,
        tag: "v0.2.5",
        commit: "cc203919bf8bde1f95d77e65649f8249374d5753",
        artifactsDir: dir,
      });

      assert.throws(
        () =>
          validateCompatManifest({
            ...valid,
            analysis_binaries: ["devmap", "dcstore", "dcverify", "dcgrep"],
          }),
        /missing required binary: dcredact/,
      );
      assert.throws(
        () =>
          validateCompatManifest({
            ...valid,
            companion_binaries: ["dcstore", "dcverify", "dcgrep"],
          }),
        /missing required binary: dcredact/,
      );
      assert.throws(
        () => validateCompatManifest({ ...valid, tag: "main" }),
        /invalid release tag/,
      );
      assert.throws(
        () => validateCompatManifest({ ...valid, commit: "short" }),
        /invalid 40-char commit SHA/,
      );
      assert.throws(
        () =>
          validateCompatManifest({
            ...valid,
            schemas: { devmap_store: valid.schemas.devmap_store },
          }),
        /missing schemas\.dc_store/,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("wires release-compat.json generation into .github/workflows/release.yml before release upload", () => {
    const wf = readFileSync(path.join(REPO_ROOT, ".github", "workflows", "release.yml"), "utf8");
    const genIdx = wf.indexOf("scripts/release-compat.mjs");
    const pubIdx = wf.indexOf("Publish GitHub Release notes and archives");
    assert.ok(genIdx !== -1, "release.yml must generate release-compat.json via scripts/release-compat.mjs");
    assert.ok(pubIdx !== -1 && genIdx < pubIdx, "release-compat.json must be generated before publishing the release");
  });
});
