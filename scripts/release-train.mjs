#!/usr/bin/env node
/**
 * Release-train planner and version-bump preparer for DevCouncil.
 *
 * Determines whether a new release PR should be prepared based on:
 *   1. Schema changes in protocols/schema-versions/v1.json since the last v*.*.* tag, OR
 *   2. Commit lag since the last v*.*.* tag exceeding --max-commits (default: 50), OR
 *   3. Explicit --force.
 *
 * When run with --prepare, bumps:
 *   - rust/Cargo.toml ([workspace.package] version)
 *   - package.json (version)
 *   - package-lock.json (version and packages[""].version)
 *   - backend/go_orchestrator/devcouncil/version/version.go (const Version)
 *   - docs/releases/vX.Y.Z.md (generated release notes draft referencing the new version and schemas)
 *
 * Never pushes directly to main; intended for CI to open a pull request for human/CI review.
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SEMVER_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;

/**
 * Parse a SemVer string into [major, minor, patch].
 * @param {string} version
 * @returns {[number, number, number]}
 */
export function parseSemver(version) {
  const m = SEMVER_RE.exec(version);
  if (!m) throw new Error(`invalid semver: ${JSON.stringify(version)}`);
  return [Number(m[1]), Number(m[2]), Number(m[3])];
}

/**
 * Compute the next SemVer version for a given bump kind.
 * @param {string} current
 * @param {"patch" | "minor" | "major"} bump
 * @returns {string}
 */
export function nextSemver(current, bump) {
  const [major, minor, patch] = parseSemver(current);
  switch (bump) {
    case "major":
      return `${major + 1}.0.0`;
    case "minor":
      return `${major}.${minor + 1}.0`;
    case "patch":
      return `${major}.${minor}.${patch + 1}`;
    default:
      throw new Error(`unsupported bump kind: ${JSON.stringify(bump)}`);
  }
}

/**
 * Determine whether two schema-versions JSON objects differ on any schema constant.
 * @param {Record<string, unknown> | null} prev
 * @param {Record<string, unknown>} curr
 * @returns {{ changed: boolean, breaking: boolean, changedKeys: string[] }}
 */
export function diffSchemas(prev, curr) {
  if (!prev) {
    return { changed: true, breaking: true, changedKeys: ["(initial)"] };
  }
  const changedKeys = [];
  let breaking = false;
  const sections = new Set([...Object.keys(prev), ...Object.keys(curr)]);
  for (const section of [...sections].sort()) {
    if (section === "description") continue;
    const a = prev[section];
    const b = curr[section];
    if (JSON.stringify(a) !== JSON.stringify(b)) {
      if (a && b && typeof a === "object" && typeof b === "object") {
        const subkeys = new Set([...Object.keys(a), ...Object.keys(b)]);
        for (const k of [...subkeys].sort()) {
          if (JSON.stringify(a[k]) !== JSON.stringify(b[k])) {
            changedKeys.push(`${section}.${k}`);
            if (
              (section === "devmap_store" && (k === "min_reader_schema_version" || k === "current_schema_version")) ||
              (section === "dc_store" && (k === "schema_version" || k === "workbench_schema")) ||
              (section === "dc_verify" && k === "schema_version")
            ) {
              breaking = true;
            }
          }
        }
      } else {
        changedKeys.push(section);
        breaking = true;
      }
    }
  }
  return { changed: changedKeys.length > 0, breaking, changedKeys };
}

/**
 * Read current product version from version.go.
 * @param {string} root
 * @returns {string}
 */
export function readCurrentVersion(root) {
  const versionGo = readFileSync(
    path.join(root, "backend", "go_orchestrator", "devcouncil", "version", "version.go"),
    "utf8",
  );
  const m = /^const Version = "([^"]+)"/m.exec(versionGo);
  if (!m) throw new Error("could not parse const Version from version.go");
  return m[1];
}

function git(root, args) {
  return execFileSync("git", ["-C", root, ...args], { encoding: "utf8" }).trim();
}

function tryGit(root, args) {
  try {
    return git(root, args);
  } catch {
    return null;
  }
}

/**
 * Find the latest vX.Y.Z tag reachable from HEAD (or globally if none on HEAD).
 * @param {string} root
 * @returns {string | null}
 */
export function findLatestReleaseTag(root) {
  const tagsRaw = tryGit(root, ["tag", "--list", "v[0-9]*.[0-9]*.[0-9]*", "--sort=-v:refname"]);
  if (!tagsRaw) return null;
  for (const tag of tagsRaw.split("\n")) {
    const trimmed = tag.trim();
    if (/^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(trimmed)) {
      return trimmed;
    }
  }
  return null;
}

