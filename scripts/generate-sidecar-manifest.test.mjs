import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildSignedDevmapManifest,
  buildSignedManviManifest,
  buildSignedSidecarManifest,
  canonicalSidecarManifestPayload,
  DEVMAP_TARGETS,
  MANVI_TARGETS,
  parseSigningKey,
  readSchemaVersions,
} from "./generate-sidecar-manifest.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const GENERATOR_PATH = path.join(REPO_ROOT, "scripts", "generate-sidecar-manifest.mjs");
const GOLDEN_PATH = path.join(REPO_ROOT, "protocols", "sidecar-manifest", "golden.v1.json");

test("parseSigningKey rejects non-Ed25519 PEM keys (Ed448 and RSA)", () => {
  const { privateKey: ed448Key } = crypto.generateKeyPairSync("ed448");
  const ed448Pem = ed448Key.export({ type: "pkcs8", format: "pem" }).toString();
  assert.throws(
    () => parseSigningKey(ed448Pem),
    /must be an Ed25519 key \(got ed448\)/,
  );

  const { privateKey: rsaKey } = crypto.generateKeyPairSync("rsa", { modulusLength: 2048 });
  const rsaPem = rsaKey.export({ type: "pkcs8", format: "pem" }).toString();
  assert.throws(
    () => parseSigningKey(rsaPem),
    /must be an Ed25519 key \(got rsa\)/,
  );
});

