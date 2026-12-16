#!/usr/bin/env node
/**
 * Generate `release-compat.json` for a DevCouncil release or rolling pre-release.
 *
 * Downstream consumers (Manvi `scripts/sync-devcouncil-pin.mjs`, Waylode pin
 * sync) read this manifest to verify schema versions, Go module tags, shared
 * Rust crate versions, and SHA-256 digests of release archives and installers.
 *
 * Usage:
 *   node scripts/generate-release-compat.mjs --tag v0.2.5 --commit <sha40> [--artifacts DIR] [--out FILE]
 */
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?$/;
const SHA40_RE = /^[0-9a-f]{40}$/;

export const SHARED_RUST_CRATES = Object.freeze([
  "dc-evidence",
  "dc-glob",
  "dc-proc",
  "dc-redact",
  "dc-regress",
  "dc-regress-store",
  "dc-store",
  "devmap-analyze",
  "devmap-extract",
  "devmap-query",
  "devmap-resolve",
  "devmap-store",
]);

export const ANALYSIS_BINARIES = Object.freeze([
  "devmap",
  "dcstore",
  "dcverify",
  "dcgrep",
  "dcredact",
]);

export const COMPANION_BINARIES = Object.freeze([
  "dcstore",
  "dcverify",
  "dcgrep",
  "dcredact",
]);

/**
 * @param {string} filePath
 * @param {RegExp} re
 * @param {string} label
 */
function matchRequired(filePath, re, label) {
  const text = readFileSync(filePath, "utf8");
  const m = re.exec(text);
  if (!m) {
    throw new Error(`could not find ${label} in ${filePath}`);
  }
  return m[1];
}

/**
 * Read workspace package defaults from `rust/Cargo.toml`.
 * @param {string} root
 */
export function readWorkspaceDefaults(root = DEFAULT_ROOT) {
  const manifest = readFileSync(path.join(root, "rust", "Cargo.toml"), "utf8");
  const wsSection = /\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/.exec(manifest)?.[1] ?? "";
  const version = /version\s*=\s*"([^"]+)"/.exec(wsSection)?.[1];
  const edition = /edition\s*=\s*"([^"]+)"/.exec(wsSection)?.[1];
  const rustVersion = /rust-version\s*=\s*"([^"]+)"/.exec(wsSection)?.[1];
  if (!version || !edition) {
    throw new Error("missing version or edition in rust/Cargo.toml [workspace.package]");
  }
  return { version, edition, rustVersion: rustVersion ?? null };
}

/**
 * Read schema versions directly from the authoritative Rust sources.
 * @param {string} root
 */
export function readSchemas(root = DEFAULT_ROOT) {
  const dcStoreLib = path.join(root, "rust", "dc-store", "src", "lib.rs");
  const workbenchMod = path.join(root, "rust", "dc-store", "src", "workbench", "mod.rs");
  const devmapSchema = path.join(root, "rust", "devmap-store", "src", "schema.rs");
  const devmapCache = path.join(root, "rust", "devmap-extract", "src", "cache.rs");

  const dcStoreSchemaVersion = Number(
    matchRequired(dcStoreLib, /pub const SCHEMA_VERSION:\s*u32\s*=\s*(\d+)/, "SCHEMA_VERSION"),
  );
  const workbenchSchema = Number(
    matchRequired(workbenchMod, /pub const WORKBENCH_SCHEMA:\s*i64\s*=\s*(\d+)/, "WORKBENCH_SCHEMA"),
  );
  const devmapCurrentSchema = Number(
    matchRequired(
      devmapSchema,
      /pub const CURRENT_SCHEMA_VERSION:\s*i32\s*=\s*(\d+)/,
      "CURRENT_SCHEMA_VERSION",
    ),
  );
  const devmapMinReader = Number(
    matchRequired(
      devmapSchema,
      /pub const MIN_READER_SCHEMA_VERSION:\s*i32\s*=\s*(\d+)/,
      "MIN_READER_SCHEMA_VERSION",
    ),
  );
  const extractionSchemaVersion = matchRequired(
    devmapCache,
    /pub const EXTRACTION_SCHEMA_VERSION:\s*&str\s*=\s*"([^"]+)"/,
    "EXTRACTION_SCHEMA_VERSION",
  );

  return {
    dc_store: {
      schema_version: dcStoreSchemaVersion,
      workbench_schema: workbenchSchema,
    },
    devmap_store: {
      current_schema_version: devmapCurrentSchema,
      min_reader_schema_version: devmapMinReader,
      extraction_schema_version: extractionSchemaVersion,
    },
  };
}

