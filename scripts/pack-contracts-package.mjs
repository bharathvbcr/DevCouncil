#!/usr/bin/env node
/**
 * Build a deterministic, versioned `@bharathvbcr/devcouncil-contracts` tarball
 * containing DevCouncil-owned contracts and protocols with a verified SHA-256
 * `CHECKSUMS` manifest.
 *
 * Only contracts owned by DevCouncil are included, preserving a single
 * canonical owner per contract. Downstream consumers (Manvi, Waylode/GitPulse)
 * pin and verify this package by SHA-256 digest instead of copying files by hand.
 *
 * Usage:
 *   node scripts/pack-contracts-package.mjs --version 0.2.5 [--commit <sha40>] [--out-dir dist]
 */
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SEMVER_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;

/**
 * Canonical DevCouncil-owned contract and protocol files bundled into
 * `@bharathvbcr/devcouncil-contracts`.
 *
 * Each entry maps the source path relative to the DevCouncil repo root to its
 * path inside the published package (`package/<pkgPath>`).
 * Foreign-owned files (such as `event.schema.json`, owned by GitPulse, or
 * `serve.ops.schema.json`, owned by Manvi) are intentionally excluded.
 */
export const DEVCOUNCIL_OWNED_CONTRACTS = Object.freeze([
  { source: "backend/contracts/README.md", pkgPath: "contracts/README.md" },
  { source: "backend/contracts/dcgrep.schema.json", pkgPath: "contracts/dcgrep.schema.json" },
  { source: "backend/contracts/devmap.mcp.schema.json", pkgPath: "contracts/devmap.mcp.schema.json" },
  { source: "backend/contracts/lease.schema.md", pkgPath: "contracts/lease.schema.md" },
  { source: "backend/contracts/verdict.cases.json", pkgPath: "contracts/verdict.cases.json" },
  { source: "backend/contracts/verdict.schema.json", pkgPath: "contracts/verdict.schema.json" },
  { source: "protocols/code-extensions/v1.json", pkgPath: "protocols/code-extensions/v1.json" },
  { source: "protocols/dcverify/stdio.v2.json", pkgPath: "protocols/dcverify/stdio.v2.json" },
  { source: "protocols/dcverify/v2.schema.json", pkgPath: "protocols/dcverify/v2.schema.json" },
  { source: "protocols/devmap/tools.v1.json", pkgPath: "protocols/devmap/tools.v1.json" },
  { source: "protocols/isolation/v1.schema.json", pkgPath: "protocols/isolation/v1.schema.json" },
  { source: "protocols/research-ledger/v1.schema.json", pkgPath: "protocols/research-ledger/v1.schema.json" },
  { source: "protocols/schema-versions/v1.json", pkgPath: "protocols/schema-versions/v1.json" },
  { source: "protocols/test-paths/v1.json", pkgPath: "protocols/test-paths/v1.json" },
]);

function sha256Hex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

/**
 * Encode a deterministic USTAR tar archive from sorted `{ name, data }` entries
 * with zeroed mtime, uid=0, gid=0, mode=0644, and compress with a deterministic
 * gzip header (mtime=0, OS=Unix).
 */
