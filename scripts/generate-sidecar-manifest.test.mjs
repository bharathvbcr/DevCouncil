import assert from "node:assert/strict";
import crypto from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import {
  buildSignedDevmapManifest,
  canonicalSidecarManifestPayload,
  DEVMAP_TARGETS,
  parseSigningKey,
  readSchemaVersions,
} from "./generate-sidecar-manifest.mjs";

test("parseSigningKey rejects non-Ed25519 PEM keys", () => {
  const { privateKey } = crypto.generateKeyPairSync("ed448");
  const ed448Pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();
  assert.throws(
    () => parseSigningKey(ed448Pem),
    /must be an Ed25519 key \(got ed448\)/,
  );
});

test("buildSignedDevmapManifest covers all 5 targets, embeds schemas, and verifies Ed25519 signature", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manifest-test-"));
  try {
    for (const { assetName } of DEVMAP_TARGETS) {
      writeFileSync(path.join(dir, assetName), `fixture-${assetName}\n`);
    }
    const { privateKey, publicKey } = crypto.generateKeyPairSync("ed25519");
    const pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();

    const manifest = buildSignedDevmapManifest({
      tag: "v0.3.0",
      artifactsDir: dir,
      signingKeyRaw: pem,
    });

    const schemas = readSchemaVersions();
    assert.equal(manifest.schema_version, 1);
    assert.equal(manifest.tool, "devmap");
    assert.equal(manifest.version, "v0.3.0");
    assert.equal(manifest.devmap_store_schema, schemas.devmap_store_schema);
    assert.equal(manifest.dc_store_schema, schemas.dc_store_schema);
    assert.equal(manifest.workbench_schema, schemas.workbench_schema);
    assert.equal(manifest.assets.length, 5);
    assert.ok(manifest.assets.some((a) => a.target === "aarch64-unknown-linux-gnu"));

    const payload = canonicalSidecarManifestPayload(manifest);
    const sig = Buffer.from(manifest.signature, "base64");
    assert.equal(crypto.verify(null, payload, publicKey, sig), true);

    // Tampering invalidates the signature.
    manifest.assets[0].sha256 = "0".repeat(64);
    assert.equal(crypto.verify(null, canonicalSidecarManifestPayload(manifest), publicKey, sig), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("canonicalSidecarManifestPayload includes workbench_schema and reproduces golden contract signature", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manifest-golden-"));
  try {
    for (const { assetName } of DEVMAP_TARGETS) {
      writeFileSync(path.join(dir, assetName), `golden-devmap-fixture:${assetName}\n`);
    }
    const schemaFile = path.join(dir, "v1.json");
    writeFileSync(
      schemaFile,
      JSON.stringify({
        devmap_store: { current_schema_version: 45 },
        dc_store: { schema_version: 11, workbench_schema: 19 },
      }),
    );
    // Test-only Ed25519 seed (never used in production); matches Waylode Rust golden test.
    const testOnlySeedHex = "42".repeat(32);
    const manifest = buildSignedDevmapManifest({
      tag: "v0.3.0",
      artifactsDir: dir,
      signingKeyRaw: testOnlySeedHex,
      schemaFile,
    });
    const payloadText = canonicalSidecarManifestPayload(manifest).toString("utf8");
    assert.ok(
      payloadText.startsWith(
        "waylode-sidecar-manifest-v1\ntool=devmap\nversion=v0.3.0\ndevmap_store_schema=45\ndc_store_schema=11\nworkbench_schema=19\n",
      ),
      `unexpected canonical header:\n${payloadText}`,
    );
    assert.equal(
      manifest.signature,
      "82ddubkFggCk/QSGR3K9uOjMGV/50o5rT0ljKJMU7U0pec6NFhuWr7ng2/EXsTiqareFQ+hiZ8MeAxRUij5fDQ==",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
