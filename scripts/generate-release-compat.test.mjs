import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import {
  ANALYSIS_BINARIES,
  COMPANION_BINARIES,
  SHARED_RUST_CRATES,
  buildCompatManifest,
  readSchemas,
  readSharedCrates,
} from "./generate-release-compat.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const FAKE_SHA = "770d3f8fb67f4cbed451735f32e5506b08644ee1";

describe("generate-release-compat", () => {
  it("reads authoritative schema versions from Rust sources", () => {
    const schemas = readSchemas(ROOT);
    assert.ok(Number.isInteger(schemas.dc_store.schema_version) && schemas.dc_store.schema_version >= 11);
    assert.ok(Number.isInteger(schemas.dc_store.workbench_schema) && schemas.dc_store.workbench_schema >= 19);
    assert.ok(Number.isInteger(schemas.devmap_store.current_schema_version) && schemas.devmap_store.current_schema_version >= 42);
    assert.ok(Number.isInteger(schemas.devmap_store.min_reader_schema_version) && schemas.devmap_store.min_reader_schema_version >= 30);
    assert.match(schemas.devmap_store.extraction_schema_version, /^\d+$/);
  });

  it("enumerates all 12 shared Rust crates with versions and editions", () => {
    const crates = readSharedCrates(ROOT);
    assert.equal(crates.length, SHARED_RUST_CRATES.length);
    for (const c of crates) {
      assert.match(c.version, /^\d+\.\d+\.\d+/);
      assert.ok(c.edition === "2021" || c.edition === "2024", `unexpected edition for ${c.name}: ${c.edition}`);
      assert.equal(c.path, `rust/${c.name}`);
    }
  });

  it("builds a valid manifest for both stable and rolling pre-release tags", () => {
    const dir = mkdtempSync(path.join(tmpdir(), "dc-compat-"));
    try {
      writeFileSync(path.join(dir, "devmap-cli-installer.sh"), "#!/bin/sh\necho ok\n");
      writeFileSync(path.join(dir, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz"), "archive-bytes");
      writeFileSync(path.join(dir, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz.sha256"), "ignored");

      for (const tag of ["v0.2.5", "v0.2.5-rolling.20261216"]) {
        const manifest = buildCompatManifest({
          root: ROOT,
          tag,
          commit: FAKE_SHA,
          artifactsDir: dir,
        });
        assert.equal(manifest.schema_version, 1);
        assert.equal(manifest.tag, tag);
        assert.equal(manifest.commit, FAKE_SHA);
        assert.equal(manifest.go_module.path, "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator");
        assert.equal(manifest.go_module.tag, `backend/go_orchestrator/${tag}`);
        assert.deepEqual(manifest.analysis_binaries, [...ANALYSIS_BINARIES]);
        assert.deepEqual(manifest.companion_binaries, [...COMPANION_BINARIES]);
        assert.equal(manifest.installers.length, 1);
        assert.equal(manifest.installers[0].name, "devmap-cli-installer.sh");
        assert.match(manifest.installers[0].sha256, /^[0-9a-f]{64}$/);
        assert.equal(manifest.archives.length, 1);
        assert.equal(manifest.archives[0].name, "devmap-cli-x86_64-unknown-linux-gnu.tar.xz");
        assert.match(manifest.archives[0].sha256, /^[0-9a-f]{64}$/);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects malformed tags and commit SHAs", () => {
    assert.throws(() => buildCompatManifest({ root: ROOT, tag: "0.2.5", commit: FAKE_SHA }), /invalid release tag/);
    assert.throws(() => buildCompatManifest({ root: ROOT, tag: "v0.2.5", commit: "abc123" }), /invalid 40-char commit/);
  });
});
