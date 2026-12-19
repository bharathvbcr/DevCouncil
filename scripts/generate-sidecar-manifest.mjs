#!/usr/bin/env node
/**
 * Generate and Ed25519-sign `waylode-sidecar-manifest.json` for a DevCouncil
 * (`devmap`) release.
 *
 * Canonical payload format matches Waylode's
 * `src-tauri/src/tool_install/release.rs::canonical_sidecar_manifest_payload`:
 *
 *   waylode-sidecar-manifest-v1
 *   tool=devmap
 *   version=<tag>
 *   devmap_store_schema=<int>
 *   dc_store_schema=<int>
 *   workbench_schema=<int>
 *   asset=<target>|<asset_name>|<format>|<asset_url>|<sha256>
 *   ...
 *
 * Private signing keys are supplied strictly via the CI secret
 * `WAYLODE_RELEASE_MANIFEST_SIGNING_KEY` (PKCS8 PEM, base64 32-byte seed, or
 * 64-char hex seed) and never stored in any repository.
 */
import crypto from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_REPO_URL = "https://github.com/bharathvbcr/DevCouncil";

/** PKCS8 DER prefix for a raw 32-byte Ed25519 private seed (RFC 8410). */
const ED25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");

export const DEVMAP_TARGETS = Object.freeze([
  { target: "aarch64-apple-darwin", assetName: "devmap-cli-aarch64-apple-darwin.tar.xz", format: "tar.xz" },
  { target: "x86_64-apple-darwin", assetName: "devmap-cli-x86_64-apple-darwin.tar.xz", format: "tar.xz" },
  { target: "x86_64-unknown-linux-gnu", assetName: "devmap-cli-x86_64-unknown-linux-gnu.tar.xz", format: "tar.xz" },
  { target: "aarch64-unknown-linux-gnu", assetName: "devmap-cli-aarch64-unknown-linux-gnu.tar.xz", format: "tar.xz" },
  { target: "x86_64-pc-windows-msvc", assetName: "devmap-cli-x86_64-pc-windows-msvc.zip", format: "zip" },
]);

/**
 * Full standalone DevCouncil suite bundles (`devcouncil`, `devmap`, `dcstore`,
 * `dcverify`, `dcgrep`, `dcredact`) built by `build-standalone-bundles`.
 */
export const STANDALONE_BUNDLE_TARGETS = Object.freeze([
  { target: "aarch64-apple-darwin", suffix: "darwin_arm64", format: "tar.gz" },
  { target: "x86_64-apple-darwin", suffix: "darwin_amd64", format: "tar.gz" },
  { target: "x86_64-unknown-linux-gnu", suffix: "linux_amd64", format: "tar.gz" },
  { target: "aarch64-unknown-linux-gnu", suffix: "linux_arm64", format: "tar.gz" },
  { target: "x86_64-pc-windows-msvc", suffix: "windows_amd64", format: "zip" },
]);

/**
 * Parse an Ed25519 private key from PKCS8 PEM, base64 32-byte seed, or 64-hex seed.
 * @param {string} raw
 * @returns {crypto.KeyObject}
 */
export function parseSigningKey(raw) {
  const trimmed = raw.trim();
  if (!trimmed) throw new Error("WAYLODE_RELEASE_MANIFEST_SIGNING_KEY is empty");
  if (trimmed.includes("BEGIN PRIVATE KEY")) {
    const key = crypto.createPrivateKey({ key: trimmed, format: "pem", type: "pkcs8" });
    if (key.asymmetricKeyType !== "ed25519") {
      throw new Error(
        `WAYLODE_RELEASE_MANIFEST_SIGNING_KEY must be an Ed25519 key (got ${key.asymmetricKeyType ?? "unknown"})`,
      );
    }
    return key;
  }
  const seed = /^[0-9a-fA-F]{64}$/.test(trimmed)
    ? Buffer.from(trimmed, "hex")
    : Buffer.from(trimmed, "base64");
  if (seed.length !== 32) {
    throw new Error(`Ed25519 private key seed must be 32 bytes (got ${seed.length})`);
  }
  return crypto.createPrivateKey({
    key: Buffer.concat([ED25519_PKCS8_PREFIX, seed]),
    format: "der",
    type: "pkcs8",
  });
}

/**
 * Byte-for-byte identical to Waylode's `canonical_sidecar_manifest_payload`.
 * @param {{
 *   schema_version: number,
 *   tool: string,
 *   version: string,
 *   devmap_store_schema?: number | null,
 *   dc_store_schema?: number | null,
 *   workbench_schema?: number | null,
 *   assets: Array<{ target: string, asset_name: string, format: string, asset_url: string, sha256: string }>
 * }} manifest
 * @returns {Buffer}
 */
export function canonicalSidecarManifestPayload(manifest) {
  const cmpStr = (/** @type {string} */ a, /** @type {string} */ b) => (a < b ? -1 : a > b ? 1 : 0);
  const sorted = [...manifest.assets].sort(
    (a, b) => cmpStr(a.target, b.target) || cmpStr(a.asset_name, b.asset_name),
  );
  const opt = (/** @type {number | null | undefined} */ v) =>
    v === null || v === undefined ? "" : String(v);
  let out =
    `waylode-sidecar-manifest-v${manifest.schema_version}\n` +
    `tool=${manifest.tool.trim()}\n` +
    `version=${manifest.version.trim()}\n` +
    `devmap_store_schema=${opt(manifest.devmap_store_schema)}\n` +
    `dc_store_schema=${opt(manifest.dc_store_schema)}\n` +
    `workbench_schema=${opt(manifest.workbench_schema)}\n`;
  for (const entry of sorted) {
    out += `asset=${entry.target.trim()}|${entry.asset_name.trim()}|${entry.format.trim().toLowerCase()}|${entry.asset_url.trim()}|${entry.sha256.trim().toLowerCase()}\n`;
  }
  return Buffer.from(out, "utf8");
}