/**
 * Evaluate whether a release train cut should be prepared.
 * @param {object} opts
 * @param {string} opts.root
 * @param {number} [opts.maxCommits]
 * @param {boolean} [opts.force]
 * @param {"auto" | "patch" | "minor" | "major"} [opts.bump]
 */
export function evaluateReleaseTrain({ root = DEFAULT_ROOT, maxCommits = 50, force = false, bump = "auto" } = {}) {
  const currentVersion = readCurrentVersion(root);
  const latestTag = findLatestReleaseTag(root);
  const schemaRel = "protocols/schema-versions/v1.json";
  const currentSchemas = JSON.parse(readFileSync(path.join(root, schemaRel), "utf8"));

  let prevSchemas = null;
  let commitLag = 0;
  let recentSubjects = [];

  if (latestTag) {
    const prevRaw = tryGit(root, ["show", `${latestTag}:${schemaRel}`]);
    if (prevRaw) {
      try {
        prevSchemas = JSON.parse(prevRaw);
      } catch {
        prevSchemas = null;
      }
    }
    const countStr = tryGit(root, ["rev-list", "--count", `${latestTag}..HEAD`]);
    commitLag = countStr ? Number(countStr) : 0;
    const logOut = tryGit(root, ["log", "--no-merges", "--format=%h %s", "-n", "50", `${latestTag}..HEAD`]);
    recentSubjects = logOut ? logOut.split("\n").filter(Boolean) : [];
  } else {
    const countStr = tryGit(root, ["rev-list", "--count", "HEAD"]);
    commitLag = countStr ? Number(countStr) : 0;
    const logOut = tryGit(root, ["log", "--no-merges", "--format=%h %s", "-n", "50", "HEAD"]);
    recentSubjects = logOut ? logOut.split("\n").filter(Boolean) : [];
  }

  const schemaDiff = diffSchemas(prevSchemas, currentSchemas);
  const reasons = [];
  if (schemaDiff.changed) {
    reasons.push(`schema-versions changed: ${schemaDiff.changedKeys.join(", ")}`);
  }
  if (commitLag >= maxCommits) {
    reasons.push(`commit lag (${commitLag}) >= threshold (${maxCommits})`);
  }
  if (force) {
    reasons.push("forced via --force");
  }

  const shouldRelease = reasons.length > 0;
  const resolvedBump = bump === "auto" ? (schemaDiff.breaking ? "minor" : "patch") : bump;
  const nextVersion = nextSemver(currentVersion, resolvedBump);

  return {
    shouldRelease,
    reasons,
    currentVersion,
    latestTag,
    commitLag,
    maxCommits,
    schemaDiff,
    bump: resolvedBump,
    nextVersion,
    nextTag: `v${nextVersion}`,
    schemas: currentSchemas,
    recentSubjects,
  };
}

/**
 * Render a release notes markdown draft for docs/releases/vX.Y.Z.md.
 * @param {ReturnType<typeof evaluateReleaseTrain>} plan
 * @returns {string}
 */
export function renderReleaseNotes(plan) {
  const s = plan.schemas;
  const lines = [
    `# DevCouncil ${plan.nextTag} Release Notes`,
    "",
    `DevCouncil ${plan.nextTag} and DevMap ${plan.nextTag} are the same product version (${plan.nextVersion}).`,
    "",
    "## Release Train Summary",
    "",
    `- Previous tag: ${plan.latestTag ?? "(none)"}`,
    `- Commits since previous tag: ${plan.commitLag}`,
    `- Trigger reasons: ${plan.reasons.length > 0 ? plan.reasons.join("; ") : "manual preparation"}`,
    "",
    "## Schema Versions (`protocols/schema-versions/v1.json`)",
    "",
    `- \`devmap_store\`: current **${s.devmap_store?.current_schema_version}**, min reader **${s.devmap_store?.min_reader_schema_version}**`,
    `- \`devmap_formats\`: extraction **${s.devmap_formats?.extraction_schema_version}**, code graph **${s.devmap_formats?.code_graph_schema_version}**, stack lease **${s.devmap_formats?.stack_lease_format}**`,
    `- \`dc_store\`: schema **${s.dc_store?.schema_version}**, workbench **${s.dc_store?.workbench_schema}**`,
    `- \`dc_verify\`: schema **${s.dc_verify?.schema_version}**, evidence **${s.dc_verify?.evidence_schema_version}**`,
    `- \`dc_grep\`: schema **${s.dc_grep?.schema_version}**, cache **${s.dc_grep?.cache_schema}**`,
    "",
    "## Notable Changes",
    "",
  ];
  if (plan.recentSubjects.length === 0) {
    lines.push(`- Automated release train cut for ${plan.nextVersion}.`);
  } else {
    for (const entry of plan.recentSubjects.slice(0, 30)) {
      lines.push(`- ${entry}`);
    }
  }
  lines.push("");
  return lines.join("\n");
}

