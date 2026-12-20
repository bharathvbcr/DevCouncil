#!/usr/bin/env node
/**
 * Shared contract checker for the cross-repo research ledger and experimental
 * flag namespaces (DevCouncil).
 *
 * Verifies:
 *   1. docs/research/ledger.json conforms to protocols/research-ledger/v1.schema.json.
 *   2. Every registered study points to an existing docs/research/<topic>.md file
 *      containing all five required sections with non-empty content.
 *   3. Every DEVMAP_EXP_* env var in Go/Rust sources and every Cargo `exp-*`
 *      feature in Cargo.toml manifests or Rust cfg attributes maps to a valid
 *      ledger entry and study file (and fails with the missing docs/research/<topic>.md
 *      path when unregistered).
 *   4. No Cargo `default` feature list enables any `exp-*` feature.
 *   5. No `active`, `iterate`, or `proposed` experimental env flag defaults to enabled.
 *   6. No `adopt` or `drop` study leaves dangling experimental flags in code.
 *
 * Exit codes: 0 holds · 1 contract violation · 2 check could not run.
 */
import { existsSync, lstatSync, readFileSync, readdirSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export const REPO_NAME = "DevCouncil";
export const SCHEMA_REL = "protocols/research-ledger/v1.schema.json";
export const LEDGER_REL = "docs/research/ledger.json";
export const ENV_PREFIX = "DEVMAP_EXP_";

export const REQUIRED_SECTIONS = Object.freeze([
  "Pre-stated hypothesis",
  "Refuting result",
  "Baseline comparison",
  "Decision",
  "Owning-loop handover spec",
]);

const ALLOWED_TOP_KEYS = new Set(["schema_version", "repository", "entries"]);
const ALLOWED_ENTRY_KEYS = new Set([
  "study_id",
  "repository",
  "flag_name",
  "flag_kind",
  "status",
  "hypothesis_summary",
  "owning_loop",
  "study_path",
  "legacy",
  "aliases",
  "migration_notes",
]);
const REQUIRED_ENTRY_KEYS = Object.freeze([
  "study_id",
  "repository",
  "flag_name",
  "flag_kind",
  "status",
  "hypothesis_summary",
  "owning_loop",
  "study_path",
]);
const ALLOWED_REPOS = new Set(["DevCouncil", "Manvi"]);
const ALLOWED_FLAG_KINDS = new Set(["env", "cargo_feature", "cli_flag"]);
const ALLOWED_STATUSES = new Set(["proposed", "active", "iterate", "adopt", "drop", "grandfathered"]);
const STUDY_ID_RE = /^[a-z0-9][a-z0-9-]*$/;
const STUDY_PATH_RE = /^docs\/research\/[a-z0-9][a-z0-9-]*\.md$/;
const CARGO_EXP_FEATURE_RE = /^exp-[a-z0-9][a-z0-9_-]*$/;
const RUST_CFG_EXP_RE = /feature\s*=\s*"(exp-[a-z0-9][a-z0-9_-]*)"/g;

const IGNORED_DIRS = new Set([
  ".git",
  "target",
  "node_modules",
  "vendor",
  "testdata",
  "fuzz",
  "dist",
  ".devcouncil",
]);

/**
 * Derive the expected docs/research/<topic>.md path for an experimental flag.
 * @param {string} flag
 * @returns {string}
 */
export function expectedStudyPathForFlag(flag) {
  let slug = flag;
  if (slug.startsWith("DEVMAP_EXP_")) slug = slug.slice("DEVMAP_EXP_".length);
  else if (slug.startsWith("MANVI_EXP_")) slug = slug.slice("MANVI_EXP_".length);
  else if (slug.startsWith("exp-")) slug = slug.slice("exp-".length);
  slug = slug.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  return `docs/research/${slug || "unnamed"}.md`;
}

/**
 * Validate a parsed ledger object against the shared research-ledger v1 schema rules.
 * @param {any} ledger
 * @param {string} expectedRepo
 * @returns {string[]}
 */
export function validateLedgerSchema(ledger, expectedRepo = REPO_NAME) {
  /** @type {string[]} */
  const errors = [];
  if (!ledger || typeof ledger !== "object" || Array.isArray(ledger)) {
    return ["docs/research/ledger.json must be a JSON object"];
  }
  for (const key of Object.keys(ledger)) {
    if (!ALLOWED_TOP_KEYS.has(key)) {
      errors.push(`docs/research/ledger.json has unknown top-level field: ${key}`);
    }
  }
  if (ledger.schema_version !== 1) {
    errors.push(`docs/research/ledger.json schema_version must be 1 (got ${JSON.stringify(ledger.schema_version)})`);
  }
  if (!ALLOWED_REPOS.has(ledger.repository)) {
    errors.push(`docs/research/ledger.json repository must be DevCouncil or Manvi (got ${JSON.stringify(ledger.repository)})`);
  } else if (ledger.repository !== expectedRepo) {
    errors.push(`docs/research/ledger.json repository is ${JSON.stringify(ledger.repository)}, expected ${JSON.stringify(expectedRepo)}`);
  }
  if (!Array.isArray(ledger.entries)) {
    errors.push("docs/research/ledger.json entries must be an array");
    return errors;
  }

  const seenStudies = new Set();
  const seenFlags = new Set();
  for (let i = 0; i < ledger.entries.length; i += 1) {
    const entry = ledger.entries[i];
    const prefix = `docs/research/ledger.json entries[${i}]`;
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) {
      errors.push(`${prefix} must be an object`);
      continue;
    }
    for (const key of Object.keys(entry)) {
      if (!ALLOWED_ENTRY_KEYS.has(key)) {
        errors.push(`${prefix} has unknown field: ${key}`);
      }
    }
    for (const req of REQUIRED_ENTRY_KEYS) {
      if (!(req in entry)) {
        errors.push(`${prefix} is missing required field: ${req}`);
      }
    }
    if (typeof entry.study_id !== "string" || !STUDY_ID_RE.test(entry.study_id)) {
      errors.push(`${prefix}.study_id must match ^[a-z0-9][a-z0-9-]*$`);
    } else if (seenStudies.has(entry.study_id)) {
      errors.push(`${prefix}.study_id duplicates ${JSON.stringify(entry.study_id)}`);
    } else {
      seenStudies.add(entry.study_id);
    }
    if (entry.repository !== expectedRepo) {
      errors.push(`${prefix}.repository must be ${JSON.stringify(expectedRepo)} (got ${JSON.stringify(entry.repository)})`);
    }
    if (typeof entry.flag_name !== "string" || entry.flag_name.trim().length === 0) {
      errors.push(`${prefix}.flag_name must be a non-empty string`);
    } else if (seenFlags.has(entry.flag_name)) {
      errors.push(`${prefix}.flag_name duplicates ${JSON.stringify(entry.flag_name)}`);
    } else {
      seenFlags.add(entry.flag_name);
    }
    if (!ALLOWED_FLAG_KINDS.has(entry.flag_kind)) {
      errors.push(`${prefix}.flag_kind must be one of env, cargo_feature, cli_flag`);
    }
    if (!ALLOWED_STATUSES.has(entry.status)) {
      errors.push(`${prefix}.status must be one of proposed, active, iterate, adopt, drop, grandfathered`);
    }
    if (typeof entry.hypothesis_summary !== "string" || entry.hypothesis_summary.trim().length === 0) {
      errors.push(`${prefix}.hypothesis_summary must be a non-empty string`);
    }
    if (typeof entry.owning_loop !== "string" || entry.owning_loop.trim().length === 0) {
      errors.push(`${prefix}.owning_loop must be a non-empty string`);
    }
    if (typeof entry.study_path !== "string" || !STUDY_PATH_RE.test(entry.study_path)) {
      errors.push(`${prefix}.study_path must match ^docs/research/[a-z0-9][a-z0-9-]*\\.md$`);
    }
    if ("legacy" in entry && typeof entry.legacy !== "boolean") {
      errors.push(`${prefix}.legacy must be a boolean`);
    }
    if ("aliases" in entry) {
      if (!Array.isArray(entry.aliases)) {
        errors.push(`${prefix}.aliases must be an array of non-empty strings`);
      } else {
        const localAliases = new Set();
        for (const alias of entry.aliases) {
          if (typeof alias !== "string" || alias.trim().length === 0) {
            errors.push(`${prefix}.aliases contains an invalid entry`);
          } else if (localAliases.has(alias) || seenFlags.has(alias)) {
            errors.push(`${prefix}.aliases duplicates flag ${JSON.stringify(alias)}`);
          } else {
            localAliases.add(alias);
            seenFlags.add(alias);
          }
        }
      }
    }
    if ("migration_notes" in entry && (typeof entry.migration_notes !== "string" || entry.migration_notes.trim().length === 0)) {
      errors.push(`${prefix}.migration_notes must be a non-empty string`);
    }
  }
  return errors;
}

