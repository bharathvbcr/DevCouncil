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
 *   5. No `proposed`, `active`, or `iterate` DEVMAP_EXP_* env flag defaults to
 *      enabled in Rust or Go sources.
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
const DEFAULT_OFF_STATUSES = new Set(["proposed", "active", "iterate"]);
const OFF_VARIANT_RE = /^(?:Off|Disabled|None|Inactive|False)$/i;
const TRUTHY_FLAG_LITERAL_RE = /^(?:1|true|yes|on|enabled|hybrid|full|callgraph|call_graph|call-graph|alias|alias_filtered|alias-filtered)$/i;
const FALSY_FLAG_LITERAL_RE = /^(?:0|false|no|off|disabled)$/i;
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
 * Strip line and block comments from Rust or Go source while preserving string
 * literals and newlines so downstream pattern checks ignore comments.
 * @param {string} src
 * @param {"rust" | "go"} lang
 * @returns {string}
 */
function stripComments(src, lang) {
  let out = "";
  let i = 0;
  const n = src.length;
  while (i < n) {
    const ch = src[i];
    const next = i + 1 < n ? src[i + 1] : "";
    if (ch === "/" && next === "/") {
      i += 2;
      while (i < n && src[i] !== "\n") i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      i += 2;
      let depth = 1;
      while (i < n && depth > 0) {
        if (src[i] === "\n") out += "\n";
        if (lang === "rust" && src[i] === "/" && src[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (src[i] === "*" && src[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          i += 1;
        }
      }
      continue;
    }
    if (ch === '"') {
      out += ch;
      i += 1;
      while (i < n) {
        const c = src[i];
        out += c;
        i += 1;
        if (c === "\\" && i < n) {
          out += src[i];
          i += 1;
        } else if (c === '"') {
          break;
        }
      }
      continue;
    }
    if (lang === "go" && ch === "`") {
      out += ch;
      i += 1;
      while (i < n) {
        const c = src[i];
        out += c;
        i += 1;
        if (c === "`") break;
      }
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

/**
 * Remove `#[cfg(test)] mod ... { ... }` blocks from Rust source text.
 * @param {string} src
 * @returns {string}
 */
function stripRustCfgTestBlocks(src) {
  const cfgRe = /#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{/g;
  let out = "";
  let cursor = 0;
  for (const m of src.matchAll(cfgRe)) {
    const start = m.index ?? 0;
    if (start < cursor) continue;
    out += src.slice(cursor, start);
    let idx = start + m[0].length;
    let depth = 1;
    while (idx < src.length && depth > 0) {
      if (src[idx] === "{") depth += 1;
      else if (src[idx] === "}") depth -= 1;
      idx += 1;
    }
    cursor = idx;
  }
  out += src.slice(cursor);
  return out;
}

/**
 * Extract the balanced `{ ... }` body starting at `openBraceIdx`.
 * @param {string} src
 * @param {number} openBraceIdx
 * @returns {string | null}
 */
function extractBraceBody(src, openBraceIdx) {
  if (src[openBraceIdx] !== "{") return null;
  let depth = 1;
  let i = openBraceIdx + 1;
  while (i < src.length && depth > 0) {
    if (src[i] === "{") depth += 1;
    else if (src[i] === "}") depth -= 1;
    i += 1;
  }
  if (depth !== 0) return null;
  return src.slice(openBraceIdx + 1, i - 1);
}

/**
 * Detect default-on experimental environment variable patterns in a Rust or Go
 * source file.
 * @param {string} sourceText
 * @param {string} langOrFile - `"rust"`, `"go"`, or a relative file path ending in `.rs`/`.go`
 * @param {string} [envPrefix]
 * @returns {Array<{ flag: string, file: string, reason: string }>}
 */
export function detectDefaultOnEnvFlags(sourceText, langOrFile, envPrefix = ENV_PREFIX) {
  const lang =
    langOrFile === "rust" || langOrFile.endsWith(".rs")
      ? "rust"
      : langOrFile === "go" || langOrFile.endsWith(".go")
        ? "go"
        : null;
  if (!lang) return [];

  const escapedPrefix = envPrefix.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const envRe = new RegExp(`\\b(${escapedPrefix}[A-Z0-9_]+)\\b`, "g");
  let code = stripComments(sourceText, lang);
  if (lang === "rust") {
    code = stripRustCfgTestBlocks(code);
  }
  if (!envRe.test(code)) return [];

  /** @type {Map<string, string>} */
  const constToFlag = new Map();
  if (lang === "rust") {
    const rustConstRe = new RegExp(
      `(?:pub(?:\\([^)]*\\))?\\s+)?(?:const|static)\\s+([A-Z_][A-Z0-9_]*)\\s*(?::[^=]+)?=\\s*"(${escapedPrefix}[A-Z0-9_]+)"`,
      "g",
    );
    for (const m of code.matchAll(rustConstRe)) {
      constToFlag.set(m[1], m[2]);
    }
  } else {
    const goConstRe = new RegExp(
      `(?:const|var)\\s+([A-Za-z_][A-Za-z0-9_]*)\\s*(?:string\\s*)?=\\s*["\`](${escapedPrefix}[A-Z0-9_]+)["\`]`,
      "g",
    );
    for (const m of code.matchAll(goConstRe)) {
      constToFlag.set(m[1], m[2]);
    }
  }

  /**
   * Resolve a literal or bound constant identifier to its DEVMAP_EXP_* flag name.
   * @param {string} rawArg
   * @returns {string | null}
   */
  const resolveFlag = (rawArg) => {
    const arg = rawArg.trim();
    const lit = new RegExp(`^["\`](${escapedPrefix}[A-Z0-9_]+)["\`]$`).exec(arg);
    if (lit) return lit[1];
    if (constToFlag.has(arg)) return constToFlag.get(arg) ?? null;
    return null;
  };

  /** @type {Array<{ flag: string, file: string, reason: string }>} */
  const violations = [];
  const seen = new Set();
  const pushViolation = (flag, reason) => {
    const key = `${flag}::${reason}`;
    if (!seen.has(key)) {
      seen.add(key);
      violations.push({ flag, file: langOrFile, reason });
    }
  };

  if (lang === "rust") {
    /** @type {Set<string>} */
    const readerFlags = new Set();
    const envVarRe = /(?:std::)?env::(?:var|var_os)\s*\(\s*([^)]+)\s*\)/g;
    for (const m of code.matchAll(envVarRe)) {
      const flag = resolveFlag(m[1]);
      if (!flag) continue;
      readerFlags.add(flag);
      const start = m.index ?? 0;
      const after = code.slice(start, Math.min(code.length, start + 600));
      const stmtEnd = after.indexOf(";");
      const stmt = stmtEnd >= 0 ? after.slice(0, stmtEnd) : after;

      if (
        /\.(?:unwrap_or|map_or)\s*\(\s*true\b/.test(stmt) ||
        /\.(?:unwrap_or_else|map_or_else)\s*\(\s*\|[^|]*\|\s*(?:\{\s*)?true\b/.test(stmt)
      ) {
        pushViolation(flag, "Rust env::var fallback defaults to true");
      }
      const truthyFallback = /\.(?:unwrap_or|unwrap_or_else|map_or)\s*\([^)]*"([^"]+)"/.exec(stmt);
      if (truthyFallback && TRUTHY_FLAG_LITERAL_RE.test(truthyFallback[1])) {
        pushViolation(flag, `Rust env::var fallback defaults to truthy literal ${JSON.stringify(truthyFallback[1])}`);
      }
      const enumFallback = /\.(?:unwrap_or|unwrap_or_else|map_or)\s*\(\s*(?:\|[^|]*\|\s*)?([A-Za-z_][A-Za-z0-9_]*)::([A-Z][A-Za-z0-9_]*)\b(?!\s*\()/.exec(stmt);
      if (enumFallback && !OFF_VARIANT_RE.test(enumFallback[2])) {
        pushViolation(flag, `Rust env::var fallback defaults to enabled variant ${enumFallback[1]}::${enumFallback[2]}`);
      }
      const optOutCmp = /!=\s*Ok\(\s*"([^"]+)"\s*\)/.exec(stmt);
      if (optOutCmp && FALSY_FLAG_LITERAL_RE.test(optOutCmp[1])) {
        pushViolation(flag, `Rust env::var opt-out comparison (!= Ok(${JSON.stringify(optOutCmp[1])})) defaults to enabled`);
      }
      const prefixWindow = code.slice(Math.max(0, start - 32), Math.min(code.length, start + 300));
      if (/!\s*matches!\s*\(/.test(prefixWindow) && /Ok\(\s*"(?:0|false|no|off)"/.test(prefixWindow)) {
        pushViolation(flag, "Rust negated matches! opt-out check defaults to enabled");
      }
      const matchPrefix = code.slice(Math.max(0, start - 16), start);
      if (/\bmatch\s+$/.test(matchPrefix)) {
        const braceIdx = code.indexOf("{", start + m[0].length);
        const body = braceIdx >= 0 ? extractBraceBody(code, braceIdx) : null;
        if (body) {
          const errTrue = /\b(?:Err\([^)]*\)|None)\s*=>\s*(?:\{\s*)?true\b/.exec(body);
          if (errTrue) {
            pushViolation(flag, "Rust match on env::var defaults to true on Err/None");
          }
          const errEnum = /\b(?:Err\([^)]*\)|None)\s*=>\s*(?:\{\s*)?([A-Za-z_][A-Za-z0-9_]*)::([A-Z][A-Za-z0-9_]*)\b(?!\s*\()/.exec(body);
          if (errEnum && !OFF_VARIANT_RE.test(errEnum[2])) {
            pushViolation(flag, `Rust match on env::var defaults to enabled variant ${errEnum[1]}::${errEnum[2]}`);
          }
        }
      }
    }

    const associatedFlags = readerFlags.size > 0 ? [...readerFlags] : [...new Set(constToFlag.values())];
    if (associatedFlags.length > 0) {
      // Check Rust enums with an Off/Disabled variant whose #[default] or impl Default points elsewhere.
      /** @type {Set<string>} */
      const modeEnums = new Set();
      const enumRe = /\benum\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{/g;
      for (const m of code.matchAll(enumRe)) {
        const enumName = m[1];
        const braceIdx = (m.index ?? 0) + m[0].length - 1;
        const body = extractBraceBody(code, braceIdx);
        if (!body) continue;
        if (!/\b(?:Off|Disabled|None|Inactive)\b/.test(body)) continue;
        modeEnums.add(enumName);
        const defMatch = /#\[default\]\s*(?:#\[[^\]]*\]\s*)*([A-Za-z_][A-Za-z0-9_]*)/.exec(body);
        if (defMatch && !OFF_VARIANT_RE.test(defMatch[1])) {
          for (const flag of associatedFlags) {
            pushViolation(flag, `Rust enum ${enumName} sets #[default] on enabled variant ${defMatch[1]}`);
          }
        }
      }

      if (modeEnums.size > 0) {
        const implDefRe = /\bimpl\s+Default\s+for\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{/g;
        for (const m of code.matchAll(implDefRe)) {
          const enumName = m[1];
          if (!modeEnums.has(enumName)) continue;
          const braceIdx = (m.index ?? 0) + m[0].length - 1;
          const body = extractBraceBody(code, braceIdx);
          if (!body) continue;
          const retVar = new RegExp(`\\b(?:Self|${enumName})::([A-Za-z_][A-Za-z0-9_]*)`).exec(body);
          if (retVar && !OFF_VARIANT_RE.test(retVar[1])) {
            for (const flag of associatedFlags) {
              pushViolation(flag, `Rust impl Default for ${enumName} returns enabled variant ${retVar[1]}`);
            }
          }
        }
      }

      if (readerFlags.size > 0) {
        const emptyCheckRe = /\bif\s+[A-Za-z0-9_.]+\.is_empty\(\)\s*\{([^}]*)\}/g;
        for (const m of code.matchAll(emptyCheckRe)) {
          const body = m[1];
          if (/\breturn\s+true\b/.test(body)) {
            for (const flag of readerFlags) {
              pushViolation(flag, "Rust empty env parser branch returns true");
            }
          }
          const enumRet = /\breturn\s+([A-Za-z_][A-Za-z0-9_]*)::([A-Z][A-Za-z0-9_]*)\b(?!\s*\()/.exec(body);
          if (enumRet && modeEnums.has(enumRet[1]) && !OFF_VARIANT_RE.test(enumRet[2])) {
            for (const flag of readerFlags) {
              pushViolation(flag, `Rust empty env parser branch returns enabled variant ${enumRet[1]}::${enumRet[2]}`);
            }
          }
        }
      }
    }
  } else {
    // Go: os.Getenv(...) direct opt-out checks or empty-string default-on fallbacks.
    const getenvRe = /\bos\.Getenv\s*\(\s*([^)]+)\s*\)/g;
    for (const m of code.matchAll(getenvRe)) {
      const flag = resolveFlag(m[1]);
      if (!flag) continue;
      const start = m.index ?? 0;
      const lineStart = code.lastIndexOf("\n", start) + 1;
      const lineEndIdx = code.indexOf("\n", start);
      const line = code.slice(lineStart, lineEndIdx >= 0 ? lineEndIdx : code.length);
      const directOptOut = /!=\s*["`]([^"`]+)["`]/.exec(line);
      if (directOptOut && FALSY_FLAG_LITERAL_RE.test(directOptOut[1])) {
        pushViolation(flag, `Go os.Getenv opt-out check (!= ${JSON.stringify(directOptOut[1])}) defaults to enabled`);
      }

      const assignMatch = /([A-Za-z_][A-Za-z0-9_]*)\s*:?=\s*(?:strings\.\w+\s*\(\s*)*os\.Getenv\s*\(/.exec(line);
      if (assignMatch) {
        const varName = assignMatch[1];
        const after = code.slice(lineEndIdx >= 0 ? lineEndIdx : start + m[0].length, Math.min(code.length, start + 500));
        const emptyBranchRe = new RegExp(`\\bif\\s+${varName}\\s*==\\s*""\\s*\\{([^}]*)\\}`);
        const emptyBranch = emptyBranchRe.exec(after);
        if (emptyBranch) {
          const body = emptyBranch[1];
          if (/\breturn\s+true\b/.test(body)) {
            pushViolation(flag, `Go empty env branch for ${varName} returns true`);
          }
          const truthyAssign = new RegExp(`\\b${varName}\\s*=\\s*["\`]([^"\`]+)["\`]`).exec(body);
          if (truthyAssign && TRUTHY_FLAG_LITERAL_RE.test(truthyAssign[1])) {
            pushViolation(flag, `Go empty env branch defaults ${varName} to ${JSON.stringify(truthyAssign[1])}`);
          }
          const retLit = /\breturn\s+["`]([^"`]+)["`]/.exec(body);
          if (retLit && TRUTHY_FLAG_LITERAL_RE.test(retLit[1])) {
            pushViolation(flag, `Go empty env branch returns truthy value ${JSON.stringify(retLit[1])}`);
          }
        }
        const varOptOutRe = new RegExp(`\\b${varName}\\s*!=\\s*["\`]([^"\`]+)["\`]`);
        const varOptOut = varOptOutRe.exec(after);
        if (varOptOut && FALSY_FLAG_LITERAL_RE.test(varOptOut[1])) {
          const beforeOptOut = after.slice(0, varOptOut.index ?? 0);
          if (!new RegExp(`\\b${varName}\\s*!=\\s*""`).test(beforeOptOut) && !new RegExp(`\\b${varName}\\s*==\\s*""\\s*\\{\\s*return\\s+false`).test(beforeOptOut)) {
            pushViolation(flag, `Go env check (${varName} != ${JSON.stringify(varOptOut[1])}) defaults to enabled when unset`);
          }
        }
      }
    }

    // Go: os.LookupEnv(...) returning enabled when !ok.
    const lookupRe = /([A-Za-z_][A-Za-z0-9_]*)\s*,\s*([A-Za-z_][A-Za-z0-9_]*)\s*:?=\s*os\.LookupEnv\s*\(\s*([^)]+)\s*\)/g;
    for (const m of code.matchAll(lookupRe)) {
      const valVar = m[1];
      const okVar = m[2];
      const flag = resolveFlag(m[3]);
      if (!flag) continue;
      const start = (m.index ?? 0) + m[0].length;
      const after = code.slice(start, Math.min(code.length, start + 500));
      const notOkRe = new RegExp(`\\bif\\s+!${okVar}(?:\\s*\\|\\|\\s*[^\\{]+)?\\s*\\{([^}]*)\\}`);
      const notOk = notOkRe.exec(after);
      if (notOk) {
        const body = notOk[1];
        if (/\breturn\s+true\b/.test(body)) {
          pushViolation(flag, `Go os.LookupEnv defaults to true when !${okVar}`);
        }
        const assignTruthy = new RegExp(`\\b${valVar}\\s*=\\s*["\`]([^"\`]+)["\`]`).exec(body);
        if (assignTruthy && TRUTHY_FLAG_LITERAL_RE.test(assignTruthy[1])) {
          pushViolation(flag, `Go os.LookupEnv defaults ${valVar} to ${JSON.stringify(assignTruthy[1])} when !${okVar}`);
        }
        const retLit = /\breturn\s+["`]([^"`]+)["`]/.exec(body);
        if (retLit && TRUTHY_FLAG_LITERAL_RE.test(retLit[1])) {
          pushViolation(flag, `Go os.LookupEnv defaults to ${JSON.stringify(retLit[1])} when !${okVar}`);
        }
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
    if (entry && DEFAULT_OFF_STATUSES.has(entry.status)) {
      errors.push(
        `${v.file}: experimental env flag ${JSON.stringify(v.flag)} for ${entry.status} study ${entry.study_id} (${entry.study_path}) must default to off (${v.reason})`,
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