/**
 * Apply version bumps across rust/Cargo.toml, package.json, package-lock.json,
 * version.go, and docs/releases/vX.Y.Z.md.
 * @param {string} root
 * @param {ReturnType<typeof evaluateReleaseTrain>} plan
 * @returns {string[]} list of modified/created repo-relative paths
 */
export function prepareReleaseFiles(root, plan) {
  const version = plan.nextVersion;
  const touched = [];

  // 1. rust/Cargo.toml ([workspace.package] version)
  const cargoTomlPath = path.join(root, "rust", "Cargo.toml");
  const cargoToml = readFileSync(cargoTomlPath, "utf8");
  const updatedCargoToml = cargoToml.replace(
    /(\[workspace\.package\][\s\S]*?^version\s*=\s*")([^"]+)(")/m,
    `$1${version}$3`,
  );
  if (updatedCargoToml === cargoToml) {
    throw new Error("failed to update [workspace.package] version in rust/Cargo.toml");
  }
  writeFileSync(cargoTomlPath, updatedCargoToml, "utf8");
  touched.push("rust/Cargo.toml");

  // 2. package.json
  const pkgPath = path.join(root, "package.json");
  const pkg = JSON.parse(readFileSync(pkgPath, "utf8"));
  pkg.version = version;
  writeFileSync(pkgPath, `${JSON.stringify(pkg, null, 2)}\n`, "utf8");
  touched.push("package.json");

  // 3. package-lock.json (if present)
  const lockPath = path.join(root, "package-lock.json");
  if (existsSync(lockPath)) {
    const lock = JSON.parse(readFileSync(lockPath, "utf8"));
    lock.version = version;
    if (lock.packages && lock.packages[""]) {
      lock.packages[""].version = version;
    }
    writeFileSync(lockPath, `${JSON.stringify(lock, null, 2)}\n`, "utf8");
    touched.push("package-lock.json");
  }

  // 4. backend/go_orchestrator/devcouncil/version/version.go
  const versionGoRel = path.join("backend", "go_orchestrator", "devcouncil", "version", "version.go");
  const versionGoPath = path.join(root, versionGoRel);
  const versionGo = readFileSync(versionGoPath, "utf8");
  const updatedVersionGo = versionGo.replace(
    /^(const Version = ")([^"]+)(")/m,
    `$1${version}$3`,
  );
  if (updatedVersionGo === versionGo) {
    throw new Error("failed to update const Version in version.go");
  }
  writeFileSync(versionGoPath, updatedVersionGo, "utf8");
  touched.push(versionGoRel.replaceAll(path.sep, "/"));

  // 5. docs/releases/vX.Y.Z.md
  const notesDir = path.join(root, "docs", "releases");
  mkdirSync(notesDir, { recursive: true });
  const notesRel = `docs/releases/${plan.nextTag}.md`;
  const notesPath = path.join(notesDir, `${plan.nextTag}.md`);
  writeFileSync(notesPath, renderReleaseNotes(plan), "utf8");
  touched.push(notesRel);

  return touched;
}

function parseCliArgs(argv) {
  const opts = {
    root: DEFAULT_ROOT,
    mode: "check",
    maxCommits: 50,
    force: false,
    bump: "auto",
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "--check":
        opts.mode = "check";
        break;
      case "--prepare":
        opts.mode = "prepare";
        break;
      case "--force":
        opts.force = true;
        break;
      case "--root":
        opts.root = path.resolve(argv[++i]);
        break;
      case "--max-commits":
        opts.maxCommits = Number(argv[++i]);
        if (!Number.isInteger(opts.maxCommits) || opts.maxCommits < 1) {
          throw new Error("--max-commits must be a positive integer");
        }
        break;
      case "--bump":
        opts.bump = argv[++i];
        if (!["auto", "patch", "minor", "major"].includes(opts.bump)) {
          throw new Error("--bump must be one of auto, patch, minor, major");
        }
        break;
      default:
        throw new Error(`unknown argument: ${arg}`);
    }
  }
  return opts;
}

function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  const plan = evaluateReleaseTrain(opts);
  if (opts.mode === "prepare") {
    if (!plan.shouldRelease) {
      process.stdout.write(`${JSON.stringify({ ...plan, prepared: false, touched: [] }, null, 2)}\n`);
      return;
    }
    const touched = prepareReleaseFiles(opts.root, plan);
    process.stdout.write(`${JSON.stringify({ ...plan, prepared: true, touched }, null, 2)}\n`);
    return;
  }
  process.stdout.write(`${JSON.stringify(plan, null, 2)}\n`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main();
}