/**
 * Verify that a study Markdown document contains all required headings with non-empty bodies.
 * @param {string} markdown
 * @param {string} relPath
 * @returns {string[]}
 */
export function validateStudyDocument(markdown, relPath) {
  /** @type {string[]} */
  const errors = [];
  const lines = markdown.split(/\r?\n/);
  /** @type {Map<string, string[]>} */
  const sections = new Map();
  let current = null;
  for (const line of lines) {
    const m = /^##\s+(.+?)\s*$/.exec(line);
    if (m) {
      current = m[1].trim().toLowerCase();
      if (!sections.has(current)) sections.set(current, []);
    } else if (current !== null) {
      sections.get(current).push(line);
    }
  }
  for (const heading of REQUIRED_SECTIONS) {
    const key = heading.toLowerCase();
    if (!sections.has(key)) {
      errors.push(`${relPath}: missing required section heading "## ${heading}"`);
      continue;
    }
    const body = sections.get(key).join("\n").trim();
    if (body.length === 0) {
      errors.push(`${relPath}: section "## ${heading}" must not be empty`);
    }
  }
  return errors;
}

/**
 * Parse the [features] table of a Cargo.toml file, returning declared `exp-*`
 * feature names and any `exp-*` features mistakenly enabled in `default = [...]`.
 * @param {string} tomlText
 * @returns {{ expFeatures: string[], defaultExpFeatures: string[] }}
 */
