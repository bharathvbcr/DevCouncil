#!/usr/bin/env node
/**
 * Canonical generator and Ed25519 signer for `waylode-sidecar-manifest.json`
 * across DevCouncil (`devmap`) and MANVI (`manvi`) releases.
 *
 * Canonical payload format matches Waylode's
 * `src-tauri/src/tool_install/release.rs::canonical_sidecar_manifest_payload`:
 *
 *   waylode-sidecar-manifest-v1
 *   tool=<devmap|manvi>
 *   version=<tag>
 *   devmap_store_schema=<int>
 *   dc_store_schema=<int>
 *   workbench_schema=<int>
 *   asset=<target>|<asset_name>|<format>|<asset_url>|<sha256>
 *   ...
 *
 * Tool profiles:
 * - `devmap`: 5 targets including `x86_64-pc-windows-msvc` (.zip).
 * - `manvi`: 4 Unix-only raw targets (macOS arm64/x86_64, Linux musl x86_64/arm64);
 *   Windows is intentionally omitted because Windows MANVI lacks the Gusset engine.
 *
 * Private signing keys are supplied strictly via the CI secret
 * `WAYLODE_RELEASE_MANIFEST_SIGNING_KEY` (PKCS8 PEM, base64 32-byte seed, or
 * 64-char hex seed) and never stored in any repository. All PEM keys are
 * strictly validated to have `asymmetricKeyType === "ed25519"`.
 */
import crypto from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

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
 * Unix targets supported as Waylode prebuilt `manvi` sidecars.
 * Windows is intentionally excluded because Windows MANVI lacks the Gusset engine.
 */
export const MANVI_TARGETS = Object.freeze([
  { target: "aarch64-apple-darwin", suffix: "darwin-arm64", format: "raw" },
  { target: "x86_64-apple-darwin", suffix: "darwin-amd64", format: "raw" },
  { target: "x86_64-unknown-linux-musl", suffix: "linux-amd64", format: "raw" },
  { target: "aarch64-unknown-linux-musl", suffix: "linux-arm64", format: "raw" },
]);

export const TOOL_PROFILES = Object.freeze({
  devmap: Object.freeze({
    tool: "devmap",
    defaultRepoUrl: "https://github.com/bharathvbcr/DevCouncil",
    targets: DEVMAP_TARGETS,
    assetNameFor: (entry) => entry.assetName,
  }),
  manvi: Object.freeze({
    tool: "manvi",
    defaultRepoUrl: "https://github.com/bharathvbcr/Manvi",
    targets: MANVI_TARGETS,
    assetNameFor: (entry, tag) => `manvi-${tag}-${entry.suffix}`,
  }),
});

/**
 * Parse an Ed25519 private key from PKCS8 PEM, base64 32-byte seed, or 64-hex seed.
 * Strictly rejects non-Ed25519 PEM keys.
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
 * Read schema versions from `protocols/schema-versions/v1.json` (or an optional
 * `installScript` fallback when `schemaFile` is absent).
 * @param {string | { schemaFile?: string, installScript?: string }} [optsOrSchemaFile]
 */
