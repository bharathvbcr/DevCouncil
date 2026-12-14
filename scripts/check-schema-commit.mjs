#!/usr/bin/env node
/**
 * Pull-request schema-commit gate and release-please manifest validator.
 *
 * Detects diffs to the four tracked schema constants defined in VERSIONING.md:
 *   - rust/devmap-store/src/schema.rs       (CURRENT_SCHEMA_VERSION)
 *   - rust/dc-store/src/lib.rs              (SCHEMA_VERSION)
 *   - rust/dc-store/src/workbench/mod.rs    (WORKBENCH_SCHEMA)
 *   - rust/dc-verify/src/wire_gen.rs        (SCHEMA_VERSION)
 *
 * When any tracked schema constant changes, the PR title, PR body, or commit
 * messages in the PR range must carry either:
 *   - a Conventional Commit breaking marker (`!:` or `BREAKING CHANGE:` /
 *     `BREAKING-CHANGE:` footer), or
 *   - a Conventional Commit minor/feature bump header (`feat:` or `feat(scope):`).
 *
 * Also supports `--validate-manifest` to dry-run validate
 * `release-please-config.json` and `.release-please-manifest.json` against the
 * workspace version files.
 *
 * Exit codes: 0 pass · 1 gate violation · 2 invocation/git error
 */
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export const TRACKED_SCHEMA_CONSTANTS = [
  {
    file: "rust/devmap-store/src/schema.rs",
    constant: "CURRENT_SCHEMA_VERSION",
  },
  {
    file: "rust/dc-store/src/lib.rs",
    constant: "SCHEMA_VERSION",
  },
  {
    file: "rust/dc-store/src/workbench/mod.rs",
    constant: "WORKBENCH_SCHEMA",
  },
  {
    file: "rust/dc-verify/src/wire_gen.rs",
    constant: "SCHEMA_VERSION",
  },
];

const BREAKING_HEADER_RE = /^[a-z][a-z0-9-]*(?:\([^)\r\n]+\))?!:\s+\S/m;
const BREAKING_FOOTER_RE = /^BREAKING[- ]CHANGE:\s+\S/m;
const FEAT_HEADER_RE = /^feat(?:\([^)\r\n]+\))?:\s+\S/m;

/**
 * Parses a unified diff (`git diff`) and returns the tracked schema constants
 * whose `const <NAME>` declaration was added or removed.
 *
 * @param {string} diffText
 * @returns {{ file: string, constant: string }[]}
 */
export function detectSchemaConstantChanges(diffText) {
  /** @type {{ file: string, constant: string }[]} */
  const changed = [];
  const seen = new Set();
  let currentFile = null;

  for (const line of diffText.split(/\r?\n/)) {
    if (line.startsWith("diff --git ")) {
      const m = /^diff --git a\/(.+?) b\/(.+)$/.exec(line);
      currentFile = m ? m[2] : null;
      continue;
    }
    if (line.startsWith("+++ b/")) {
      currentFile = line.slice("+++ b/".length);
      continue;
    }
    if (!currentFile) continue;
    if (
      (!line.startsWith("+") && !line.startsWith("-")) ||
      line.startsWith("+++") ||
      line.startsWith("---")
    ) {
      continue;
    }

    const body = line.slice(1);
    for (const entry of TRACKED_SCHEMA_CONSTANTS) {
      if (entry.file !== currentFile) continue;
      const key = `${entry.file}:${entry.constant}`;
      if (seen.has(key)) continue;
      const declRe = new RegExp(`^\\s*(?:pub(?:\\([^)]*\\))?\\s+)?const\\s+${entry.constant}\\b`);
      if (declRe.test(body)) {
        seen.add(key);
        changed.push(entry);
      }
    }
  }
  return changed;
}

/**
 * Checks whether a single text block (PR title, PR body, or commit message)
 * carries a valid Conventional Commit indicator for a schema bump per
 * VERSIONING.md.
 *
 * @param {string} text
 * @returns {{ ok: boolean, kind: "breaking" | "minor" | null }}
 */