export function parseCargoFeatures(tomlText) {
  /** @type {string[]} */
  const expFeatures = [];
  /** @type {string[]} */
  const defaultExpFeatures = [];
  const lines = tomlText.split(/\r?\n/);
  let inFeatures = false;
  let collectingDefault = false;
  let defaultBuf = "";

  const flushDefault = () => {
    const matches = defaultBuf.matchAll(/"([^"]+)"/g);
    for (const m of matches) {
      if (CARGO_EXP_FEATURE_RE.test(m[1])) {
        defaultExpFeatures.push(m[1]);
      }
    }
    collectingDefault = false;
    defaultBuf = "";
  };

  for (const raw of lines) {
    const line = raw.replace(/#.*$/, "").trim();
    if (!line) continue;
    if (line.startsWith("[")) {
      if (collectingDefault) flushDefault();
      inFeatures = line === "[features]";
      continue;
    }
    if (!inFeatures) continue;

    if (collectingDefault) {
      defaultBuf += " " + line;
      if (line.includes("]")) flushDefault();
      continue;
    }

    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const key = line.slice(0, eq).trim().replace(/^"|"$/g, "");
    const val = line.slice(eq + 1).trim();
    if (CARGO_EXP_FEATURE_RE.test(key)) {
      expFeatures.push(key);
    }
    if (key === "default") {
      defaultBuf = val;
      if (val.includes("]")) flushDefault();
      else collectingDefault = true;
    }
  }
  if (collectingDefault) flushDefault();
  return { expFeatures, defaultExpFeatures };
}

/**
 * Walk a directory recursively, collecting matching files while skipping ignored directories.
 * Symlinked subdirectories are followed safely (with realpath cycle protection) only when
 * `followSymlinks` is true.
 * @param {string} dir
 * @param {{ followSymlinks?: boolean, visited?: Set<string> }} [opts]
 * @returns {string[]}
 */
