#!/usr/bin/env node
/**
 * Parity and lag gate for DevCouncil.
 *
 * Verifies:
 *   1. release-train.json is valid and declares concrete Go/Rust toolchains and
 *      40-hex upstream commit SHAs.
 *   2. Every active go.mod declares `go <manifest.toolchains.go>` AND
 *      `toolchain <manifest.toolchains.go_toolchain>`, or the `.0` language
 *      floor of that release with the same toolchain named explicitly.
 *   3. rust-toolchain.toml pins `channel = "<manifest.toolchains.rust>"`.
 *   4. When local sibling checkouts or --upstream-head overrides are available,
 *      no upstream pin lags upstream HEAD past manifest.lag_limits.max_commits.
 *
 * Usage:
 *   node scripts/check-pin-parity.mjs [--root DIR] [--manifest PATH]
 *     [--local-workspace DIR] [--max-lag N] [--json]
 */
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SHA40_RE = /^[0-9a-f]{40}$/;
const GO_PATCH_RE = /^\d+\.\d+\.\d+$/;
const RUST_PATCH_RE = /^\d+\.\d+\.\d+$/;
const SKIP_DIRS = new Set([".git", "node_modules", "target", "dist", "build", ".local", "testdata"]);

/**
 * Find all active go.mod files under root.
 * @param {string} root
 * @returns {string[]}
 */
export function findGoModFiles(root) {
  /** @type {string[]} */
  const results = [];
  /** @param {string} dir */
  function walk(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (SKIP_DIRS.has(entry.name)) continue;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full);
      } else if (entry.isFile() && entry.name === "go.mod") {
        results.push(path.relative(root, full));
      }
    }
  }
  walk(root);
  return results.sort();
}

/**
 * Parse go and toolchain directives from go.mod content.
 * @param {string} text
 * @returns {{ goVersion: string | null, toolchain: string | null }}
 */
export function parseGoModDirectives(text) {
  const goMatch = /^go\s+(\S+)\s*$/m.exec(text);
  const tcMatch = /^toolchain\s+(\S+)\s*$/m.exec(text);
  return {
    goVersion: goMatch ? goMatch[1] : null,
    toolchain: tcMatch ? tcMatch[1] : null,
  };
}

/**
 * Whether a go.mod declares the `.0` language floor of `expectedGo` and names
 * its toolchain. ci-local requires that shape of the Go host's module, because
 * a patch-level `go` line fails consumers that build with an earlier patch.
 * The caller still compares the toolchain.
 * @param {{ goVersion: string | null, toolchain: string | null }} directives
 * @param {string} expectedGo
 * @returns {boolean}
 */
export function isLanguageFloor({ goVersion, toolchain }, expectedGo) {
  return toolchain !== null && goVersion === expectedGo.replace(/\.\d+$/, ".0");
}

/**
 * Parse rust channel from rust-toolchain.toml content.
 * @param {string} text
 * @returns {string | null}
 */
export function parseRustToolchainChannel(text) {
  const m = /^\s*channel\s*=\s*"([^"]+)"\s*$/m.exec(text);
  return m ? m[1] : null;
}

/**
 * Validate release-train.json structure.
 * @param {any} manifest
 * @returns {string[]}
 */
export function validateManifest(manifest) {
  /** @type {string[]} */
  const errors = [];
  if (!manifest || typeof manifest !== "object") {
    return ["release-train.json must be a JSON object"];
  }
  if (manifest.schema_version !== 1) {
    errors.push(`release-train.json: unsupported schema_version ${JSON.stringify(manifest.schema_version)}`);
  }
  const tc = manifest.toolchains ?? {};
  if (!GO_PATCH_RE.test(tc.go ?? "")) {
    errors.push(`release-train.json: toolchains.go must be X.Y.Z, got ${JSON.stringify(tc.go)}`);
  }
  if (!/^go\d+\.\d+\.\d+$/.test(tc.go_toolchain ?? "")) {
    errors.push(`release-train.json: toolchains.go_toolchain (${JSON.stringify(tc.go_toolchain)}) must be goX.Y.Z`);
  }
  if (!RUST_PATCH_RE.test(tc.rust ?? "")) {
    errors.push(`release-train.json: toolchains.rust must be X.Y.Z, got ${JSON.stringify(tc.rust)}`);
  }
  const maxCommits = manifest.lag_limits?.max_commits;
  if (!Number.isInteger(maxCommits) || maxCommits < 0) {
    errors.push(`release-train.json: lag_limits.max_commits must be a non-negative integer`);
  }
  for (const name of ["DevCouncil", "Manvi", "gusset"]) {
    const entry = manifest.upstreams?.[name];
    if (!entry || typeof entry !== "object") {
      errors.push(`release-train.json: missing upstreams.${name}`);
      continue;
    }
    if (!SHA40_RE.test(entry.commit ?? "")) {
      errors.push(`release-train.json: upstreams.${name}.commit must be 40-char lowercase hex`);
    }
    if (typeof entry.pseudo_version !== "string" || !entry.pseudo_version.endsWith(`-${entry.commit.slice(0, 12)}`)) {
      errors.push(`release-train.json: upstreams.${name}.pseudo_version must end with -${(entry.commit || "").slice(0, 12)}`);
    }
  }
  return errors;
}

/**
 * Count commits between pinnedSha and headRef in a local git checkout.
 * Returns null if the repo or commit is unavailable locally.
 * @param {string} repoDir
 * @param {string} pinnedSha
 * @returns {number | null}
 */