export function buildDeterministicTgz(entries) {
  const sorted = [...entries].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  const chunks = [];

  for (const entry of sorted) {
    const data = Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data, "utf8");
    const nameBytes = Buffer.from(entry.name, "utf8");
    let headerName = entry.name;
    let headerPrefix = "";
    if (nameBytes.length > 100) {
      const slash = entry.name.lastIndexOf("/");
      if (slash <= 0 || Buffer.byteLength(entry.name.slice(0, slash)) > 155 || Buffer.byteLength(entry.name.slice(slash + 1)) > 100) {
        throw new Error(`tar entry path exceeds USTAR limit: ${entry.name}`);
      }
      headerPrefix = entry.name.slice(0, slash);
      headerName = entry.name.slice(slash + 1);
    }

    const header = Buffer.alloc(512, 0);
    header.write(headerName, 0, 100, "utf8");
    header.write("0000644\0", 100, 8, "ascii");
    header.write("0000000\0", 108, 8, "ascii");
    header.write("0000000\0", 116, 8, "ascii");
    header.write(`${data.length.toString(8).padStart(11, "0")}\0`, 124, 12, "ascii");
    header.write("00000000000\0", 136, 12, "ascii");
    header.fill(0x20, 148, 156); // checksum placeholder spaces
    header.write("0", 156, 1, "ascii"); // regular file
    header.write("ustar\0", 257, 6, "ascii");
    header.write("00", 263, 2, "ascii");
    if (headerPrefix) {
      header.write(headerPrefix, 345, 155, "utf8");
    }

    let sum = 0;
    for (let i = 0; i < 512; i++) sum += header[i];
    header.write(`${sum.toString(8).padStart(6, "0")}\0 `, 148, 8, "ascii");

    chunks.push(header);
    if (data.length > 0) {
      chunks.push(data);
      const rem = data.length % 512;
      if (rem !== 0) {
        chunks.push(Buffer.alloc(512 - rem, 0));
      }
    }
  }

  // Two 512-byte zero blocks mark end-of-archive.
  chunks.push(Buffer.alloc(1024, 0));
  const gz = gzipSync(Buffer.concat(chunks), { level: 9 });
  // Zero mtime (bytes 4..7) and fix OS byte (byte 9 = 3/Unix) for reproducibility.
  gz[4] = 0;
  gz[5] = 0;
  gz[6] = 0;
  gz[7] = 0;
  gz[9] = 3;
  return gz;
}

export function packageManifest({ version, commit, files, checksumsSha256 }) {
  if (!SEMVER_RE.test(version)) {
    throw new Error(`invalid package version: ${JSON.stringify(version)}`);
  }
  const sortedPaths = Object.keys(files).sort();
  const exportsMap = {
    ".": "./index.mjs",
    "./CHECKSUMS": "./CHECKSUMS",
  };
  for (const rel of sortedPaths) {
    exportsMap[`./${rel}`] = `./${rel}`;
  }
  return {
    name: "@bharathvbcr/devcouncil-contracts",
    version,
    description: "Versioned DevCouncil canonical contract and protocol schemas",
    license: "MIT OR Apache-2.0",
    type: "module",
    repository: {
      type: "git",
      url: "https://github.com/bharathvbcr/DevCouncil.git",
      directory: "backend/contracts",
    },
    exports: exportsMap,
    files: ["index.mjs", "CHECKSUMS", ...sortedPaths],
    devcouncil: {
      commit: commit || null,
      checksums_sha256: checksumsSha256,
      files: Object.fromEntries(sortedPaths.map((p) => [p, files[p]])),
    },
  };
}

function renderIndexMjs(sortedPaths) {
  return [
    'import { createHash } from "node:crypto";',
    'import { readFileSync } from "node:fs";',
    'import path from "node:path";',
    'import { fileURLToPath } from "node:url";',
    "",
    "const DIR = path.dirname(fileURLToPath(import.meta.url));",
    'export const CHECKSUMS_PATH = path.join(DIR, "CHECKSUMS");',
    `export const CONTRACT_FILES = Object.freeze(${JSON.stringify(sortedPaths, null, 2)});`,
    "",
    "export function contractPath(relPath) {",
    "  if (!CONTRACT_FILES.includes(relPath)) {",
    "    throw new Error(`unknown DevCouncil contract: ${relPath}`);",
    "  }",
    "  return path.join(DIR, relPath);",
    "}",
    "",
    "export function readContractText(relPath) {",
    '  return readFileSync(contractPath(relPath), "utf8");',
    "}",
    "",
    "export function readContractJson(relPath) {",
    "  return JSON.parse(readContractText(relPath));",
    "}",
    "",
    "export function verifyChecksums() {",
    '  const lines = readFileSync(CHECKSUMS_PATH, "utf8").trim().split(/\\r?\\n/).filter(Boolean);',
    "  for (const line of lines) {",
    '    const idx = line.indexOf("  ");',
    "    if (idx !== 64) throw new Error(`malformed CHECKSUMS line: ${line}`);",
    "    const expected = line.slice(0, 64);",
    "    const rel = line.slice(66);",
    "    const actual = createHash(\"sha256\").update(readFileSync(path.join(DIR, rel))).digest(\"hex\");",
    "    if (actual !== expected) {",
    "      throw new Error(`checksum mismatch for ${rel}: expected ${expected}, got ${actual}`);",
    "    }",
    "  }",
    "  return true;",
    "}",
    "",
  ].join("\n");
}