function walkTree(dir, opts = {}) {
  const { followSymlinks = false, visited = new Set() } = opts;
  /** @type {string[]} */
  const out = [];
  if (!existsSync(dir)) return out;
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return out;
  }
  for (const entry of entries) {
    if (IGNORED_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkTree(full, { followSymlinks, visited }));
    } else if (entry.isSymbolicLink() && followSymlinks) {
      try {
        const st = statSync(full);
        if (st.isDirectory()) {
          const key = `${st.dev}:${st.ino}`;
          if (!visited.has(key)) {
            visited.add(key);
            out.push(...walkTree(full, { followSymlinks, visited }));
          }
        } else if (st.isFile()) {
          out.push(full);
        }
      } catch {
        // Broken symlink: ignore cleanly so offline checks stay resilient.
      }
    } else if (entry.isFile()) {
      out.push(full);
    }
  }
  return out;
}

/**
 * Strip `//` line comments and Rust `#[cfg(test)]` trailing test blocks from source text
 * so static flag-default inspection only examines production code.
 * @param {string} text
 * @param {boolean} isRust
 * @returns {string}
 */
function stripNonProductionCode(text, isRust) {
  let src = text;
  if (isRust) {
    const cfgTestIdx = src.search(/#\[cfg\(test\)\]/);
    if (cfgTestIdx >= 0) {
      src = src.slice(0, cfgTestIdx);
    }
  }
  return src.replace(/\/\/[^\r\n]*/g, "");
}

const OFF_VARIANT_RE = /^(?:Off|Disabled|None|False|No|Unset)$/i;
const TRUTHY_STR_RE = /^(?:1|true|yes|on|enabled|hybrid|full)$/i;
const FALSY_STR_RE = /^(?:0|false|no|off|disabled)$/i;

/**
 * Inspect Rust or Go production source text for experimental environment flags
 * (`envPrefix*`) that default to enabled when unset or empty.
 * @param {string} text
 * @param {string} relFile
 * @param {string} [envPrefix]
 * @returns {Array<{ flag: string, file: string, reason: string }>}
 */
export function detectDefaultOnEnvFlags(text, relFile, envPrefix = ENV_PREFIX) {
  const isRust = relFile.endsWith(".rs");
  const isGo = relFile.endsWith(".go");
  if (!isRust && !isGo) return [];

  const prod = stripNonProductionCode(text, isRust);
  const envRe = new RegExp(`\\b(${envPrefix}[A-Z0-9_]+)\\b`, "g");

  /** @type {Set<string>} */
  const mentionedFlags = new Set();
  for (const m of prod.matchAll(envRe)) {
    mentionedFlags.add(m[1]);
  }
  if (mentionedFlags.size === 0) return [];

  // Map constant identifiers to their underlying DEVMAP_EXP_* flag name.
  /** @type {Map<string, string>} */
  const constToFlag = new Map();
  if (isRust) {
    const rustConstRe = new RegExp(
      `\\bconst\\s+([A-Z][A-Z0-9_]*)\\s*:\\s*&\\s*(?:'static\\s+)?str\\s*=\\s*"(${envPrefix}[A-Z0-9_]+)"`,
      "g",
    );
    for (const m of prod.matchAll(rustConstRe)) {
      constToFlag.set(m[1], m[2]);
    }
  } else if (isGo) {
    const goConstRe = new RegExp(
      `\\b([A-Za-z_][A-Za-z0-9_]*)\\s*(?:string\\s*)?=\\s*"(${envPrefix}[A-Z0-9_]+)"`,
      "g",
    );
    for (const m of prod.matchAll(goConstRe)) {
      constToFlag.set(m[1], m[2]);
    }
  }

  /** @type {Array<{ flag: string, file: string, reason: string }>} */
  const violations = [];
  /** @type {Set<string>} */
  const seen = new Set();
  const record = (flag, reason) => {
    const key = `${flag}:${reason}`;
    if (!seen.has(key)) {
      seen.add(key);
      violations.push({ flag, file: relFile, reason });
    }
  };

  if (isRust) {
    // Check if the file has #[default] on a non-Off enum variant.
    const defaultVariantMatch = /#\[default\]\s*(?:#\[[^\]]*\]\s*)*([A-Z][A-Za-z0-9_]*)\b/.exec(prod);
    const nonOffDefaultVariant =
      defaultVariantMatch && !OFF_VARIANT_RE.test(defaultVariantMatch[1])
        ? defaultVariantMatch[1]
        : null;

    // Inspect each std::env::var / env::var / env::var_os call.
    const varCallRe = /\b(?:std::)?env::(?:var|var_os)\s*\(\s*([^)]+)\)/g;
    for (const m of prod.matchAll(varCallRe)) {
      const rawArg = m[1].trim();
      let flag = null;
      const litMatch = new RegExp(`^"(${envPrefix}[A-Z0-9_]+)"$`).exec(rawArg);
      if (litMatch) {
        flag = litMatch[1];
      } else if (constToFlag.has(rawArg)) {
        flag = constToFlag.get(rawArg);
      }
      if (!flag) continue;

      const afterStart = m.index + m[0].length;
      const window = prod.slice(afterStart, afterStart + 450);
      // Stop at the end of the enclosing function/item if earlier.
      const expr = window.split(/\n\s*(?:pub\s+)?fn\s+/)[0];

      if (/\.unwrap_or\s*\(\s*true\s*\)/.test(expr) || /\.unwrap_or_else\s*\([^)]*=>\s*true\s*\)/.test(expr)) {
        record(flag, "Rust env lookup defaults to `true` when unset");
        continue;
      }
      if (/\.map_or\s*\(\s*true\s*,/.test(expr) || /\.map_or_else\s*\(\s*\|\|\s*true\s*,/.test(expr)) {
        record(flag, "Rust env lookup defaults to `true` via map_or/map_or_else");
        continue;
      }
      const strDefault = /\.unwrap_or(?:_else)?\s*\([^)]*"([^"]+)"/.exec(expr);
      if (strDefault && TRUTHY_STR_RE.test(strDefault[1])) {
        record(flag, `Rust env lookup defaults to truthy value ${JSON.stringify(strDefault[1])}`);
        continue;
      }
      const enumDefault = /\.unwrap_or\s*\(\s*(?:[A-Za-z_][A-Za-z0-9_]*::)+([A-Z][A-Za-z0-9_]*)\s*\)/.exec(expr);
      if (enumDefault && !OFF_VARIANT_RE.test(enumDefault[1])) {
        record(flag, `Rust env lookup defaults to enabled variant ${enumDefault[1]}`);
        continue;
      }
      if (/\.unwrap_or_default\s*\(\s*\)/.test(expr) && nonOffDefaultVariant) {
        record(flag, `Rust env lookup uses unwrap_or_default() with #[default] ${nonOffDefaultVariant}`);
        continue;
      }
      const negOptOut = /!=\s*(?:Ok\s*\(\s*)?"([^"]+)"/.exec(expr);
      if (negOptOut && FALSY_STR_RE.test(negOptOut[1])) {
        record(flag, `Rust env lookup uses opt-out negation (!= ${JSON.stringify(negOptOut[1])})`);
        continue;
      }
    }
  } else if (isGo) {
    // Inspect os.Getenv(...) and os.LookupEnv(...) calls.
    const goEnvRe = /\bos\.(Getenv|LookupEnv)\s*\(\s*([^)]+)\)/g;
    for (const m of prod.matchAll(goEnvRe)) {
      const fnName = m[1];
      const rawArg = m[2].trim();
      let flag = null;
      const litMatch = new RegExp(`^"(${envPrefix}[A-Z0-9_]+)"$`).exec(rawArg);
      if (litMatch) {
        flag = litMatch[1];
      } else if (constToFlag.has(rawArg)) {
        flag = constToFlag.get(rawArg);
      }
      if (!flag) continue;

      const afterStart = m.index + m[0].length;
      const window = prod.slice(afterStart, afterStart + 350);
      const expr = window.split(/\nfunc\s+/)[0];

      const negOptOut = /!=\s*"([^"]+)"/.exec(expr);
      if (negOptOut && FALSY_STR_RE.test(negOptOut[1])) {
        record(flag, `Go env lookup uses opt-out negation (!= ${JSON.stringify(negOptOut[1])})`);
        continue;
      }
      if (fnName === "LookupEnv" && /!\s*[A-Za-z_][A-Za-z0-9_]*\s*\{[^}]*return\s+true\b/.test(expr)) {
        record(flag, "Go os.LookupEnv returns true when env var is unset");
        continue;
      }
      if (/==\s*""\s*\{[^}]*return\s+true\b/.test(expr)) {
        record(flag, "Go env lookup returns true when env var is empty");
        continue;
      }
    }
  }

  return violations;
}

