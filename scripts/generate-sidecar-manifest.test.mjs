import assert from "node:assert/strict";
import crypto from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildSignedDevmapManifest,
  canonicalSidecarManifestPayload,
  DEVMAP_TARGETS,
  parseSigningKey,
  readSchemaVersions,
  STANDALONE_BUNDLE_TARGETS,
} from "./generate-sidecar-manifest.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const GOLDEN_PATH = path.join(REPO_ROOT, "protocols", "sidecar-manifest", "golden.v1.json");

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

test("canonical golden fixture matches 6-line payload bytes, Ed25519 signatures, and DEVMAP_TARGETS", () => {
  const golden = JSON.parse(readFileSync(GOLDEN_PATH, "utf8"));
  assert.equal(golden.schema_version, 1);

  const privateKey = parseSigningKey(golden.test_keypair.seed_hex);
  const publicKey = crypto.createPublicKey(privateKey);
  const spki = publicKey.export({ format: "der", type: "spki" });
  assert.equal(spki.subarray(spki.length - 32).toString("hex"), golden.test_keypair.public_key_hex);

  for (const key of ["devmap", "manvi"]) {
    const entry = golden[key];
    const payload = canonicalSidecarManifestPayload(entry.manifest);
    assert.equal(payload.toString("utf8"), entry.canonical_payload);
    assert.equal(
      crypto.createHash("sha256").update(payload).digest("hex"),
      entry.canonical_payload_sha256,
    );
    const sig = Buffer.from(entry.manifest.signature, "base64");
    assert.equal(sig.length, 64);
    assert.equal(crypto.verify(null, payload, publicKey, sig), true);
    assert.equal(crypto.sign(null, payload, privateKey).toString("base64"), entry.manifest.signature);

    // Tampering with workbench_schema invalidates the signature.
    const tampered = { ...entry.manifest, workbench_schema: entry.manifest.workbench_schema + 1 };
    assert.equal(crypto.verify(null, canonicalSidecarManifestPayload(tampered), publicKey, sig), false);
  }

  // Verify golden devmap targets & formats align with DEVMAP_TARGETS (including Windows .zip).
  assert.deepEqual(
    golden.devmap.manifest.assets.map((a) => ({ target: a.target, assetName: a.asset_name, format: a.format })),
    DEVMAP_TARGETS,
  );
  // Verify golden manvi excludes Windows and uses Linux -musl raw targets.
  assert.ok(golden.manvi.manifest.assets.every((a) => !a.target.includes("windows") && a.format === "raw"));
});