export function packContracts({ root = DEFAULT_ROOT, version, commit = "", outDir }) {
  const resolvedCommit =
    commit ||
    execFileSync("git", ["-C", root, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();

  const files = {};
  const archiveEntries = [];

  for (const { source, pkgPath } of DEVCOUNCIL_OWNED_CONTRACTS) {
    const abs = path.join(root, source);
    if (!existsSync(abs)) {
      throw new Error(`missing canonical DevCouncil contract: ${source}`);
    }
    const bytes = readFileSync(abs);
    files[pkgPath] = sha256Hex(bytes);
    archiveEntries.push({ name: `package/${pkgPath}`, data: bytes });
  }

  const sortedPaths = Object.keys(files).sort();
  const checksumsText = `${sortedPaths.map((rel) => `${files[rel]}  ${rel}`).join("\n")}\n`;
  const checksumsBytes = Buffer.from(checksumsText, "utf8");
  const checksumsSha256 = sha256Hex(checksumsBytes);

  const manifest = packageManifest({
    version,
    commit: resolvedCommit,
    files,
    checksumsSha256,
  });

  archiveEntries.push({
    name: "package/package.json",
    data: Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, "utf8"),
  });
  archiveEntries.push({
    name: "package/index.mjs",
    data: Buffer.from(renderIndexMjs(sortedPaths), "utf8"),
  });
  archiveEntries.push({
    name: "package/CHECKSUMS",
    data: checksumsBytes,
  });

  mkdirSync(outDir, { recursive: true });
  const tarballName = `devcouncil-contracts-${version}.tgz`;
  const tarballPath = path.join(outDir, tarballName);
  const tgzBytes = buildDeterministicTgz(archiveEntries);
  writeFileSync(tarballPath, tgzBytes);
  const tarballSha256 = sha256Hex(tgzBytes);

  return {
    name: "@bharathvbcr/devcouncil-contracts",
    version,
    commit: resolvedCommit,
    tarballPath,
    tarballName,
    tarballSha256,
    checksumsSha256,
    files: manifest.devcouncil.files,
  };
}

function parseArgs(argv) {
  const opts = {
    root: DEFAULT_ROOT,
    version: "",
    commit: "",
    outDir: path.join(DEFAULT_ROOT, "dist"),
  };
  for (let i = 0; i < argv.length; i++) {
    switch (argv[i]) {
      case "--root":
        opts.root = path.resolve(argv[++i] ?? "");
        break;
      case "--version":
        opts.version = (argv[++i] ?? "").replace(/^v/, "");
        break;
      case "--commit":
        opts.commit = argv[++i] ?? "";
        break;
      case "--out-dir":
        opts.outDir = path.resolve(argv[++i] ?? "");
        break;
      default:
        throw new Error(`unknown argument: ${argv[i]}`);
    }
  }
  if (!opts.version) {
    throw new Error("missing required --version argument");
  }
  return opts;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const result = packContracts(parseArgs(process.argv.slice(2)));
    process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
  } catch (err) {
    process.stderr.write(`pack-contracts-package: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  }
}