/**
 * Scan Go sources, Rust sources, and Cargo.toml manifests under root for
 * experimental environment variables and Cargo `exp-*` features.
 * @param {string} root
 * @param {{ envPrefix?: string, scanRoots?: string[], followSymlinks?: boolean }} [opts]
 * @returns {{ flags: Array<{ flag: string, kind: "env" | "cargo_feature", file: string }>, defaultExpViolations: Array<{ feature: string, file: string }>, defaultOnEnvViolations: Array<{ flag: string, file: string, reason: string }> }}
 */
export function scanExperimentalFlags(root, opts = {}) {
  const envPrefix = opts.envPrefix ?? ENV_PREFIX;
  const scanRoots = opts.scanRoots ?? ["backend", "rust"];
  const followSymlinks = opts.followSymlinks ?? false;
  const envRe = new RegExp(`\\b(${envPrefix}[A-Z0-9_]+)\\b`, "g");

  /** @type {Array<{ flag: string, kind: "env" | "cargo_feature", file: string }>} */
  const flags = [];
  /** @type {Array<{ feature: string, file: string }>} */
  const defaultExpViolations = [];
  /** @type {Array<{ flag: string, file: string, reason: string }>} */
  const defaultOnEnvViolations = [];

  for (const relRoot of scanRoots) {
    const absRoot = path.join(root, relRoot);
    if (!existsSync(absRoot)) continue;
    let files;
    try {
      const st = lstatSync(absRoot);
      files = st.isFile() ? [absRoot] : walkTree(absRoot, { followSymlinks });
    } catch {
      continue;
    }

    for (const file of files) {
      const rel = path.relative(root, file).split(path.sep).join("/");
      const base = path.basename(file);
      if (base === "Cargo.toml") {
        const text = readFileSync(file, "utf8");
        const { expFeatures, defaultExpFeatures } = parseCargoFeatures(text);
        for (const feat of expFeatures) {
          flags.push({ flag: feat, kind: "cargo_feature", file: rel });
        }
        for (const feat of defaultExpFeatures) {
          defaultExpViolations.push({ feature: feat, file: rel });
        }
        continue;
      }
      if (base.endsWith(".go")) {
        if (base.endsWith("_test.go")) continue;
        const text = readFileSync(file, "utf8");
        for (const m of text.matchAll(envRe)) {
          flags.push({ flag: m[1], kind: "env", file: rel });
        }
        defaultOnEnvViolations.push(...detectDefaultOnEnvFlags(text, rel, envPrefix));
        continue;
      }
      if (base.endsWith(".rs")) {
        if (rel.includes("/tests/") || base.endsWith("_test.rs") || base.endsWith("_tests.rs")) continue;
        const text = readFileSync(file, "utf8");
        for (const m of text.matchAll(envRe)) {
          flags.push({ flag: m[1], kind: "env", file: rel });
        }
        for (const m of text.matchAll(RUST_CFG_EXP_RE)) {
          flags.push({ flag: m[1], kind: "cargo_feature", file: rel });
        }
        defaultOnEnvViolations.push(...detectDefaultOnEnvFlags(text, rel, envPrefix));
      }
    }
  }
  return { flags, defaultExpViolations, defaultOnEnvViolations };
}