/**
 * Inspect the 12 shared Rust crates exported for downstream Cargo consumers.
 * @param {string} root
 */
export function readSharedCrates(root = DEFAULT_ROOT) {
  const ws = readWorkspaceDefaults(root);
  return SHARED_RUST_CRATES.map((name) => {
    const relPath = path.posix.join("rust", name);
    const manifestPath = path.join(root, "rust", name, "Cargo.toml");
    const text = readFileSync(manifestPath, "utf8");
    const pkgSection = /\[package\]([\s\S]*?)(?:\n\[|$)/.exec(text)?.[1] ?? "";
    const explicitEdition = /^\s*edition\s*=\s*"([^"]+)"/m.exec(pkgSection)?.[1];
    const explicitVersion = /^\s*version\s*=\s*"([^"]+)"/m.exec(pkgSection)?.[1];
    return {
      name,
      path: relPath,
      version: explicitVersion ?? ws.version,
      edition: explicitEdition ?? ws.edition,
    };
  });
}

/**
 * Compute SHA-256 digests for installers and archives in an artifacts directory.
 * @param {string} artifactsDir
 */
export function scanArtifacts(artifactsDir) {
  if (!artifactsDir || !existsSync(artifactsDir)) {
    return { installers: [], archives: [] };
  }
  const installers = [];
  const archives = [];
  for (const name of readdirSync(artifactsDir).sort()) {
    const full = path.join(artifactsDir, name);
    if (!statSync(full).isFile()) continue;
    if (name === "release-compat.json" || name.endsWith(".sha256") || name.endsWith("-dist-manifest.json")) {
      continue;
    }
    const sha256 = createHash("sha256").update(readFileSync(full)).digest("hex");
    if (name.endsWith("-installer.sh") || name.endsWith("-installer.ps1")) {
      installers.push({ name, sha256 });
    } else if (name.endsWith(".tar.xz") || name.endsWith(".tar.gz") || name.endsWith(".zip")) {
      archives.push({ name, sha256 });
    }
  }
  return { installers, archives };
}

/**
 * Build the complete `release-compat.json` object.
 * @param {object} opts
 * @param {string} [opts.root]
 * @param {string} opts.tag
 * @param {string} opts.commit
 * @param {string} [opts.artifactsDir]
 */
export function buildCompatManifest({ root = DEFAULT_ROOT, tag, commit, artifactsDir = "" }) {
  if (typeof tag !== "string" || !TAG_RE.test(tag)) {
    throw new Error(`invalid release tag: ${JSON.stringify(tag)}`);
  }
  if (typeof commit !== "string" || !SHA40_RE.test(commit)) {
    throw new Error(`invalid 40-char commit SHA: ${JSON.stringify(commit)}`);
  }
  const { installers, archives } = scanArtifacts(artifactsDir);
  return {
    schema_version: 1,
    tag,
    commit,
    go_module: {
      path: "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator",
      tag: `backend/go_orchestrator/${tag}`,
    },
    schemas: readSchemas(root),
    rust_crates: readSharedCrates(root),
    analysis_binaries: [...ANALYSIS_BINARIES],
    companion_binaries: [...COMPANION_BINARIES],
    installers,
    archives,
  };
}

function resolveHeadCommit(root) {
  return execFileSync("git", ["-C", root, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();
}

function parseArgs(argv) {
  const opts = {
    root: DEFAULT_ROOT,
    tag: "",
    commit: "",
    artifactsDir: "",
    outPath: "",
  };
  for (let i = 0; i < argv.length; i++) {
    switch (argv[i]) {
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
      default:
        throw new Error(`unknown argument: ${argv[i]}`);
    }
  }
  if (!opts.tag) {
    throw new Error("missing required --tag argument");
  }
  if (!opts.commit) {
    opts.commit = resolveHeadCommit(opts.root);
  }
  return opts;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const manifest = buildCompatManifest(opts);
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
    process.stderr.write(`generate-release-compat: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  }
}