export function classifyCommitText(text) {
  if (!text || typeof text !== "string") return { ok: false, kind: null };
  const trimmed = text.trim();
  if (!trimmed) return { ok: false, kind: null };
  if (BREAKING_HEADER_RE.test(trimmed) || BREAKING_FOOTER_RE.test(trimmed)) {
    return { ok: true, kind: "breaking" };
  }
  if (FEAT_HEADER_RE.test(trimmed)) {
    return { ok: true, kind: "minor" };
  }
  return { ok: false, kind: null };
}

/**
 * Evaluates a diff against a set of commit messages / PR metadata.
 *
 * @param {string} diffText
 * @param {string[]} messages
 * @returns {{ ok: boolean, changed: { file: string, constant: string }[], matchedKind: "breaking" | "minor" | null, reason: string | null }}
 */
export function evaluateSchemaCommit(diffText, messages) {
  const changed = detectSchemaConstantChanges(diffText);
  if (changed.length === 0) {
    return { ok: true, changed: [], matchedKind: null, reason: null };
  }
  for (const msg of messages) {
    const res = classifyCommitText(msg);
    if (res.ok) {
      return { ok: true, changed, matchedKind: res.kind, reason: null };
    }
  }
  const names = changed.map((c) => `${c.file} (${c.constant})`).join(", ");
  return {
    ok: false,
    changed,
    matchedKind: null,
    reason:
      `Schema constant change detected in ${names}, but neither the PR title/body nor any commit ` +
      `carries a Conventional Commit breaking marker (\`!:\` or \`BREAKING CHANGE:\` footer) or ` +
      `minor bump header (\`feat:\` / \`feat(scope):\`). See VERSIONING.md.`,
  };
}

/**
 * Dry-run validates release-please-config.json and .release-please-manifest.json
 * against the workspace version files (package.json, package-lock.json,
 * rust/Cargo.toml, backend/go_orchestrator/devcouncil/version/version.go, and
 * root CHANGELOG.md).
 *
 * @param {string} repoRoot
 * @returns {string[]} list of errors (empty if valid)
 */
export function validateReleasePleaseManifest(repoRoot) {
  /** @type {string[]} */
  const errors = [];
  const configPath = path.join(repoRoot, "release-please-config.json");
  const manifestPath = path.join(repoRoot, ".release-please-manifest.json");

  if (!existsSync(configPath)) {
    errors.push("missing release-please-config.json");
    return errors;
  }
  if (!existsSync(manifestPath)) {
    errors.push("missing .release-please-manifest.json");
    return errors;
  }

  let config;
  try {
    config = JSON.parse(readFileSync(configPath, "utf8"));
  } catch (err) {
    errors.push(`release-please-config.json is not valid JSON: ${err.message}`);
    return errors;
  }

  let manifest;
  try {
    manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  } catch (err) {
    errors.push(`.release-please-manifest.json is not valid JSON: ${err.message}`);
    return errors;
  }

  const rootPkg = config?.packages?.["."];
  if (!rootPkg) {
    errors.push('release-please-config.json must configure packages["."]');
    return errors;
  }
  if (rootPkg["release-type"] !== "node") {
    errors.push(`packages["."].release-type must be "node", got ${JSON.stringify(rootPkg["release-type"])}`);
  }
  const changelogRel = rootPkg["changelog-path"] ?? "CHANGELOG.md";
  if (!existsSync(path.join(repoRoot, changelogRel))) {
    errors.push(`configured changelog-path ${changelogRel} does not exist`);
  }

  const manifestVersion = manifest?.["."];
  if (typeof manifestVersion !== "string" || !/^\d+\.\d+\.\d+$/.test(manifestVersion)) {
    errors.push(`.release-please-manifest.json["."] must be a SemVer string, got ${JSON.stringify(manifestVersion)}`);
    return errors;
  }

  for (const npmFile of ["package.json", "package-lock.json"]) {
    const p = path.join(repoRoot, npmFile);
    if (!existsSync(p)) {
      errors.push(`missing ${npmFile}`);
      continue;
    }
    try {
      const parsed = JSON.parse(readFileSync(p, "utf8"));
      if (parsed.version !== manifestVersion) {
        errors.push(`${npmFile} version (${parsed.version}) != .release-please-manifest.json (${manifestVersion})`);
      }
    } catch (err) {
      errors.push(`${npmFile} is not valid JSON: ${err.message}`);
    }
  }

  const extraFiles = Array.isArray(rootPkg["extra-files"]) ? rootPkg["extra-files"] : [];
  const requiredExtra = [
    "rust/Cargo.toml",
    "backend/go_orchestrator/devcouncil/version/version.go",
  ];
  for (const req of requiredExtra) {
    const entry = extraFiles.find((f) => (typeof f === "string" ? f : f?.path) === req);
    if (!entry) {
      errors.push(`release-please-config.json extra-files is missing ${req}`);
      continue;
    }
    const full = path.join(repoRoot, req);
    if (!existsSync(full)) {
      errors.push(`extra-files target does not exist: ${req}`);
      continue;
    }
    const content = readFileSync(full, "utf8");
    if (req === "rust/Cargo.toml") {
      if (typeof entry !== "object" || entry.type !== "toml" || entry.jsonpath !== "$.workspace.package.version") {
        errors.push('rust/Cargo.toml extra-files entry must use type "toml" and jsonpath "$.workspace.package.version"');
      }
      if (!new RegExp(`^version\\s*=\\s*"${manifestVersion.replaceAll(".", "\\.")}"`, "m").test(content)) {
        errors.push(`rust/Cargo.toml does not contain version = "${manifestVersion}"`);
      }
    }
    if (req === "backend/go_orchestrator/devcouncil/version/version.go") {
      if (typeof entry !== "object" || entry.type !== "generic") {
        errors.push('version.go extra-files entry must use type "generic"');
      }
      if (!content.includes("x-release-please-version")) {
        errors.push("backend/go_orchestrator/devcouncil/version/version.go is missing x-release-please-version marker");
      }
      if (!new RegExp(`^const Version = "${manifestVersion.replaceAll(".", "\\.")}"`, "m").test(content)) {
        errors.push(`version.go does not contain const Version = "${manifestVersion}"`);
      }
    }
  }

  return errors;
}

