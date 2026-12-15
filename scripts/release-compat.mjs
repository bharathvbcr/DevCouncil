#!/usr/bin/env node
/**
 * Generate and validate `release-compat.json` for DevCouncil releases.
 *
 * The manifest binds a published release tag and 40-char commit SHA to the
 * schema versions in `protocols/schema-versions/v1.json`, all five analysis
 * binaries (`devmap`, `dcstore`, `dcverify`, `dcgrep`, `dcredact`), and
 * SHA-256 digests for release installers and archives.
 *
 * Usage:
 *   node scripts/release-compat.mjs --tag v0.2.5 --commit <sha40> --artifacts artifacts --out artifacts/release-compat.json
 *   node scripts/release-compat.mjs --check path/to/release-compat.json [--tag v0.2.5]
 */
import { createHash } from "node:crypto";
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const SHA40_RE = /^[0-9a-f]{40}$/;
const SHA64_RE = /^[0-9a-f]{64}$/;

export const REQUIRED_ANALYSIS_BINARIES = Object.freeze([
  "devmap",
  "dcstore",
  "dcverify",
  "dcgrep",
  "dcredact",
]);

export const REQUIRED_COMPANION_BINARIES = Object.freeze([
  "dcstore",
  "dcverify",
  "dcgrep",
  "dcredact",
]);

function sha256File(filePath) {
  return createHash("sha256").update(readFileSync(filePath)).digest("hex");
}

function classifyArchive(name) {
  let format = "";
  let stem = name;
  if (name.endsWith(".tar.xz")) {
    format = "tar.xz";
    stem = name.slice(0, -".tar.xz".length);
  } else if (name.endsWith(".tar.gz")) {
    format = "tar.gz";
    stem = name.slice(0, -".tar.gz".length);
  } else if (name.endsWith(".zip")) {
    format = "zip";
    stem = name.slice(0, -".zip".length);
  } else {
    return null;
  }

  let target = "";
  let binaries = [];
  if (stem.startsWith("devmap-cli-")) {
    target = stem.slice("devmap-cli-".length);
    binaries = ["devmap"];
  } else if (stem.startsWith("devcouncil-")) {
    target = stem.slice("devcouncil-".length);
    binaries = [...REQUIRED_ANALYSIS_BINARIES];
  } else {
    target = stem;
  }
  return { format, target, binaries };
}

/**
 * Validate a release-compat.json object. Throws an Error on any contract violation.
 * @param {any} manifest
 * @param {string} [expectedTag]
 */
export function validateCompatManifest(manifest, expectedTag) {
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    throw new Error("release-compat.json must be a JSON object");
  }
  if (manifest.schema_version !== 1) {
    throw new Error(`unsupported release-compat.json schema_version: ${manifest.schema_version}`);
  }
  if (typeof manifest.tag !== "string" || !TAG_RE.test(manifest.tag)) {
    throw new Error(`invalid release tag in manifest: ${JSON.stringify(manifest.tag)}`);
  }
  if (expectedTag && manifest.tag !== expectedTag) {
    throw new Error(`manifest tag ${manifest.tag} does not match requested tag ${expectedTag}`);
  }
  if (typeof manifest.version !== "string" || manifest.version !== manifest.tag.slice(1)) {
    throw new Error(`manifest version ${JSON.stringify(manifest.version)} does not match tag ${manifest.tag}`);
  }
  if (typeof manifest.commit !== "string" || !SHA40_RE.test(manifest.commit)) {
    throw new Error(`invalid 40-char commit SHA in manifest: ${JSON.stringify(manifest.commit)}`);
  }
  if (
    !manifest.schemas?.devmap_store ||
    typeof manifest.schemas.devmap_store.current_schema_version !== "number" ||
    typeof manifest.schemas.devmap_store.min_reader_schema_version !== "number"
  ) {
    throw new Error("manifest is missing schemas.devmap_store version numbers");
  }
  if (
    !manifest.schemas?.dc_store ||
    typeof manifest.schemas.dc_store.schema_version !== "number" ||
    typeof manifest.schemas.dc_store.workbench_schema !== "number"
  ) {
    throw new Error("manifest is missing schemas.dc_store version numbers");
  }
  if (!Array.isArray(manifest.analysis_binaries)) {
    throw new Error("manifest is missing analysis_binaries array");
  }
  for (const bin of REQUIRED_ANALYSIS_BINARIES) {
    if (!manifest.analysis_binaries.includes(bin)) {
      throw new Error(`manifest analysis_binaries is missing required binary: ${bin}`);
    }
  }
  if (!Array.isArray(manifest.companion_binaries)) {
    throw new Error("manifest is missing companion_binaries array");
  }
  for (const bin of REQUIRED_COMPANION_BINARIES) {
    if (!manifest.companion_binaries.includes(bin)) {
      throw new Error(`manifest companion_binaries is missing required binary: ${bin}`);
    }
  }
  if (!Array.isArray(manifest.installers) || !manifest.installers.some((i) => i?.name === "devmap-cli-installer.sh")) {
    throw new Error("manifest does not list devmap-cli-installer.sh");
  }
  for (const inst of manifest.installers) {
    if (!inst || typeof inst.name !== "string" || !SHA64_RE.test(inst.sha256)) {
      throw new Error(`malformed installer entry in manifest: ${JSON.stringify(inst)}`);
    }
  }
  if (!Array.isArray(manifest.archives) || manifest.archives.length === 0) {
    throw new Error("manifest lists no archives");
  }
  for (const arch of manifest.archives) {
    if (!arch || typeof arch.name !== "string" || !SHA64_RE.test(arch.sha256)) {
      throw new Error(`malformed archive entry in manifest: ${JSON.stringify(arch)}`);
    }
  }
}