export function measureLocalCommitLag(repoDir, pinnedSha) {
  if (!existsSync(path.join(repoDir, ".git"))) return null;
  try {
    const out = execFileSync("git", ["-C", repoDir, "rev-list", "--count", `${pinnedSha}..HEAD`], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    const count = Number.parseInt(out, 10);
    return Number.isNaN(count) ? null : count;
  } catch {
    return null;
  }
}

/**
 * Run DevCouncil pin parity and lag checks.
 * @param {object} [opts]
 * @param {string} [opts.root]
 * @param {string} [opts.manifestPath]
 * @param {string} [opts.localWorkspace]
 * @param {number} [opts.maxLag]
 * @param {Record<string, number>} [opts.lagOverrides]
 * @returns {{ ok: boolean, errors: string[], checkedGoMods: string[], lag: Record<string, number | null> }}
 */
export function checkDevCouncilParity({
  root = DEFAULT_ROOT,
  manifestPath = path.join(root, "release-train.json"),
  localWorkspace = "",
  maxLag,
  lagOverrides = {},
} = {}) {
  /** @type {string[]} */
  const errors = [];
  if (!existsSync(manifestPath)) {
    return { ok: false, errors: [`missing manifest: ${manifestPath}`], checkedGoMods: [], lag: {} };
  }
  let manifest;
  try {
    manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  } catch (err) {
    return {
      ok: false,
      errors: [`failed to parse ${manifestPath}: ${err instanceof Error ? err.message : String(err)}`],
      checkedGoMods: [],
      lag: {},
    };
  }
  errors.push(...validateManifest(manifest));
  if (errors.length > 0) {
    return { ok: false, errors, checkedGoMods: [], lag: {} };
  }

  const expectedGo = manifest.toolchains.go;
  const expectedToolchain = manifest.toolchains.go_toolchain;
  const expectedRust = manifest.toolchains.rust;
  const ceiling = Number.isInteger(maxLag) ? maxLag : manifest.lag_limits.max_commits;

  const goMods = findGoModFiles(root);
  if (goMods.length === 0) {
    errors.push("no go.mod files found");
  }
  const needsExplicitToolchain = expectedToolchain !== `go${expectedGo}`;
  for (const rel of goMods) {
    const text = readFileSync(path.join(root, rel), "utf8");
    const { goVersion, toolchain } = parseGoModDirectives(text);
    if (goVersion !== expectedGo && !isLanguageFloor({ goVersion, toolchain }, expectedGo)) {
      errors.push(`${rel}: declares go ${goVersion ?? "(missing)"}, expected go ${expectedGo}`);
    }
    if (needsExplicitToolchain) {
      if (!toolchain) {
        errors.push(`${rel}: missing toolchain directive (expected toolchain ${expectedToolchain})`);
      } else if (toolchain !== expectedToolchain) {
        errors.push(`${rel}: declares toolchain ${toolchain}, expected toolchain ${expectedToolchain}`);
      }
    } else if (toolchain && toolchain !== expectedToolchain) {
      errors.push(`${rel}: declares toolchain ${toolchain}, expected toolchain ${expectedToolchain}`);
    }
  }

  const rustToolchainPath = path.join(root, "rust-toolchain.toml");
  if (!existsSync(rustToolchainPath)) {
    errors.push("missing rust-toolchain.toml");
  } else {
    const channel = parseRustToolchainChannel(readFileSync(rustToolchainPath, "utf8"));
    if (channel !== expectedRust) {
      errors.push(`rust-toolchain.toml: channel is ${JSON.stringify(channel)}, expected ${JSON.stringify(expectedRust)}`);
    }
  }

  /** @type {Record<string, number | null>} */
  const lag = {};
  for (const name of ["DevCouncil", "Manvi", "gusset"]) {
    const pinnedSha = manifest.upstreams[name].commit;
    let commitsBehind = null;
    if (Object.prototype.hasOwnProperty.call(lagOverrides, name)) {
      commitsBehind = lagOverrides[name];
    } else if (localWorkspace) {
      commitsBehind = measureLocalCommitLag(path.join(localWorkspace, name), pinnedSha);
    }
    lag[name] = commitsBehind;
    if (commitsBehind !== null && commitsBehind > ceiling) {
      errors.push(
        `upstream ${name} pin ${pinnedSha.slice(0, 12)} lags HEAD by ${commitsBehind} commits (limit: ${ceiling})`,
      );
    }
  }

  return { ok: errors.length === 0, errors, checkedGoMods: goMods, lag };
}

function main(argv) {
  let root = DEFAULT_ROOT;
  let manifestPath = "";
  let localWorkspace = "";
  let maxLag;
  let asJson = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--root") root = path.resolve(argv[++i] ?? "");
    else if (arg === "--manifest") manifestPath = path.resolve(argv[++i] ?? "");
    else if (arg === "--local-workspace") localWorkspace = path.resolve(argv[++i] ?? "");
    else if (arg === "--max-lag") maxLag = Number.parseInt(argv[++i] ?? "", 10);
    else if (arg === "--json") asJson = true;
    else {
      console.error(`check-pin-parity: unknown argument: ${arg}`);
      return 2;
    }
  }

  const result = checkDevCouncilParity({
    root,
    manifestPath: manifestPath || path.join(root, "release-train.json"),
    localWorkspace,
    maxLag,
  });

  if (asJson) {
    console.log(JSON.stringify(result, null, 2));
  } else if (result.ok) {
    console.log(
      `check-pin-parity: OK (${result.checkedGoMods.length} go.mod files, rust-toolchain.toml, release-train.json)`,
    );
  } else {
    for (const err of result.errors) {
      console.error(`check-pin-parity: FAIL: ${err}`);
    }
  }
  return result.ok ? 0 : 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exit(main(process.argv.slice(2)));
}