/**
 * Read schema versions from `protocols/schema-versions/v1.json`.
 * @param {string} [schemaFile]
 */
export function readSchemaVersions(schemaFile = path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json")) {
  const doc = JSON.parse(readFileSync(schemaFile, "utf8"));
  const devmap_store_schema = doc?.devmap_store?.current_schema_version;
  const dc_store_schema = doc?.dc_store?.schema_version;
  const workbench_schema = doc?.dc_store?.workbench_schema;
  for (const [k, v] of Object.entries({ devmap_store_schema, dc_store_schema, workbench_schema })) {
    if (!Number.isSafeInteger(v) || v <= 0) {
      throw new Error(`invalid ${k} in ${schemaFile}: ${JSON.stringify(v)}`);
    }
  }
  return { devmap_store_schema, dc_store_schema, workbench_schema };
}

/**
 * Build and sign a `SignedReleaseManifest` for DevCouncil's `devmap` release.
 * @param {{
 *   tag: string,
 *   artifactsDir: string,
 *   signingKeyRaw: string,
 *   repoUrl?: string,
 *   schemaFile?: string,
 * }} opts
 */
export function buildSignedDevmapManifest(opts) {
  const { tag, artifactsDir, signingKeyRaw, repoUrl = DEFAULT_REPO_URL, schemaFile } = opts;
  if (!/^v\d+\.\d+\.\d+$/.test(tag)) {
    throw new Error(`release tag must be vMAJOR.MINOR.PATCH, got ${JSON.stringify(tag)}`);
  }
  const schemas = readSchemaVersions(schemaFile);
  const baseUrl = repoUrl.replace(/\/+$/, "");

  const assets = DEVMAP_TARGETS.map(({ target, assetName, format }) => {
    const filePath = path.join(artifactsDir, assetName);
    if (!existsSync(filePath)) {
      throw new Error(`missing required devmap release artifact: ${filePath}`);
    }
    const sha256 = crypto.createHash("sha256").update(readFileSync(filePath)).digest("hex");
    return {
      target,
      asset_name: assetName,
      asset_url: `${baseUrl}/releases/download/${tag}/${assetName}`,
      sha256,
      format,
    };
  });

  for (const { target, suffix, format } of STANDALONE_BUNDLE_TARGETS) {
    const assetName = `devcouncil_${tag}_${suffix}.${format}`;
    const filePath = path.join(artifactsDir, assetName);
    if (!existsSync(filePath)) {
      throw new Error(`missing required devcouncil standalone bundle artifact: ${filePath}`);
    }
    const sha256 = crypto.createHash("sha256").update(readFileSync(filePath)).digest("hex");
    assets.push({
      target,
      asset_name: assetName,
      asset_url: `${baseUrl}/releases/download/${tag}/${assetName}`,
      sha256,
      format,
    });
  }

  const manifest = {
    schema_version: 1,
    tool: "devmap",
    version: tag,
    devmap_store_schema: schemas.devmap_store_schema,
    dc_store_schema: schemas.dc_store_schema,
    workbench_schema: schemas.workbench_schema,
    signature: "",
    assets,
  };

  const privateKey = parseSigningKey(signingKeyRaw);
  const publicKey = crypto.createPublicKey(privateKey);
  const payload = canonicalSidecarManifestPayload(manifest);
  const sig = crypto.sign(null, payload, privateKey);
  if (!crypto.verify(null, payload, publicKey, sig)) {
    throw new Error("internal error: generated Ed25519 signature failed self-verification");
  }
  manifest.signature = sig.toString("base64");
  return manifest;
}

function parseCliArgs(argv) {
  let tag = "";
  let artifactsDir = "";
  let outPath = "";
  let repoUrl = DEFAULT_REPO_URL;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--tag" && argv[i + 1]) tag = argv[++i];
    else if (arg === "--artifacts" && argv[i + 1]) artifactsDir = argv[++i];
    else if (arg === "--out" && argv[i + 1]) outPath = argv[++i];
    else if (arg === "--repo-url" && argv[i + 1]) repoUrl = argv[++i];
    else throw new Error(`unknown argument: ${arg}`);
  }
  if (!tag || !artifactsDir || !outPath) {
    throw new Error("usage: generate-sidecar-manifest.mjs --tag vX.Y.Z --artifacts DIR --out FILE");
  }
  return { tag, artifactsDir, outPath, repoUrl };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const { tag, artifactsDir, outPath, repoUrl } = parseCliArgs(process.argv.slice(2));
  const signingKeyRaw = process.env.WAYLODE_RELEASE_MANIFEST_SIGNING_KEY ?? "";
  const manifest = buildSignedDevmapManifest({ tag, artifactsDir, signingKeyRaw, repoUrl });
  writeFileSync(outPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  console.log(`Wrote signed devmap sidecar manifest (${manifest.assets.length} targets) to ${outPath}`);
}