/**
 * Build a validated release-compat.json manifest from protocols/schema-versions/v1.json
 * and an artifacts directory.
 */
export function buildCompatManifest({
  root = DEFAULT_ROOT,
  tag,
  commit,
  artifactsDir,
  generatedAt = new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
}) {
  if (typeof tag !== "string" || !TAG_RE.test(tag)) {
    throw new Error(`invalid release tag: ${JSON.stringify(tag)}`);
  }
  if (typeof commit !== "string" || !SHA40_RE.test(commit)) {
    throw new Error(`invalid 40-char commit SHA: ${JSON.stringify(commit)}`);
  }
  if (!artifactsDir) {
    throw new Error("--artifacts directory is required");
  }

  const schemaVersionsPath = path.join(root, "protocols", "schema-versions", "v1.json");
  const schemaVersions = JSON.parse(readFileSync(schemaVersionsPath, "utf8"));

  const entries = readdirSync(artifactsDir).sort();
  const installers = [];
  const archives = [];

  for (const name of entries) {
    if (name === "release-compat.json" || name.endsWith(".sha256") || name.endsWith("-dist-manifest.json")) {
      continue;
    }
    const full = path.join(artifactsDir, name);
    if (!statSync(full).isFile()) {
      continue;
    }
    if (name.endsWith("-installer.sh") || name.endsWith("-installer.ps1")) {
      installers.push({ name, sha256: sha256File(full) });
      continue;
    }
    const classified = classifyArchive(name);
    if (classified) {
      archives.push({
        name,
        target: classified.target,
        format: classified.format,
        binaries: classified.binaries,
        sha256: sha256File(full),
      });
    }
  }

  const manifest = {
    schema_version: 1,
    tag,
    version: tag.slice(1),
    commit,
    generated_at: generatedAt,
    schemas: {
      devmap_store: {
        current_schema_version: schemaVersions.devmap_store.current_schema_version,
        min_reader_schema_version: schemaVersions.devmap_store.min_reader_schema_version,
      },
      dc_store: {
        schema_version: schemaVersions.dc_store.schema_version,
        workbench_schema: schemaVersions.dc_store.workbench_schema,
      },
    },
    analysis_binaries: [...REQUIRED_ANALYSIS_BINARIES],
    companion_binaries: [...REQUIRED_COMPANION_BINARIES],
    installers,
    archives,
  };

  validateCompatManifest(manifest, tag);
  return manifest;
}

function parseCliArgs(argv) {
  const opts = {
    root: DEFAULT_ROOT,
    tag: "",
    commit: "",
    artifactsDir: "",
    outPath: "",
    checkPath: "",
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "--root":
        opts.root = path.resolve(argv[++i] ?? "");
        break;
      case "--tag":
        opts.tag = argv[++i] ?? "";
        break;
      case "--commit":
        opts.commit = argv[++i] ?? "";
        break;
      case "--artifacts":
        opts.artifactsDir = path.resolve(argv[++i] ?? "");
        break;
      case "--out":
        opts.outPath = path.resolve(argv[++i] ?? "");
        break;
      case "--check":
        opts.checkPath = path.resolve(argv[++i] ?? "");
        break;
      default:
        throw new Error(`unknown argument: ${arg}`);
    }
  }
  return opts;
}

function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  if (opts.checkPath) {
    const manifest = JSON.parse(readFileSync(opts.checkPath, "utf8"));
    validateCompatManifest(manifest, opts.tag || undefined);
    process.stdout.write(`OK: ${opts.checkPath} (${manifest.tag}, ${manifest.commit})\n`);
    return;
  }
  const manifest = buildCompatManifest({
    root: opts.root,
    tag: opts.tag,
    commit: opts.commit,
    artifactsDir: opts.artifactsDir,
  });
  const json = `${JSON.stringify(manifest, null, 2)}\n`;
  if (opts.outPath) {
    writeFileSync(opts.outPath, json, "utf8");
  } else {
    process.stdout.write(json);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (err) {
    process.stderr.write(`release-compat: ${err.message}\n`);
    process.exit(1);
  }
}
