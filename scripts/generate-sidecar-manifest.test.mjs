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
  STANDALONE_BUNDLE_TARGETS,
} from "./generate-sidecar-manifest.mjs";

test("parseSigningKey rejects non-Ed25519 PEM keys", () => {
  const { privateKey } = crypto.generateKeyPairSync("ed448");
  const ed448Pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();
  assert.throws(
    () => parseSigningKey(ed448Pem),
    /must be an Ed25519 key \(got ed448\)/,
  );
});

test("buildSignedDevmapManifest covers all devmap and standalone suite targets, embeds schemas, and verifies Ed25519 signature", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manifest-test-"));
  try {
    const tag = "v0.3.0";
    for (const { assetName } of DEVMAP_TARGETS) {
      writeFileSync(path.join(dir, assetName), `fixture-${assetName}\n`);
    }
    for (const { suffix, format } of STANDALONE_BUNDLE_TARGETS) {
      const assetName = `devcouncil_${tag}_${suffix}.${format}`;
      writeFileSync(path.join(dir, assetName), `fixture-${assetName}\n`);
    }
    const { privateKey, publicKey } = crypto.generateKeyPairSync("ed25519");
    const pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();

    const manifest = buildSignedDevmapManifest({
      tag,
      artifactsDir: dir,
      signingKeyRaw: pem,
    });

    const schemas = readSchemaVersions();
    assert.equal(manifest.schema_version, 1);
    assert.equal(manifest.tool, "devmap");
    assert.equal(manifest.version, tag);
    assert.equal(manifest.devmap_store_schema, schemas.devmap_store_schema);
    assert.equal(manifest.dc_store_schema, schemas.dc_store_schema);
    assert.equal(manifest.workbench_schema, schemas.workbench_schema);
    assert.equal(manifest.assets.length, 10);
    assert.ok(manifest.assets.some((a) => a.target === "aarch64-unknown-linux-gnu"));
    assert.ok(manifest.assets.some((a) => a.asset_name === `devcouncil_${tag}_linux_amd64.tar.gz`));
    assert.ok(manifest.assets.some((a) => a.asset_name === `devcouncil_${tag}_windows_amd64.zip`));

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