export function readSchemaVersions(optsOrSchemaFile) {
  const defaultSchemaFile = path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json");
  const opts =
    typeof optsOrSchemaFile === "string"
      ? { schemaFile: optsOrSchemaFile }
      : (optsOrSchemaFile ?? {});
  const schemaFile = opts.schemaFile ?? defaultSchemaFile;
  if (existsSync(schemaFile)) {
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

  if (opts.installScript && existsSync(opts.installScript)) {
    const text = readFileSync(opts.installScript, "utf8");
    const readInt = (/** @type {string} */ name) => {
      const m = text.match(new RegExp(`^${name}="(\\d+)"`, "m"));
      if (!m) throw new Error(`missing ${name} in ${opts.installScript}`);
      return Number(m[1]);
    };
    return {
      devmap_store_schema: readInt("DEVCOUNCIL_EXPECTED_DEVMAP_SCHEMA"),
      dc_store_schema: readInt("DEVCOUNCIL_EXPECTED_DC_STORE_SCHEMA"),
      workbench_schema: readInt("DEVCOUNCIL_EXPECTED_WORKBENCH_SCHEMA"),
    };
  }

  throw new Error(`missing schema versions file: ${schemaFile}`);
}

/**
 * Build and sign a `SignedReleaseManifest` for the given tool profile (`devmap` or `manvi`).
 * @param {{
 *   tool: "devmap" | "manvi",
 *   tag: string,
 *   artifactsDir: string,
 *   signingKeyRaw: string,
 *   repoUrl?: string,
 *   schemaFile?: string,
 *   installScript?: string,
 * }} opts
 */
export function buildSignedSidecarManifest(opts) {
  const { tool, tag, artifactsDir, signingKeyRaw, repoUrl, schemaFile, installScript } = opts;
  const profile = TOOL_PROFILES[tool];
  if (!profile) {
    throw new Error(
      `unknown sidecar tool profile ${JSON.stringify(tool)} (expected one of: ${Object.keys(TOOL_PROFILES).join(", ")})`,
    );
  }
  if (!/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.test(tag)) {
    throw new Error(
      `release tag must be vMAJOR.MINOR.PATCH (with optional prerelease), got ${JSON.stringify(tag)}`,
    );
  }
  const schemas = readSchemaVersions({ schemaFile, installScript });
  const baseUrl = (repoUrl || profile.defaultRepoUrl).replace(/\/+$/, "");

  const assets = profile.targets.map((entry) => {
    const assetName = profile.assetNameFor(entry, tag);
    const filePath = path.join(artifactsDir, assetName);
    if (!existsSync(filePath)) {
      throw new Error(`missing required ${profile.tool} release artifact: ${filePath}`);
    }
    const sha256 = crypto.createHash("sha256").update(readFileSync(filePath)).digest("hex");
    return {
      target: entry.target,
      asset_name: assetName,
      asset_url: `${baseUrl}/releases/download/${tag}/${assetName}`,
      sha256,
      format: entry.format,
    };
  });

  const manifest = {
    schema_version: 1,
    tool: profile.tool,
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
  return buildSignedSidecarManifest({ ...opts, tool: "devmap" });
}

/**
 * Build and sign a `SignedReleaseManifest` for MANVI's `manvi` release.
 * @param {{
 *   tag: string,
 *   artifactsDir: string,
 *   signingKeyRaw: string,
 *   repoUrl?: string,
 *   schemaFile?: string,
 *   installScript?: string,
 * }} opts
 */
export function buildSignedManviManifest(opts) {
  return buildSignedSidecarManifest({ ...opts, tool: "manvi" });
}

function parseCliArgs(argv) {
  let tool = "devmap";
  let tag = "";
  let artifactsDir = "";
  let outPath = "";
  let repoUrl = "";
  let schemaFile = undefined;
  let installScript = undefined;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--tool" && argv[i + 1]) tool = argv[++i];
    else if (arg === "--tag" && argv[i + 1]) tag = argv[++i];
    else if (arg === "--artifacts" && argv[i + 1]) artifactsDir = argv[++i];
    else if (arg === "--out" && argv[i + 1]) outPath = argv[++i];
    else if (arg === "--repo-url" && argv[i + 1]) repoUrl = argv[++i];
    else if (arg === "--schema-file" && argv[i + 1]) schemaFile = argv[++i];
    else if (arg === "--install-script" && argv[i + 1]) installScript = argv[++i];
    else throw new Error(`unknown argument: ${arg}`);
  }
  if (!tag || !artifactsDir || !outPath) {
    throw new Error(
      "usage: generate-sidecar-manifest.mjs [--tool devmap|manvi] --tag vX.Y.Z --artifacts DIR --out FILE",
    );
  }
  return { tool, tag, artifactsDir, outPath, repoUrl: repoUrl || undefined, schemaFile, installScript };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const { tool, tag, artifactsDir, outPath, repoUrl, schemaFile, installScript } = parseCliArgs(
    process.argv.slice(2),
  );
  const signingKeyRaw = process.env.WAYLODE_RELEASE_MANIFEST_SIGNING_KEY ?? "";
  const manifest = buildSignedSidecarManifest({
    tool: /** @type {"devmap" | "manvi"} */ (tool),
    tag,
    artifactsDir,
    signingKeyRaw,
    repoUrl,
    schemaFile,
    installScript,
  });
  writeFileSync(outPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  console.log(`Wrote signed ${manifest.tool} sidecar manifest (${manifest.assets.length} targets) to ${outPath}`);
}