function runGit(args, cwd) {
  const res = spawnSync("git", args, { cwd, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error(`git ${args.join(" ")} failed (exit ${res.status}): ${(res.stderr || "").trim()}`);
  }
  return res.stdout;
}

export function main(argv = process.argv.slice(2), env = process.env) {
  if (argv.includes("--validate-manifest")) {
    const errors = validateReleasePleaseManifest(REPO_ROOT);
    if (errors.length > 0) {
      for (const e of errors) console.error(`FAIL: ${e}`);
      return 1;
    }
    console.log("OK: release-please-config.json and .release-please-manifest.json validated against workspace files");
    return 0;
  }

  let base = env.BASE_SHA || "";
  let head = env.HEAD_SHA || "HEAD";
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--base" && argv[i + 1]) base = argv[++i];
    else if (argv[i] === "--head" && argv[i + 1]) head = argv[++i];
  }
  if (!base) {
    console.error("Usage: node scripts/check-schema-commit.mjs --base <sha> [--head <sha>] | --validate-manifest");
    return 2;
  }

  const trackedPaths = TRACKED_SCHEMA_CONSTANTS.map((c) => c.file);
  let diffText;
  let commitLog;
  try {
    diffText = runGit(["diff", `${base}...${head}`, "--", ...trackedPaths], REPO_ROOT);
    commitLog = runGit(["log", "--format=%B%x1e", `${base}..${head}`], REPO_ROOT);
  } catch (err) {
    console.error(`ERROR: ${err.message}`);
    return 2;
  }

  const messages = [];
  if (env.PR_TITLE) {
    messages.push(env.PR_BODY ? `${env.PR_TITLE}\n\n${env.PR_BODY}` : env.PR_TITLE);
  }
  for (const raw of commitLog.split("\x1e")) {
    const trimmed = raw.trim();
    if (trimmed) messages.push(trimmed);
  }

  const result = evaluateSchemaCommit(diffText, messages);
  if (!result.ok) {
    console.error(`FAIL: ${result.reason}`);
    return 1;
  }
  if (result.changed.length === 0) {
    console.log("OK: no tracked schema constants modified");
  } else {
    const names = result.changed.map((c) => `${c.file}:${c.constant}`).join(", ");
    console.log(`OK: schema constant change (${names}) carries ${result.matchedKind} Conventional Commit marker`);
  }
  return 0;
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = main();
}