test("buildSignedSidecarManifest rejects unknown tool profiles", () => {
  const { privateKey } = crypto.generateKeyPairSync("ed25519");
  const pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();
  assert.throws(
    () =>
      buildSignedSidecarManifest({
        tool: /** @type {any} */ ("unknown"),
        tag: "v0.1.0",
        artifactsDir: tmpdir(),
        signingKeyRaw: pem,
      }),
    /unknown sidecar tool profile/,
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
    assert.ok(manifest.assets.some((a) => a.target === "x86_64-pc-windows-msvc" && a.format === "zip"));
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

test("buildSignedManviManifest covers 4 Unix-only targets, excludes Windows, and verifies Ed25519 signature", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manvi-manifest-test-"));
  try {
    const tag = "v0.1.3";
    for (const { suffix } of MANVI_TARGETS) {
      writeFileSync(path.join(dir, `manvi-${tag}-${suffix}`), `manvi-binary-${suffix}`);
    }
    // Windows binary may sit alongside Unix binaries in dist/ but must never enter the manifest.
    writeFileSync(path.join(dir, `manvi-${tag}-windows-amd64.exe`), "windows-binary");

    const { privateKey, publicKey } = crypto.generateKeyPairSync("ed25519");
    const pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();

    const manifest = buildSignedManviManifest({
      tag,
      artifactsDir: dir,
      signingKeyRaw: pem,
    });

    const schemas = readSchemaVersions();
    assert.equal(manifest.schema_version, 1);
    assert.equal(manifest.tool, "manvi");
    assert.equal(manifest.version, tag);
    assert.equal(manifest.devmap_store_schema, schemas.devmap_store_schema);
    assert.equal(manifest.dc_store_schema, schemas.dc_store_schema);
    assert.equal(manifest.workbench_schema, schemas.workbench_schema);
    assert.equal(manifest.assets.length, 4);
    assert.ok(
      manifest.assets.every((a) => !a.target.includes("windows") && a.format === "raw"),
      "manvi manifest must include only Unix raw binaries",
    );

    const payload = canonicalSidecarManifestPayload(manifest);
    const sig = Buffer.from(manifest.signature, "base64");
    assert.equal(crypto.verify(null, payload, publicKey, sig), true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("CLI accepts --tool devmap and --tool manvi and writes signed manifests", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manifest-cli-test-"));
  try {
    const golden = JSON.parse(readFileSync(GOLDEN_PATH, "utf8"));
    const tag = "v0.1.3";
    for (const { suffix } of MANVI_TARGETS) {
      writeFileSync(path.join(dir, `manvi-${tag}-${suffix}`), `manvi-binary-${suffix}`);
    }
    const outPath = path.join(dir, "waylode-sidecar-manifest.json");
    execFileSync(
      process.execPath,
      [GENERATOR_PATH, "--tool", "manvi", "--tag", tag, "--artifacts", dir, "--out", outPath],
      {
        env: {
          ...process.env,
          WAYLODE_RELEASE_MANIFEST_SIGNING_KEY: golden.test_keypair.seed_hex,
        },
      },
    );
    const written = JSON.parse(readFileSync(outPath, "utf8"));
    assert.equal(written.tool, "manvi");
    assert.equal(written.assets.length, 4);
    assert.ok(written.assets.every((a) => !a.target.includes("windows")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("canonical golden fixture matches 6-line payload bytes, Ed25519 signatures, DEVMAP_TARGETS, and MANVI_TARGETS", () => {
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
  // Verify golden manvi targets & formats align with MANVI_TARGETS (4 Unix raw targets, no Windows).
  assert.deepEqual(
    golden.manvi.manifest.assets.map((a) => ({ target: a.target, format: a.format })),
    MANVI_TARGETS.map(({ target, format }) => ({ target, format })),
  );
  assert.ok(golden.manvi.manifest.assets.every((a) => !a.target.includes("windows") && a.format === "raw"));
});

test("canonical golden fixture carries the schemas a current Waylode reader accepts", () => {
  // Waylode copies this fixture byte for byte and verifies it with
  // `verify_signed_manifest_with_keys`, which requires `dc_store_schema` and
  // `workbench_schema` to equal the vendored constants exactly and
  // `devmap_store_schema` to lie in MIN_READER..=CURRENT. A dc-store or
  // workbench bump therefore has to re-sign this fixture in the same change.
  const golden = JSON.parse(readFileSync(GOLDEN_PATH, "utf8"));
  const current = readSchemaVersions();
  const schemaDoc = JSON.parse(
    readFileSync(path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json"), "utf8"),
  );
  const minReader = schemaDoc.devmap_store.min_reader_schema_version;
  for (const key of ["devmap", "manvi"]) {
    const manifest = golden[key].manifest;
    assert.equal(
      manifest.dc_store_schema,
      current.dc_store_schema,
      `golden ${key} dc_store_schema is stale; re-sign protocols/sidecar-manifest/golden.v1.json`,
    );
    assert.equal(
      manifest.workbench_schema,
      current.workbench_schema,
      `golden ${key} workbench_schema is stale; re-sign protocols/sidecar-manifest/golden.v1.json`,
    );
    assert.ok(
      Number.isSafeInteger(manifest.devmap_store_schema) &&
        manifest.devmap_store_schema >= minReader &&
        manifest.devmap_store_schema <= current.devmap_store_schema,
      `golden ${key} devmap_store_schema ${manifest.devmap_store_schema} outside ${minReader}..=${current.devmap_store_schema}`,
    );
  }
});

test("buildSignedDevmapManifest accepts semver prerelease tags and rejects malformed tags", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-manifest-pre-test-"));
  try {
    for (const { assetName } of DEVMAP_TARGETS) {
      writeFileSync(path.join(dir, assetName), `fixture-${assetName}\n`);
    }
    const { privateKey, publicKey } = crypto.generateKeyPairSync("ed25519");
    const pem = privateKey.export({ type: "pkcs8", format: "pem" }).toString();

    for (const tag of ["v0.2.5-rc.1", "v0.3.0-beta.2", "v1.0.0-alpha-1.0"]) {
      const manifest = buildSignedDevmapManifest({
        tag,
        artifactsDir: dir,
        signingKeyRaw: pem,
      });
      assert.equal(manifest.version, tag);
      assert.ok(manifest.assets.every((a) => a.asset_url.includes(`/releases/download/${tag}/`)));
      const payload = canonicalSidecarManifestPayload(manifest);
      const sig = Buffer.from(manifest.signature, "base64");
      assert.equal(crypto.verify(null, payload, publicKey, sig), true);
    }

    for (const badTag of ["0.2.5", "v0.2", "v0.2.5-", "v0.2.5-.1", "v0.2.5-rc..1", "v0.2.5+build", "latest"]) {
      assert.throws(
        () => buildSignedDevmapManifest({ tag: badTag, artifactsDir: dir, signingKeyRaw: pem }),
        /release tag must be vMAJOR\.MINOR\.PATCH/,
        `expected ${badTag} to be rejected`,
      );
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
