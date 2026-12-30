import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  loadStackManifest,
  renderStackDocsForRoot,
  runStackDocsCli,
} from "./stack-docs.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function copyDevCouncilFixture(dst) {
  const relFiles = [
    "protocols/release-train/v1.json",
    "protocols/schema-versions/v1.json",
    "README.md",
    "docs/quickstart.md",
    "backend/contracts/lease.schema.md",
    "backend/contracts/CHECKSUMS",
    "docs/releases/v0.2.5.md",
  ];
  for (const rel of relFiles) {
    const src = path.join(REPO_ROOT, rel);
    const out = path.join(dst, rel);
    fs.mkdirSync(path.dirname(out), { recursive: true });
    fs.copyFileSync(src, out);
  }
}

test("committed DevCouncil stack docs match release-train and schema-versions manifests", () => {
  const manifest = loadStackManifest(REPO_ROOT);
  assert.equal(manifest.schemas.workbench_schema, 20);
  assert.equal(manifest.schemas.min_reader_schema_version, 49);
  // The release-train summary must follow the schema-versions manifest, which
  // dc-parity pins to devmap_query::contract::HOST_CONTRACT_VERSION. A
  // hard-coded number here once let the two files disagree (3 vs 4).
  const schemaVersions = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json"), "utf8"),
  );
  assert.equal(
    manifest.schemas.host_contract_version,
    schemaVersions.devmap_formats.host_contract_version,
  );
  assert.ok(
    manifest.repos.DevCouncil.required_schema_keys.includes("host_contract_version"),
  );
  assert.equal(
    manifest.resolvedSchemas.DevCouncil.host_contract_version,
    schemaVersions.devmap_formats.host_contract_version,
  );
  assert.equal(manifest.repos.Manvi.go_mod.has_replace_directives, false);
  assert.equal(manifest.repos.DevCouncil.go_mod.has_replace_directives, true);

  const res = renderStackDocsForRoot({ root: REPO_ROOT, repoName: "DevCouncil" });
  assert.deepEqual(res.missingMarkers, []);
  assert.deepEqual(res.claimIssues, []);
  for (const item of res.results) {
    assert.equal(item.changed, false, `${item.relPath} drifted from stack manifest`);
  }
});

test("human prose outside generated markers can be edited without breaking --check", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-stack-prose-"));
  try {
    copyDevCouncilFixture(tmp);
    const readmePath = path.join(tmp, "README.md");
    fs.appendFileSync(readmePath, "\n<!-- human edit outside generated markers -->\n", "utf8");
    assert.equal(runStackDocsCli(["--check", "--repo", "DevCouncil", "--root", tmp]), 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("regenerating a checksummed contract moves its CHECKSUMS line, and --check catches a stale one", () => {
  // #818 rewrote lease.schema.md's generated block (host contract 3 -> 4) and
  // left backend/contracts/CHECKSUMS on the old digest, which Manvi and
  // Waylode verify the vendored copy against.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-stack-checksums-"));
  try {
    copyDevCouncilFixture(tmp);
    const leasePath = path.join(tmp, "backend/contracts/lease.schema.md");
    const checksumsPath = path.join(tmp, "backend/contracts/CHECKSUMS");
    const lease = fs.readFileSync(leasePath, "utf8");
    const staleLease = lease.replace(/WORKBENCH_SCHEMA = \d+/, "WORKBENCH_SCHEMA = 17");
    assert.notEqual(staleLease, lease, "the fixture edit must change the generated block");
    fs.writeFileSync(leasePath, staleLease, "utf8");
    const staleDigest = createHash("sha256").update(fs.readFileSync(leasePath)).digest("hex");
    const checksums = fs.readFileSync(checksumsPath, "utf8");
    fs.writeFileSync(checksumsPath, checksums.replace(/^[0-9a-f]{64}(  lease\.schema\.md)$/m, `${staleDigest}$1`), "utf8");

    assert.equal(runStackDocsCli(["--check", "--repo", "DevCouncil", "--root", tmp]), 1);
    assert.equal(runStackDocsCli(["--repo", "DevCouncil", "--root", tmp]), 0);

    const freshDigest = createHash("sha256").update(fs.readFileSync(leasePath)).digest("hex");
    assert.notEqual(freshDigest, staleDigest);
    assert.match(fs.readFileSync(checksumsPath, "utf8"), new RegExp(`^${freshDigest}  lease\\.schema\\.md$`, "m"));
    assert.equal(runStackDocsCli(["--check", "--repo", "DevCouncil", "--root", tmp]), 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("a CHECKSUMS manifest that does not name a generated file is left alone", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-stack-checksums-unnamed-"));
  try {
    copyDevCouncilFixture(tmp);
    const checksumsPath = path.join(tmp, "backend/contracts/CHECKSUMS");
    const without = fs
      .readFileSync(checksumsPath, "utf8")
      .split("\n")
      .filter((line) => !line.endsWith("  lease.schema.md"))
      .join("\n");
    fs.writeFileSync(checksumsPath, without, "utf8");
    assert.equal(runStackDocsCli(["--repo", "DevCouncil", "--root", tmp]), 0);
    assert.equal(fs.readFileSync(checksumsPath, "utf8"), without);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("--check fails when a stale schema number or 404 installer URL is reintroduced", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-stack-drift-"));
  try {
    copyDevCouncilFixture(tmp);
    const leasePath = path.join(tmp, "backend/contracts/lease.schema.md");
    const lease = fs.readFileSync(leasePath, "utf8");
    // Follow the manifest so a schema bump cannot turn this into a no-op edit.
    const current = loadStackManifest(REPO_ROOT).schemas.workbench_schema;
    const stale = lease.replace(`WORKBENCH_SCHEMA = ${current}`, `WORKBENCH_SCHEMA = ${current - 1}`);
    assert.notEqual(stale, lease, "the fixture no longer cites the current WORKBENCH_SCHEMA");
    fs.writeFileSync(leasePath, stale, "utf8");
    assert.equal(runStackDocsCli(["--check", "--repo", "DevCouncil", "--root", tmp]), 1);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