/**
 * Run the full research-ledger and experimental-flag contract check on `root`.
 * @param {string} [root]
 * @param {{ repo?: string, schemaRel?: string, envPrefix?: string, scanRoots?: string[], followSymlinks?: boolean }} [opts]
 * @returns {{ errors: string[], entries: number, scannedFlags: number }}
 */
export function checkResearchLedger(root = DEFAULT_ROOT, opts = {}) {
  const repo = opts.repo ?? REPO_NAME;
  const schemaRel = opts.schemaRel ?? SCHEMA_REL;
  const envPrefix = opts.envPrefix ?? ENV_PREFIX;
  const scanRoots = opts.scanRoots ?? ["backend", "rust"];
  const followSymlinks = opts.followSymlinks ?? false;

  /** @type {string[]} */
  const errors = [];

  const schemaPath = path.join(root, schemaRel);
  if (!existsSync(schemaPath)) {
    errors.push(`missing research ledger schema: ${schemaRel}`);
  } else {
    try {
      const schema = JSON.parse(readFileSync(schemaPath, "utf8"));
      if (!schema || typeof schema !== "object" || schema.type !== "object") {
        errors.push(`${schemaRel}: must be a JSON Schema object`);
      }
    } catch (err) {
      errors.push(`${schemaRel}: invalid JSON (${err instanceof Error ? err.message : String(err)})`);
    }
  }

  const ledgerPath = path.join(root, LEDGER_REL);
  if (!existsSync(ledgerPath)) {
    errors.push(`missing research ledger: ${LEDGER_REL}`);
    return { errors, entries: 0, scannedFlags: 0 };
  }

  let ledger;
  try {
    ledger = JSON.parse(readFileSync(ledgerPath, "utf8"));
  } catch (err) {
    errors.push(`${LEDGER_REL}: invalid JSON (${err instanceof Error ? err.message : String(err)})`);
    return { errors, entries: 0, scannedFlags: 0 };
  }

  errors.push(...validateLedgerSchema(ledger, repo));

  /** @type {Map<string, any>} */
  const byFlag = new Map();
  const entries = Array.isArray(ledger.entries) ? ledger.entries : [];
  for (const entry of entries) {
    if (!entry || typeof entry !== "object") continue;
    if (typeof entry.flag_name === "string") {
      byFlag.set(entry.flag_name, entry);
    }
    if (Array.isArray(entry.aliases)) {
      for (const alias of entry.aliases) {
        if (typeof alias === "string") byFlag.set(alias, entry);
      }
    }
    if (typeof entry.study_path === "string" && STUDY_PATH_RE.test(entry.study_path)) {
      const studyFull = path.join(root, entry.study_path);
      if (!existsSync(studyFull)) {
        errors.push(`study ${entry.study_id} (${entry.flag_name}): missing study file ${entry.study_path}`);
      } else {
        const md = readFileSync(studyFull, "utf8");
        errors.push(...validateStudyDocument(md, entry.study_path));
      }
    }
  }

  const { flags, defaultExpViolations, defaultOnEnvViolations } = scanExperimentalFlags(root, {
    envPrefix,
    scanRoots,
    followSymlinks,
  });

  for (const v of defaultExpViolations) {
    errors.push(`${v.file}: Cargo default features must not enable experimental feature ${JSON.stringify(v.feature)}`);
  }

  for (const v of defaultOnEnvViolations) {
    const entry = byFlag.get(v.flag);
    if (entry && (entry.status === "active" || entry.status === "iterate" || entry.status === "proposed")) {
      errors.push(
        `${v.file}: experimental env flag ${JSON.stringify(v.flag)} for ${entry.status} study ${entry.study_id} must default to off (${v.reason})`,
      );
    }
  }

  const seenMissing = new Set();
  for (const found of flags) {
    const entry = byFlag.get(found.flag);
    if (!entry) {
      const expectedStudy = expectedStudyPathForFlag(found.flag);
      const key = `${found.file}:${found.flag}`;
      if (!seenMissing.has(key)) {
        seenMissing.add(key);
        errors.push(
          `${found.file}: unregistered experimental ${found.kind} ${JSON.stringify(found.flag)} — register it in ${LEDGER_REL} and create ${expectedStudy}`,
        );
      }
      continue;
    }
    if (entry.status === "adopt" || entry.status === "drop") {
      errors.push(
        `${found.file}: dangling experimental ${found.kind} ${JSON.stringify(found.flag)} for ${entry.status} study ${entry.study_id} (${entry.study_path}) — remove flag from code`,
      );
    }
  }

  return { errors, entries: entries.length, scannedFlags: flags.length };
}

function main() {
  const result = checkResearchLedger(DEFAULT_ROOT);
  if (result.errors.length > 0) {
    for (const err of result.errors) {
      process.stderr.write(`check-research-ledger: ${err}\n`);
    }
    process.exit(1);
  }
  process.stdout.write(
    `check-research-ledger: ok (${REPO_NAME}: ${result.entries} registered studies, ${result.scannedFlags} experimental flag references checked)\n`,
  );
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main();
}
