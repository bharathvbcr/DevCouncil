#!/usr/bin/env node
/**
 * Lint the GitHub Actions workflow files with actionlint.
 *
 * `release.yml` runs only on a version tag, so a syntax error there stays
 * invisible until a release is cut. actionlint is a separate binary rather
 * than an npm dependency. A missing binary exits 2 (checker could not run)
 * and is reported differently from workflows that were checked and found
 * faulty, which exits 1.
 *
 * Exit codes: 0 workflows are clean · 1 actionlint or a supply-chain
 * rule found problems · 2 the check could not run
 */
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const WORKFLOW_DIR = path.join(REPO_ROOT, ".github", "workflows");

export const INSTALL_HINT =
  "actionlint is not installed. Install it with `brew install actionlint`, or see " +
  "https://github.com/rhysd/actionlint/blob/main/docs/install.md";

/**
 * @param {string} dir
 * @returns {string[]}
 */
export function workflowFiles(dir) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir)
    .filter((name) => name.endsWith(".yml") || name.endsWith(".yaml"))
    .sort();
}

/**
 * True when `yaml` declares a workflow-level `permissions:` map (before `jobs:`).
 * Job-only permissions leave the rest of the file on GitHub's default token.
 *
 * @param {string} yaml
 */
export function hasWorkflowLevelPermissions(yaml) {
  const jobsAt = yaml.search(/^jobs\s*:/m);
  const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
  return /^permissions\s*:/m.test(head);
}

/**
 * @param {string} dir
 * @returns {string[]}
 */
export function workflowsMissingPermissions(dir) {
  return workflowFiles(dir).filter((name) => {
    const text = readFileSync(path.join(dir, name), "utf8");
    return !hasWorkflowLevelPermissions(text);
  });
}

/**
 * @param {{ status: number | null, error?: Error }} result
 * @returns {{ code: number, message: string | null }}
 */
export function interpret(result) {
  if (result.error && /** @type {NodeJS.ErrnoException} */ (result.error).code === "ENOENT") {
    return { code: 2, message: INSTALL_HINT };
  }
  if (result.error) return { code: 2, message: `actionlint could not run: ${result.error.message}` };
  if (result.status === 0) return { code: 0, message: null };
  if (result.status === 1) return { code: 1, message: "actionlint reported problems" };
  return { code: 2, message: `actionlint exited with ${result.status}` };
}

/**
 * Workspace members as `{ dir, name, manifest }`, read from rust/Cargo.toml's
 * `members` and each member's own manifest text.
 *
 * @param {string} rustDir
 * @returns {{ dir: string, name: string, manifest: string }[]}
 */
export function workspaceMembers(rustDir) {
  const root = readFileSync(path.join(rustDir, "Cargo.toml"), "utf8");
  const list = /^members\s*=\s*\[([^\]]*)\]/m.exec(root)?.[1] ?? "";
  const dirs = [...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
  return dirs.map((dir) => {
    const manifest = readFileSync(path.join(rustDir, dir, "Cargo.toml"), "utf8");
    const name = /^name\s*=\s*"([^"]+)"/m.exec(manifest)?.[1];
    if (!name) throw new Error(`no package name in ${dir}/Cargo.toml`);
    return { dir, name, manifest };
  });
}

/**
 * The `[features]` table of a manifest: feature name to the entries it turns on.
 *
 * @param {string} manifest
 * @returns {Map<string, string[]>}
 */
export function cargoFeatures(manifest) {
  const features = new Map();
  const lines = manifest.split(/\r?\n/).map((line) => line.replace(/^\s*#.*$|\s#.*$/, ""));
  const start = lines.findIndex((line) => /^\s*\[features\]\s*$/.test(line));
  if (start < 0) return features;
  const next = lines.findIndex((line, i) => i > start && /^\s*\[/.test(line));
  const table = lines.slice(start + 1, next < 0 ? undefined : next).join("\n");
  for (const m of table.matchAll(/^\s*"?([A-Za-z0-9_-]+)"?\s*=\s*\[([^\]]*)\]/gm)) {
    features.set(m[1], [...m[2].matchAll(/"([^"]+)"/g)].map((entry) => entry[1]));
  }
  return features;
}

/**
 * Features that compile.yml does not build and need not, each with the reason.
 * One that gains no entry here has to be named in compile.yml as `crate+feature`.
 */
const FEATURES_BUILT_ELSEWHERE = new Map([
  // Both shapes are compiled on every pull request that touches Rust: a crate's
  // own dev-dependencies turn the feature on for --all-targets, and every
  // `cargo build -p devmap-cli --bin devmap` builds the library with it off.
  ["dc-proc+test-hooks", "on through dev-dependencies, off in the devmap binary build"],
  ["devmap-store+test-hooks", "on through dev-dependencies, off in the devmap binary build"],
]);

/**
 * The words of every `CRATE_CONFIGS:` env block that a `cargo check
 * --no-default-features --all-targets` loop in the same workflow reads. A list
 * that no such loop reads counts for nothing.
 *
 * @param {string} yaml
 * @returns {Set<string>}
 */
export function featureOffConfigs(yaml) {
  const code = yaml.split(/\r?\n/).filter((line) => !/^\s*#/.test(line));
  const text = code.join("\n");
  const checked =
    /^\s*for \w+ in \$CRATE_CONFIGS;\s*do\b/m.test(text) &&
    code.some((line) => /\bcargo check\b/.test(line) && /\s--no-default-features\b/.test(line) && /\s--all-targets\b/.test(line));
  const configs = new Set();
  if (!checked) return configs;
  for (let i = 0; i < code.length; i++) {
    const key = /^(\s*)CRATE_CONFIGS\s*:\s*(.*)$/.exec(code[i]);
    if (!key) continue;
    const words = [key[2].replace(/^[>|][+-]?$/, "")];
    while (i + 1 < code.length && code[i + 1].search(/\S/) > key[1].length) words.push(code[++i]);
    for (const word of words.join(" ").split(/\s+/)) if (word) configs.add(word);
  }
  return configs;
}

/**
 * Crates and features that the feature-off jobs leave out. compile.yml checks
 * every workspace member with its default features off, plus every feature that
 * default does not turn on; rust.yml also tests the members whose default
 * features are not empty, the ones that have a second shape to test. A crate
 * added to the workspace is a failure here until both lists name it.
 *
 * @param {{ name: string, manifest: string }[]} members
 * @param {{ compile: string, rust: string }} workflows
 * @returns {string[]}
 */
export function featureOffGaps(members, workflows) {
  const compile = featureOffConfigs(workflows.compile);
  const rust = featureOffConfigs(workflows.rust);
  const gaps = [];
  for (const { name, manifest } of members) {
    const features = cargoFeatures(manifest);
    const defaults = features.get("default") ?? [];
    if (!compile.has(name)) gaps.push(`compile.yml never compiles workspace member ${name} with --no-default-features; add it to CRATE_CONFIGS`);
    if (defaults.length > 0 && !rust.has(name)) {
      gaps.push(`rust.yml never tests ${name}, which has default features, with them off; add it to feature-off's CRATE_CONFIGS`);
    }
    const on = new Set(["default"]);
    for (const queue = [...defaults]; queue.length > 0; ) {
      const feature = /** @type {string} */ (queue.pop());
      if (on.has(feature)) continue;
      on.add(feature);
      queue.push(...(features.get(feature) ?? []));
    }
    for (const feature of features.keys()) {
      const config = `${name}+${feature}`;
      if (!on.has(feature) && !compile.has(config) && !FEATURES_BUILT_ELSEWHERE.has(config)) {
        gaps.push(`no pull request job compiles ${name} with its ${feature} feature; add ${config} to CRATE_CONFIGS in compile.yml`);
      }
    }
  }
  return gaps;
}

/** @param {string} glob @returns {RegExp} */
function pathGlob(glob) {
  const body = glob
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*\*/g, "\0")
    .replace(/\*/g, "[^/]*")
    .replace(/\0/g, ".*");
  return new RegExp(`^${body}$`);
}

/**
 * The `paths:` globs of a workflow's push and pull_request triggers. A
 * workflow with no `paths:` filter runs on every push, so it covers any path.
 *
 * @param {string} yaml
 * @returns {string[] | "all"}
 */
export function triggerPaths(yaml) {
  const head = yaml.slice(0, yaml.search(/^jobs\s*:/m) === -1 ? undefined : yaml.search(/^jobs\s*:/m));
  const globs = [];
  let inPaths = false;
  for (const line of head.split("\n")) {
    if (/^\s*paths\s*:/.test(line)) {
      inPaths = true;
      continue;
    }
    const item = /^\s*-\s*["']?([^"'#\s]+)["']?\s*(#.*)?$/.exec(line);
    if (inPaths && item) {
      globs.push(item[1]);
      continue;
    }
    if (!/^\s*(#.*)?$/.test(line)) inPaths = false;
  }
  return globs.length === 0 ? "all" : globs;
}

/**
 * Packages a workflow's cargo test commands name: `-p NAME`, a `for crate in`
 * list that feeds `-p "$crate"`, or `--workspace` less its `--exclude`s.
 *
 * @param {string} yaml
 * @param {string[]} allNames
 * @returns {Set<string>}
 */
export function testedPackages(yaml, allNames) {
  const text = yaml.replace(/\\\n/g, " ");
  const tested = new Set();
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    if (line.startsWith("#")) continue;
    const loop = /^for crate in (.*?);\s*do\b/.exec(line);
    if (loop) for (const name of loop[1].split(/\s+/).filter(Boolean)) tested.add(name);
    if (!/\bcargo test\b/.test(line) || /\s--(test|example|doc|lib|bin)\b/.test(line)) continue;
    for (const m of line.matchAll(/\s-p\s+([A-Za-z0-9_-]+)/g)) tested.add(m[1]);
    if (/\s--workspace\b/.test(line)) {
      const excluded = new Set([...line.matchAll(/\s--exclude\s+([A-Za-z0-9_-]+)/g)].map((m) => m[1]));
      for (const name of allNames) if (!excluded.has(name)) tested.add(name);
    }
  }
  return tested;
}

/**
 * Workspace members no workflow both triggers on and tests. A crate in the
 * rust/ workspace that no `cargo test` command names, or that is named only by
 * workflows whose `paths:` filter does not match its directory, is changed and
 * merged with no CI saying a word: the green check never looked at it. `tested`
 * is false when no workflow names it at all.
 *
 * @param {{ dir: string, name: string }[]} members
 * @param {Record<string, string>} workflows file name to yaml
 * @returns {{ name: string, tested: boolean }[]}
 */
export function membersOutOfScope(members, workflows) {
  const names = members.map((m) => m.name);
  const bad = [];
  for (const m of members) {
    const probe = `rust/${m.dir}/src/lib.rs`;
    let triggered = false;
    let tested = false;
    for (const yaml of Object.values(workflows)) {
      const paths = triggerPaths(yaml);
      const covers = paths === "all" || paths.some((g) => pathGlob(g).test(probe));
      const names_ = testedPackages(yaml, names);
      triggered ||= covers && names_.has(m.name);
      tested ||= names_.has(m.name);
    }
    if (!triggered) bad.push({ name: m.name, tested });
  }
  return bad;
}

/**
 * Workflows that name a Rust channel instead of reading rust-toolchain.toml.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function workflowsNamingAChannel(workflows) {
  return Object.entries(workflows)
    .filter(([, yaml]) => /^\s*(?:-\s*)?uses:\s*dtolnay\/rust-toolchain@/m.test(yaml))
    .map(([name]) => name)
    .sort();
}

/**
 * Workflows without a concurrency group.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function workflowsMissingConcurrency(workflows) {
  return Object.entries(workflows)
    .filter(([, yaml]) => !/^concurrency\s*:/m.test(yaml.slice(0, Math.max(0, yaml.search(/^jobs\s*:/m)))))
    .map(([name]) => name)
    .sort();
}

/**
 * Whether a workflow's push trigger fires on branches that can also have a pull
 * request: a push filter of `branches:` naming anything but main, or no
 * `branches:` or `tags:` filter at all. `tags:` alone and `branches: [main]`
 * never share a ref with a pull request's head branch.
 *
 * @param {string} head the workflow text before `jobs:`
 */
function pushRunsOnPullRequestBranches(head) {
  const lines = head.split("\n");
  const start = lines.findIndex((l) => /^ {2}push\s*:/.test(l));
  if (start < 0) return false;
  let end = lines.length;
  for (let i = start + 1; i < lines.length; i++) {
    if (/^\s{0,2}[^\s#]/.test(lines[i])) {
      end = i;
      break;
    }
  }
  const block = lines.slice(start + 1, end).filter((l) => !/^\s*#/.test(l));
  const branchesAt = block.findIndex((l) => /^ {4}branches\s*:/.test(l));
  if (branchesAt < 0) return !block.some((l) => /^ {4}tags\s*:/.test(l));
  const values = [];
  const inline = /^ {4}branches\s*:\s*\[(.*)\]/.exec(block[branchesAt]);
  if (inline) values.push(...inline[1].split(",").map((v) => v.trim().replace(/^["']|["']$/g, "")));
  for (const l of block.slice(branchesAt + 1)) {
    const item = /^\s+-\s*["']?([^"'#\s]+)["']?\s*(#.*)?$/.exec(l);
    if (!item) break;
    values.push(item[1]);
  }
  return values.some((v) => v !== "main");
}

/**
 * Workflows that run on both a push to a branch and a pull_request for it but
 * whose concurrency group differs between the two. `github.ref` is
 * `refs/heads/<branch>` for the push and `refs/pull/<n>/merge` for the pull
 * request, so a push to a branch with an open PR runs twice and neither run
 * cancels the other. The group must key on
 * `github.head_ref && format('refs/heads/{0}', github.head_ref) || github.ref`:
 * `refs/heads/<branch>` for both events, and still `refs/tags/<tag>` for a tag,
 * so a branch and a same-named tag never share a group (`github.ref_name` alone
 * would put them together and let a branch push cancel a release run).
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function workflowsWithSplitConcurrency(workflows) {
  const bad = [];
  for (const [name, yaml] of Object.entries(workflows)) {
    const jobsAt = yaml.search(/^jobs\s*:/m);
    const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
    if (!/^ {2}pull_request\s*:/m.test(head) || !pushRunsOnPullRequestBranches(head)) continue;
    const group = /^concurrency\s*:\s*\n(?:\s+#.*\n|\s+[a-z-]+\s*:.*\n)*?\s+group\s*:\s*(.*)$/m.exec(head)?.[1] ?? "";
    if (!/github\.head_ref\s*&&\s*format\(\s*'refs\/heads\/\{0\}'\s*,\s*github\.head_ref\s*\)\s*\|\|\s*github\.ref\s*\}\}/.test(group)) bad.push(name);
  }
  return bad.sort();
}

/**
 * Workflows that run a different shape per event (a Linux-only matrix, or the
 * selection without the full suite, on a pull request; the full matrix or suite
 * on main, train/** and dispatch; the same nightly) but whose concurrency group
 * does not say which: a pull_request run and a train push run of one branch
 * then share a group and the second cancels the first, losing the full run, and
 * a push to main cancels the nightly run. A workflow is shaped when its matrix
 * `os` is a fromJSON on `github.event_name == 'schedule'`, or when a job's
 * `env:` value tests it. The group must name 'nightly', 'full' and the
 * pull-request shape, 'linux' or 'selected'.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function gatedMatrixGroupsWithoutRunShape(workflows) {
  const bad = [];
  for (const [name, yaml] of Object.entries(workflows)) {
    const jobsAt = yaml.search(/^jobs\s*:/m);
    if (jobsAt < 0) continue;
    const jobs = yaml.slice(jobsAt);
    const gated =
      /^\s+os\s*:\s*\$\{\{\s*fromJSON\(.*github\.event_name\s*==\s*'schedule'/m.test(jobs) ||
      /^ {6}[A-Z][A-Z0-9_]*\s*:\s*\$\{\{.*github\.event_name\s*==\s*'schedule'/m.test(jobs);
    if (!gated) continue;
    const group = /^concurrency\s*:\s*\n(?:\s+#.*\n|\s+[a-z-]+\s*:.*\n)*?\s+group\s*:\s*(.*)$/m.exec(yaml.slice(0, jobsAt))?.[1] ?? "";
    const shaped = ["'nightly'", "'full'"].every((k) => group.includes(k)) && ["'linux'", "'selected'"].some((k) => group.includes(k));
    if (!shaped) bad.push(name);
  }
  return bad.sort();
}

/**
 * Jobs, as `file:job`, of workflows that run on pull_request whose runner is
 * macOS or Windows on every pull request: a literal runner, or a matrix whose
 * `os` is a literal list naming one. A job passes when its `if:` tests
 * `github.event_name == 'schedule'`, or when its matrix `os` is a
 * `fromJSON(...)` expression that does, which is how a pull request gets only
 * the Linux leg. Merely naming schedule (`!= 'schedule'`) is not gating.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function unconditionalNonLinuxJobsOnPullRequest(workflows) {
  const nonLinux = /macos|windows/i;
  const bad = [];
  for (const [name, yaml] of Object.entries(workflows)) {
    const jobsAt = yaml.search(/^jobs\s*:/m);
    if (jobsAt < 0 || !/^(?: {2}pull_request\s*:|on\s*:.*\bpull_request\b)/m.test(yaml.slice(0, jobsAt))) continue;
    const blocks = yaml.slice(jobsAt).split(/^ {2}(?=[A-Za-z0-9_-]+\s*:\s*$)/m).slice(1);
    for (const block of blocks) {
      const id = /^([A-Za-z0-9_-]+)/.exec(block)?.[1] ?? "?";
      const runsOn = /^ {4}runs-on\s*:\s*(.*)$/m.exec(block)?.[1] ?? "";
      const cond = /^ {4}if\s*:\s*(.*)$/m.exec(block)?.[1] ?? "";
      if (/github\.event_name\s*==\s*'schedule'/.test(cond)) continue;
      let exposed = nonLinux.test(runsOn);
      if (/matrix\.os/.test(runsOn)) {
        const os = /^\s+os\s*:\s*(.*)$/m.exec(block)?.[1] ?? "";
        exposed = /fromJSON\(/.test(os) ? nonLinux.test(os) && !/github\.event_name\s*==\s*'schedule'/.test(os) : nonLinux.test(os);
      }
      if (exposed) bad.push(`${name}:${id}`);
    }
  }
  return bad;
}

/**
 * Swatinem/rust-cache steps with no `save-if:`, as `file:line`, in workflows
 * that run on branch pushes. Without it every branch saves its own cache entry,
 * which nothing reads. Scheduled, dispatched and pull_request-only workflows
 * (fuzz, ignored-tests, mutants) are not examined.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function rustCacheStepsWithoutSaveIf(workflows) {
  const bad = [];
  for (const [name, yaml] of Object.entries(workflows)) {
    const jobsAt = yaml.search(/^jobs\s*:/m);
    if (!pushRunsOnPullRequestBranches(jobsAt === -1 ? yaml : yaml.slice(0, jobsAt))) continue;
    const lines = yaml.split("\n");
    for (let i = 0; i < lines.length; i++) {
      const step = /^(\s*)(?:-\s*)?uses\s*:\s*Swatinem\/rust-cache@/.exec(lines[i]);
      if (!step) continue;
      // The step ends at the next list item at or left of this one's own indent.
      const indent = lines[i].search(/\S/);
      let end = lines.length;
      for (let j = i + 1; j < lines.length; j++) {
        if (/^\s*-\s/.test(lines[j]) && lines[j].search(/\S/) <= indent) {
          end = j;
          break;
        }
      }
      const saves = lines.slice(i, end).some((l) => /^\s*save-if\s*:/.test(l));
      if (!saves) bad.push(`${name}:${i + 1}`);
    }
  }
  return bad;
}

/** @param {string} dir @returns {Record<string, string>} */
export function readWorkflows(dir) {
  return Object.fromEntries(workflowFiles(dir).map((n) => [n, readFileSync(path.join(dir, n), "utf8")]));
}

const LOCKED_VERBS = new Set(["build", "test", "check", "clippy"]);
const MAX_SCAN_CHARS = 2_000_000;

/**
 * Cargo `build`, `test`, `check`, and `clippy` commands that omit `--locked`.
 * The switch counts only as its own argument before a bare `--`. Comments,
 * `cargo fmt`, `cargo run`, and `cargo mutants` are out of this contract.
 * Backslash continuations are joined. A `run:` YAML prefix and one layer of
 * surrounding quotes are unwrapped so a workflow line and a shell line share
 * one scan.
 *
 * @param {string} text
 * @param {string} label
 * @returns {string[]}
 */
export function cargoStepsMissingLocked(text, label) {
  if (typeof text !== "string" || typeof label !== "string" || label.length === 0) {
    throw new TypeError("cargoStepsMissingLocked expects a string and a non-empty label");
  }
  if (text.length > MAX_SCAN_CHARS) {
    throw new RangeError(`cargo script exceeds ${MAX_SCAN_CHARS} characters`);
  }
  const joined = text.replace(/\\\r?\n/g, " ");
  const failures = [];
  const lines = joined.split("\n");
  for (let i = 0; i < lines.length; i++) {
    for (const argv of shellCommands(unwrapRun(lines[i]))) {
      const at = cargoIndex(argv);
      if (at < 0) continue;
      const verb = argv[at + 1];
      if (!LOCKED_VERBS.has(verb)) continue;
      const rest = argv.slice(at + 2);
      const separator = rest.indexOf("--");
      const args = separator === -1 ? rest : rest.slice(0, separator);
      if (!args.includes("--locked")) {
        failures.push(`${label}:${i + 1}: cargo ${verb} omits --locked`);
      }
    }
  }
  return failures;
}

/** @param {string} line */
function unwrapRun(line) {
  let script = line.replace(/\r$/, "").replace(/^\s*(?:-\s*)?run:\s*/, "").trim();
  if (script.length >= 2) {
    const quote = script[0];
    if ((quote === '"' || quote === "'") && script.endsWith(quote)) script = script.slice(1, -1);
  }
  return script;
}

/** @param {string[]} argv */
function cargoIndex(argv) {
  let index = 0;
  while (index < argv.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(argv[index])) index++;
  while (index < argv.length && (argv[index] === "command" || argv[index] === "exec")) index++;
  return argv[index] === "cargo" ? index : -1;
}

/**
 * Simple commands in one shell line, including commands nested in `$()`
 * and backticks. Quoted text is literal, except that double quotes still
 * expand substitutions.
 *
 * @param {string} script
 * @returns {string[][]}
 */
function shellCommands(script) {
  /** @type {{ op?: boolean, value: string, nested?: string[] }[]} */
  const tokens = [];
  const length = script.length;
  let index = 0;
  while (index < length) {
    const char = script[index];
    if (char === " " || char === "\t" || char === "\r") {
      index++;
      continue;
    }
    if (char === "#") break;
    if (char === "&" && script[index + 1] === "&") {
      tokens.push({ op: true, value: "&&" });
      index += 2;
      continue;
    }
    if (char === "|" && script[index + 1] === "|") {
      tokens.push({ op: true, value: "||" });
      index += 2;
      continue;
    }
    if (char === "|" || char === ";" || char === "&" || char === "(" || char === ")" || char === "{" || char === "}") {
      tokens.push({ op: true, value: char });
      index++;
      continue;
    }
    if (char === "`") {
      const end = script.indexOf("`", index + 1);
      if (end < 0) {
        tokens.push({ value: script.slice(index), nested: [script.slice(index + 1)] });
        break;
      }
      tokens.push({ value: script.slice(index, end + 1), nested: [script.slice(index + 1, end)] });
      index = end + 1;
      continue;
    }
    if (char === "$" && script[index + 1] === "(") {
      const end = matchingParen(script, index + 1);
      if (end < 0) {
        tokens.push({ value: script.slice(index), nested: [script.slice(index + 2)] });
        break;
      }
      tokens.push({ value: script.slice(index, end + 1), nested: [script.slice(index + 2, end)] });
      index = end + 1;
      continue;
    }
    if (char === "'" || char === '"') {
      const quoted = readQuoted(script, index);
      const nested = char === '"' ? substitutions(quoted.value) : [];
      tokens.push({ value: quoted.value, nested });
      index = quoted.next;
      continue;
    }
    let end = index;
    while (end < length) {
      const next = script[end];
      if (" \t\r#|&;(){}`'".includes(next)) break;
      if (next === "$" && script[end + 1] === "(") break;
      if (next === "\\") {
        end += end + 1 < length ? 2 : 1;
        continue;
      }
      end++;
    }
    tokens.push({ value: unescapeWord(script.slice(index, end)) });
    index = end;
  }

  /** @type {string[][]} */
  const commands = [];
  /** @type {string[]} */
  let current = [];
  const flush = () => {
    if (current.length > 0) commands.push(current);
    current = [];
  };
  for (const token of tokens) {
    if (token.op) {
      flush();
      continue;
    }
    for (const inner of token.nested ?? []) {
      for (const nested of shellCommands(inner)) commands.push(nested);
    }
    current.push(token.value);
  }
  flush();
  return commands;
}

/** @param {string} script @param {number} openAt */
function matchingParen(script, openAt) {
  let depth = 0;
  let index = openAt;
  while (index < script.length) {
    const char = script[index];
    if (char === "'" || char === '"') {
      index = readQuoted(script, index).next;
      continue;
    }
    if (char === "(") depth++;
    else if (char === ")") {
      depth--;
      if (depth === 0) return index;
    }
    index++;
  }
  return -1;
}

/** @param {string} script @param {number} start */
function readQuoted(script, start) {
  const quote = script[start];
  let value = "";
  let index = start + 1;
  while (index < script.length) {
    const char = script[index];
    if (quote === '"' && char === "\\") {
      value += script[index + 1] ?? "";
      index += 2;
      continue;
    }
    if (char === quote) return { value, next: index + 1 };
    value += char;
    index++;
  }
  return { value, next: script.length };
}

/** @param {string} value */
function substitutions(value) {
  /** @type {string[]} */
  const inners = [];
  let index = 0;
  while (index < value.length) {
    if (value[index] === "`") {
      const end = value.indexOf("`", index + 1);
      if (end < 0) {
        inners.push(value.slice(index + 1));
        break;
      }
      inners.push(value.slice(index + 1, end));
      index = end + 1;
      continue;
    }
    if (value[index] === "$" && value[index + 1] === "(") {
      const end = matchingParen(value, index + 1);
      if (end < 0) {
        inners.push(value.slice(index + 2));
        break;
      }
      inners.push(value.slice(index + 2, end));
      index = end + 1;
      continue;
    }
    index++;
  }
  return inners;
}

/** @param {string} word */
function unescapeWord(word) {
  let value = "";
  for (let index = 0; index < word.length; index++) {
    if (word[index] === "\\" && index + 1 < word.length) {
      value += word[index + 1];
      index++;
      continue;
    }
    value += word[index];
  }
  return value;
}

/**
 * The rustlabel golden test is `#[ignore]`d (it needs rust-analyzer and
 * rust-src), so only `ignored-tests.yml` holds
 * `rust/testdata/accuracy/rust.labels.json` equal to the labeller. That job
 * must install both components, run the one test by its exact name with
 * `--ignored`, and fail unless one test passed: a filter that matches nothing
 * exits 0. Comment lines do not count.
 *
 * @param {string} yaml
 * @param {string} label
 * @returns {string[]}
 */
export function rustlabelGoldenMissing(yaml, label) {
  if (typeof yaml !== "string" || typeof label !== "string" || label.length === 0) {
    throw new TypeError("rustlabelGoldenMissing expects a string and a non-empty label");
  }
  if (yaml.length > 2_000_000) {
    throw new RangeError("workflow is too large to scan");
  }
  const lines = yaml.split(/\r?\n/).filter((line) => !line.trimStart().startsWith("#"));
  const has = (/** @type {(line: string) => boolean} */ test) => lines.some(test);
  const failures = [];
  if (!has((l) => /rustup component add\b/.test(l) && l.includes("rust-analyzer") && l.includes("rust-src"))) {
    failures.push(`${label}: no step runs \`rustup component add rust-analyzer rust-src\` for the rustlabel golden test`);
  }
  if (
    !has(
      (l) =>
        /\bcargo test\b/.test(l) &&
        l.includes("-p devmap-rustlabel") &&
        l.includes("golden::the_fixture_labels_match_the_committed_file") &&
        l.includes("--exact") &&
        l.includes("--ignored"),
    )
  ) {
    failures.push(
      `${label}: no step runs golden::the_fixture_labels_match_the_committed_file with --exact --ignored`,
    );
  }
  if (!has((l) => l.includes("1 passed"))) {
    failures.push(`${label}: the rustlabel golden step does not require that exactly one test passed`);
  }
  return failures;
}

/**
 * The tslabel golden tests are `#[ignore]`d (they need node and the pinned
 * TypeScript compiler), so only `ignored-tests.yml` holds
 * `rust/testdata/accuracy/ts.labels.json` equal to the labeller. That job must
 * install the compiler from the shim's lockfile with `npm ci`, point
 * `TSLABEL_NODE_MODULES` at it, run the `golden::` tests with `--ignored`, and
 * fail unless both passed: a filter that matches nothing exits 0. Comment
 * lines do not count.
 *
 * @param {string} yaml
 * @param {string} label
 * @returns {string[]}
 */
export function tslabelGoldenMissing(yaml, label) {
  if (typeof yaml !== "string" || typeof label !== "string" || label.length === 0) {
    throw new TypeError("tslabelGoldenMissing expects a string and a non-empty label");
  }
  if (yaml.length > 2_000_000) {
    throw new RangeError("workflow is too large to scan");
  }
  const lines = yaml.split(/\r?\n/).filter((line) => !line.trimStart().startsWith("#"));
  const has = (/** @type {(line: string) => boolean} */ test) => lines.some(test);
  const failures = [];
  if (!has((l) => l.includes("rust/tools/tslabel/shim/package-lock.json")) || !has((l) => /\bnpm ci\b/.test(l))) {
    failures.push(`${label}: no step installs the tslabel compiler with \`npm ci\` from rust/tools/tslabel/shim/package-lock.json`);
  }
  if (!has((l) => l.includes("TSLABEL_NODE_MODULES="))) {
    failures.push(`${label}: no step sets TSLABEL_NODE_MODULES for the tslabel golden tests`);
  }
  if (
    !has(
      (l) =>
        /\bcargo test\b/.test(l) &&
        l.includes("-p devmap-tslabel") &&
        l.includes("golden::") &&
        l.includes("--ignored"),
    )
  ) {
    failures.push(`${label}: no step runs the devmap-tslabel golden:: tests with --ignored`);
  }
  if (!has((l) => l.includes("3 passed"))) {
    failures.push(`${label}: the tslabel golden step does not require that all three tests passed`);
  }
  return failures;
}

/**
 * `rust.yml` compiles `restriction.rs` only as `cfg(test)` inside devmap-cli.
 * A push or pull request that changes only that file must still start the
 * test job. An explicit `paths:` list that misses it does not. No `paths:`
 * key means the event runs for every file, which does cover it. A comment
 * that mentions the glob does not.
 *
 * @param {string} yaml
 * @param {string} label
 * @returns {string[]}
 */
export function testsupportPathsMissing(yaml, label) {
  if (typeof yaml !== "string" || typeof label !== "string" || label.length === 0) {
    throw new TypeError("testsupportPathsMissing expects a string and a non-empty label");
  }
  if (yaml.length > 2_000_000) {
    throw new RangeError("workflow is too large to scan");
  }
  const headEnd = yaml.search(/^jobs\s*:/m);
  const head = headEnd === -1 ? yaml : yaml.slice(0, headEnd);
  const probes = [
    "rust/testsupport/restriction.rs",
    "rust/testsupport/nested/odd 'quote' 名前.rs",
  ];
  // null: that event is not in the workflow. "all": the event has no paths
  // key, so it runs for every file. An array is an explicit paths list, and an
  // empty one matches nothing.
  /** @type {Record<string, string[] | "all" | null>} */
  const events = { push: null, pull_request: null };
  let hasWorkflowCall = false;
  let event = "";
  let inPaths = false;
  for (const line of head.split(/\r?\n/)) {
    const ev = /^  ([A-Za-z0-9_-]+)\s*:/.exec(line);
    if (ev) {
      event = ev[1];
      inPaths = false;
      if (event === "workflow_call") hasWorkflowCall = true;
      if (Object.prototype.hasOwnProperty.call(events, event) && events[event] === null) {
        events[event] = "all";
      }
      continue;
    }
    if (!Object.prototype.hasOwnProperty.call(events, event)) continue;
    if (/^    paths\s*:/.test(line)) {
      inPaths = true;
      events[event] = [];
      continue;
    }
    if (!inPaths || !Array.isArray(events[event])) continue;
    const item = /^      -\s*["']?([^"'#\s]+)["']?\s*(#.*)?$/.exec(line);
    if (item) {
      events[event].push(item[1]);
      continue;
    }
    if (/^\s*(#.*)?$/.test(line)) continue;
    inPaths = false;
  }
  const failures = [];
  for (const name of ["push", "pull_request"]) {
    const globs = events[name];
    if (globs === null) {
      if (name === "pull_request" && hasWorkflowCall) continue;
      failures.push(`${label}: ${name} is absent, so a testsupport-only ${name} does not run`);
      continue;
    }
    if (globs === "all") continue;
    const covers = probes.every((probe) => globs.some((glob) => pathGlob(glob).test(probe)));
    if (!covers) {
      failures.push(`${label}: ${name} paths do not match rust/testsupport/**`);
    }
  }
  return failures;
}

/** @param {string} repoRoot @returns {Record<string, string>} */
export function readCompositeActions(repoRoot) {
  const root = path.join(repoRoot, ".github", "actions");
  if (!existsSync(root)) return {};
  /** @type {Record<string, string>} */
  const out = {};
  for (const dir of readdirSync(root)) {
    const yml = path.join(root, dir, "action.yml");
    if (!existsSync(yml)) continue;
    out[path.posix.join(".github", "actions", dir, "action.yml")] = readFileSync(yml, "utf8");
  }
  return out;
}

/**
 * Bodies of `run:` steps. `defaults: run:` is not a step.
 * @param {string} yaml
 * @returns {string[]}
 */
export function runBodies(yaml) {
  const lines = yaml.split("\n");
  /** @type {string[]} */
  const bodies = [];
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (/^\s*#/.test(line)) continue;
    if (/^\s*defaults\s*:/.test(line)) continue;
    const m = /^(\s*)(?:-\s+)?run:\s*(.*?)\s*$/.exec(line);
    if (!m) continue;
    const indent = m[1].length;
    const rest = m[2].replace(/\s+#.*$/, "");
    if (rest === "|" || rest === "|-" || rest === "|+" || rest === ">" || rest === ">-" || rest === ">+") {
      /** @type {string[]} */
      const chunk = [];
      while (i + 1 < lines.length) {
        const next = lines[i + 1];
        if (next.trim() === "") {
          chunk.push("");
          i++;
          continue;
        }
        const nextIndent = /^ */.exec(next)?.[0].length ?? 0;
        if (nextIndent <= indent) break;
        chunk.push(next);
        i++;
      }
      bodies.push(chunk.join("\n"));
      continue;
    }
    bodies.push(rest.replace(/^['"]|['"]$/g, ""));
  }
  return bodies;
}

/**
 * @param {string} body
 * @returns {string[]}
 */
function actionExpressions(body) {
  /** @type {string[]} */
  const exprs = [];
  let from = 0;
  while (from < body.length) {
    const start = body.indexOf("${{", from);
    if (start === -1) break;
    let depth = 0;
    let end = -1;
    for (let k = start + 2; k < body.length; k++) {
      const ch = body[k];
      if (ch === "{") depth += 1;
      else if (ch === "}") {
        depth -= 1;
        if (depth === 0) {
          end = k + 1;
          break;
        }
      }
    }
    if (end === -1) {
      exprs.push(body.slice(start));
      break;
    }
    exprs.push(body.slice(start, end));
    from = end;
  }
  return exprs;
}

/**
 * Rewrites bracket property access with a literal key to dot access.
 * @param {string} expr
 */
function dotted(expr) {
  return expr.replace(/\[\s*(['"])([A-Za-z0-9_-]+)\1\s*\]/g, ".$2");
}

/**
 * @param {string} body
 * @returns {boolean}
 */
export function pipesCurlToShell(body) {
  const flat = body.replace(/\\\r?\n/g, " ");
  const shellName = String.raw`(?:(?:\/\S+)?\/)?(?:ba|z|da|k|a)?sh\b`;
  // Wrappers that still hand stdin to the shell: sudo [-flags], env [-flags], /usr/bin/env.
  const wrappers = String.raw`(?:(?:(?:\/\S+\/)?sudo|(?:\/\S+\/)?env)\b(?:\s+-\S+)*\s+)*`;
  const fetcher = String.raw`(?:curl|wget)\b`;
  const patterns = [
    // curl ... | [sudo -E] [/usr/bin/env] bash
    new RegExp(String.raw`\b${fetcher}[^|\n]*\|\s*${wrappers}${shellName}`, "i"),
    // bash <(curl ...), source <(curl ...), . <(curl ...)
    new RegExp(String.raw`(?:\b(?:source|eval)\b|(?:^|[\s;&|(])\.|\b${shellName})\s*(?:-\S+\s+)*<\(\s*${fetcher}`, "im"),
    // bash -c "$(curl ...)", eval "$(curl ...)", eval `curl ...`
    new RegExp(
      String.raw`(?:\beval\b|\b${shellName}\s+(?:-\S+\s+)*-[A-Za-z]*c\b)[^\n;|]*?(?:\$\(|\`)\s*${fetcher}`,
      "i",
    ),
  ];
  return patterns.some((pattern) => pattern.test(flat));
}

/** @param {string} yaml @returns {string[]} uses values that are not local and not a 40-hex pin */
export function unpinnedUses(yaml) {
  /** @type {string[]} */
  const bad = [];
  for (const line of yaml.split("\n")) {
    if (line.trim().startsWith("#")) continue;
    const m = /(?:^|\s)uses:\s*['"]?([^'"\s#]+)/.exec(line);
    if (!m) continue;
    const uses = m[1];
    if (uses.startsWith("./")) continue;
    const at = uses.lastIndexOf("@");
    const ref = at === -1 ? "" : uses.slice(at + 1);
    if (!/^[0-9a-f]{40}$/.test(ref)) bad.push(uses);
  }
  return bad;
}

/**
 * @param {string} yaml
 * @returns {boolean}
 */
export function triggersPullRequest(yaml) {
  const jobsAt = yaml.search(/^jobs\s*:/m);
  const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
  let inOn = false;
  for (const line of head.split("\n")) {
    if (/^\s*#/.test(line)) continue;
    const top = /^(on|permissions|env|concurrency|name|jobs|defaults)\s*:/.exec(line);
    if (top) {
      inOn = top[1] === "on";
      const inline = /^on\s*:\s*\[(.*)\]/.exec(line);
      if (inline && inline[1].split(",").some((part) => part.trim() === "pull_request")) return true;
      continue;
    }
    if (!inOn) continue;
    if (/^\s*-\s*pull_request\s*(?:#.*)?$/.test(line)) return true;
    if (/^\s*pull_request\s*:/.test(line)) return true;
  }
  return false;
}

/**
 * @param {string} section
 * @param {number} keyIndent
 * @returns {{ found: boolean, writeAll: boolean, readAll: boolean, contents: string | null, idToken: string | null }}
 */
function permissionsAt(section, keyIndent) {
  const absent = { found: false, writeAll: false, readAll: false, contents: null, idToken: null };
  const re = new RegExp(`^${" ".repeat(keyIndent)}permissions\\s*:(.*)$`, "m");
  const m = re.exec(section);
  if (!m) return absent;
  const rest = m[1].trim().replace(/\s+#.*$/, "");
  /** @type {string[]} */
  const lines = [];
  if (!rest) {
    const after = section.slice(m.index + m[0].length + 1);
    for (const line of after.split("\n")) {
      if (line.trim() === "") {
        lines.push(line);
        continue;
      }
      const ind = /^ */.exec(line)?.[0].length ?? 0;
      if (ind <= keyIndent) break;
      lines.push(line);
    }
  }
  const text = rest || lines.join("\n");
  const block = { found: true, writeAll: false, readAll: false, contents: null, idToken: null };
  const one = text.trim().replace(/^(['"])(.*)\1$/, "$2");
  if (one === "write-all") {
    block.writeAll = true;
    return block;
  }
  if (one === "read-all") {
    block.readAll = true;
    return block;
  }
  if (one === "{}" || one === "") return block;
  // A flow mapping, { contents: write, id-token: write }, is one line per entry.
  const entries = /^\{.*\}$/s.test(one) ? one.slice(1, -1).split(",") : text.split("\n");
  for (const line of entries) {
    const contents = /^\s*['"]?contents['"]?\s*:\s*['"]?([A-Za-z-]+)['"]?/.exec(line);
    if (contents) block.contents = contents[1];
    const idToken = /^\s*['"]?id-token['"]?\s*:\s*['"]?([A-Za-z-]+)['"]?/.exec(line);
    if (idToken) block.idToken = idToken[1];
  }
  return block;
}

/**
 * @param {{ found: boolean, writeAll: boolean, readAll: boolean, contents: string | null, idToken: string | null }} block
 * @returns {{ contents: string, idToken: string }}
 */
function realizedPermissions(block) {
  if (block.writeAll) return { contents: "write", idToken: "write" };
  if (block.readAll) return { contents: "read", idToken: "read" };
  return { contents: block.contents ?? "none", idToken: block.idToken ?? "none" };
}

/**
 * @param {string} yaml
 * @returns {{ id: string, body: string, condition: string, permissions: { found: boolean, writeAll: boolean, readAll: boolean, contents: string | null, idToken: string | null } }[]}
 */
function jobsOf(yaml) {
  const start = yaml.search(/^jobs\s*:/m);
  if (start === -1) return [];
  const lines = yaml.slice(start).split("\n");
  /** @type {{ id: string, lines: string[] }[]} */
  const jobs = [];
  /** @type {{ id: string, lines: string[] } | null} */
  let current = null;
  for (let i = 1; i < lines.length; i++) {
    const job = /^  ([A-Za-z0-9_-]+):\s*(?:#.*)?$/.exec(lines[i]);
    if (job) {
      if (current) jobs.push(current);
      current = { id: job[1], lines: [] };
      continue;
    }
    if (current) current.lines.push(lines[i]);
  }
  if (current) jobs.push(current);
  return jobs.map((job) => {
    const body = job.lines.join("\n");
    let condition = "";
    const linesOfJob = job.lines;
    for (let i = 0; i < linesOfJob.length; i++) {
      const m = /^    if:\s*(.*)$/.exec(linesOfJob[i]);
      if (!m) continue;
      const rest = m[1].trim();
      if (rest === "|" || rest === "|-" || rest === "|+" || rest === ">" || rest === ">-" || rest === ">+") {
        /** @type {string[]} */
        const chunk = [];
        for (let j = i + 1; j < linesOfJob.length; j++) {
          const next = linesOfJob[j];
          if (next.trim() === "") {
            chunk.push(next);
            continue;
          }
          if ((/^ */.exec(next)?.[0].length ?? 0) <= 4) break;
          chunk.push(next);
        }
        condition = chunk.join("\n");
      } else {
        condition = rest;
      }
      break;
    }
    return { id: job.id, body, condition, permissions: permissionsAt(body, 4) };
  });
}

/**
 * Split `text` on `op` (`&&` or `||`) outside parentheses.
 * @param {string} text
 * @param {"&&" | "||"} op
 * @returns {string[]}
 */
function splitTopLevel(text, op) {
  /** @type {string[]} */
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === "(") depth += 1;
    else if (ch === ")") depth = Math.max(0, depth - 1);
    else if (depth === 0 && text.startsWith(op, i)) {
      parts.push(text.slice(start, i).trim());
      i += op.length - 1;
      start = i + 1;
    }
  }
  parts.push(text.slice(start).trim());
  return parts.filter(Boolean);
}

/**
 * True only when every top-level `||` alternative excludes a pull request.
 * `&&` binds tighter than `||`, so `a && b || c` is `(a && b) || c` and `c`
 * still runs on a pull request. An alternative excludes it when one of that
 * alternative's own top-level `&&` conjuncts is exactly
 * `github.event_name != 'pull_request'` or `startsWith(github.ref, 'refs/tags/...')`.
 * An `||` inside parentheses is not a top-level alternative.
 * @param {string} condition
 */
function excludesPullRequest(condition) {
  const text = condition.replace(/\$\{\{\s*|\s*\}\}/g, " ").replace(/\s+/g, " ").trim();
  if (!text) return false;
  const exclusion =
    /^(?:github\.event_name\s*!=\s*['"]pull_request['"]|startsWith\(\s*github\.ref\s*,\s*['"]refs\/tags\/[^'"]*['"]\s*\))$/;
  const alternatives = splitTopLevel(text, "||");
  if (alternatives.length === 0) return false;
  return alternatives.every((alternative) =>
    splitTopLevel(alternative, "&&").some((part) => exclusion.test(part)),
  );
}

/** npm options whose value is the next word, so that word is not a package. */
const NPM_VALUE_OPTIONS = new Set(["--prefix", "-C", "--cache", "--registry", "--userconfig", "--globalconfig", "--workspace", "-w", "--omit", "--include", "--install-strategy", "--loglevel"]);

/**
 * Packages a run body has npm resolve against the registry: every
 * `npm install` / `npm i` / `npm add` (with a package argument, that
 * package; bare, the package.json ranges, which may rewrite the lockfile
 * instead of honouring it) and any `npx` or `npm exec`. Only `npm ci`
 * from a committed lockfile is the pinned form (Scorecard's
 * Pinned-Dependencies asks for the same).
 * Backslash-continued lines are joined first, and a `#` comment ends a line.
 *
 * @param {string} body
 * @returns {string[]}
 */
export function npmPackagesByName(body) {
  /** @type {string[]} */
  const found = [];
  const joined = body.replace(/\\\r?\n/g, " ");
  for (const raw of joined.split(/\r?\n|&&|\|\||;|\|/)) {
    const words = raw.replace(/(^|\s)#.*$/, "").trim().split(/\s+/).filter(Boolean);
    for (let i = 0; i < words.length; i++) {
      const word = words[i].replace(/^["']|["']$/g, "");
      if (word === "npx" || (word === "npm" && words[i + 1] === "exec")) {
        found.push(word === "npx" ? "a package via npx" : "a package via npm exec");
        break;
      }
      if (word !== "npm") continue;
      const sub = words[i + 1];
      if (sub !== "install" && sub !== "i" && sub !== "add" && sub !== "in") break;
      const before = found.length;
      for (let j = i + 2; j < words.length; j++) {
        const arg = words[j];
        if (NPM_VALUE_OPTIONS.has(arg)) {
          j++;
          continue;
        }
        if (arg.startsWith("-")) continue;
        found.push(arg.replace(/^["']|["']$/g, ""));
      }
      if (found.length === before) found.push("package.json ranges via npm " + sub);
      break;
    }
  }
  return found;
}

/**
 * Supply-chain failures for workflow and composite-action YAML.
 * `files` maps a display name to its text. An absent permissions block is not
 * treated as read: on pull_request that is a failure, same as contents: write.
 *
 * @param {Record<string, string>} files
 * @returns {string[]}
 */
export function supplyChainFailures(files) {
  /** @type {string[]} */
  const failures = [];
  for (const [name, yaml] of Object.entries(files)) {
    for (const body of runBodies(yaml)) {
      if (pipesCurlToShell(body)) failures.push(`${name}: run pipes curl output to a shell`);
      for (const line of body.split(/\r?\n/)) {
        if (/\bchoco(?:\.exe)?\s+install\b/.test(line)) {
          failures.push(`${name}: choco install is not pinned by hash; download the file and check its sha256`);
        }
      }
      for (const spec of npmPackagesByName(body)) {
        failures.push(`${name}: npm fetches ${spec} by name; install it with npm ci from a committed package-lock.json`);
      }
      // Bracket access reaches the same values: matrix['dist_args'] is matrix.dist_args.
      const exprs = actionExpressions(body).map(dotted);
      if (exprs.some((expr) => /\bmatrix\b/.test(expr))) {
        failures.push(`${name}: matrix expression in run`);
      }
      if (
        exprs.some(
          (expr) =>
            /\bgithub\.ref_name\b/.test(expr) ||
            /\bgithub\.head_ref\b/.test(expr) ||
            /\bgithub\.event\b/.test(expr),
        )
      ) {
        failures.push(`${name}: event expression in run`);
      }
    }
    for (const uses of unpinnedUses(yaml)) failures.push(`${name}: unpinned action ${uses}`);
    const pulls = triggersPullRequest(yaml);
    const jobsAt = yaml.search(/^jobs\s*:/m);
    const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
    const workflowPerms = permissionsAt(head, 0);
    if (workflowPerms.found && realizedPermissions(workflowPerms).idToken === "write") {
      failures.push(`${name}: workflow permissions grant id-token: write`);
    }
    for (const job of jobsOf(yaml)) {
      const block = job.permissions.found ? job.permissions : workflowPerms;
      if (!block.found) {
        if (pulls) failures.push(`${name}: job ${job.id} has no permissions on pull_request`);
        continue;
      }
      const perms = realizedPermissions(block);
      const onPullRequest = pulls && !excludesPullRequest(job.condition);
      if (onPullRequest && perms.contents === "write") {
        failures.push(`${name}: job ${job.id} holds contents: write on pull_request`);
      }
      if (onPullRequest && perms.idToken === "write") {
        failures.push(`${name}: job ${job.id} holds id-token: write on pull_request`);
      }
      if (perms.idToken === "write" && job.id !== "publish") {
        failures.push(`${name}: job ${job.id} holds id-token: write`);
      }
    }
  }
  return failures;
}

/** Words that can stand before a command without being one. */
const SHELL_PREFIXES = new Set(["if", "elif", "then", "else", "do", "while", "until", "!", "time", "command", "exec"]);

/**
 * Whether one shell command makes something public that a later step cannot take
 * back. `dist host --steps=create` and `--dry-run` publish nothing.
 *
 * @param {string[]} words
 */
function publishes(words) {
  let at = 0;
  while (at < words.length && (SHELL_PREFIXES.has(words[at]) || /^[A-Za-z_][A-Za-z0-9_]*=/.test(words[at]))) at++;
  const [tool, ...args] = words.slice(at);
  if (!tool || args.includes("--dry-run")) return false;
  const plain = args.filter((arg) => !/^[-+]/.test(arg));
  switch (tool.split("/").pop()) {
    case "npm":
      return plain[0] !== "run" && plain.includes("publish");
    case "cargo":
      return plain[0] === "publish";
    case "gh":
      return plain[0] === "release" && plain[1] === "create";
    case "dist":
      return plain[0] === "host" && /(?:^|\s)--steps[=\s](?:\S*,)?release\b/.test(args.join(" "));
    default:
      return false;
  }
}

/**
 * What one line says about an empty secret held in the variables `names`:
 * "empty" when it opens the branch taken for an empty one, "set" when it opens
 * the branch taken for a present one, "exit" when the line itself exits on an
 * empty one, null when it does not test one. `HAS_X: ${{ secrets.X != '' }}`
 * holds true or false, so a comparison with either counts.
 *
 * @param {string} line
 * @param {string[]} names
 * @returns {"empty" | "set" | "exit" | null}
 */
function secretTest(line, names) {
  for (const name of names) {
    const value = `"?\\$(?:${name}\\b|\\{${name}(?::-)?\\})"?`;
    if (new RegExp(`\\$\\{${name}:?\\?`).test(line)) return "exit";
    const empty = new RegExp(`-z\\s+${value}|${value}\\s*==?\\s*(?:""|''|["']?false\\b)|${value}\\s*!=\\s*["']?true\\b`).test(line);
    const set = new RegExp(`-n\\s+${value}|${value}\\s*!=\\s*(?:""|''|["']?false\\b)|${value}\\s*==?\\s*["']?true\\b`).test(line);
    if (!empty && !set) continue;
    const exits = (/** @type {string} */ op) => line.split(op).slice(1).some((rest) => /\bexit\s+[1-9]/.test(rest));
    if (exits(empty ? "&&" : "||")) return "exit";
    return empty ? "empty" : "set";
  }
  return null;
}

/**
 * Jobs, as `file: job`, in which a run step fails on an empty secret after an
 * earlier command in the same job has published. The failure then leaves a
 * release that is public and incomplete, and a retry finds the version taken
 * (#673: the signing key was checked after `dist host --steps=release`). The
 * check belongs before the publish. A step that skips on an empty secret
 * (exit 0) is fine, and so is any other failure after publishing: only a secret
 * can be known to be missing beforehand. GITHUB_TOKEN is always set.
 *
 * It reads one job at a time and only the workflow's own shell, so it cannot see
 * a guard inside a called script or a publish in another workflow.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function secretGuardsAfterPublish(workflows) {
  const bad = [];
  for (const [file, yaml] of Object.entries(workflows)) {
    const names = [
      ...new Set(
        [...yaml.matchAll(/^\s*([A-Za-z_][A-Za-z0-9_]*)\s*:\s*["']?\$\{\{.*\bsecrets\.(\w+)/gm)]
          .filter((m) => m[2] !== "GITHUB_TOKEN")
          .map((m) => m[1]),
      ),
    ];
    if (names.length === 0) continue;
    for (const job of jobsOf(yaml)) {
      let published = "";
      let guarded = false;
      for (const body of runBodies(job.body)) {
        // One entry per open `if`: which secret state its current branch is for.
        /** @type {("empty" | "set" | null)[]} */
        const branches = [];
        for (const line of body.replace(/\\\r?\n/g, " ").split(/\r?\n/)) {
          if (/^\s*#/.test(line)) continue;
          const test = secretTest(line, names);
          let exits = test === "exit";
          for (const words of shellCommands(line)) {
            const publish = publishes(words);
            if (publish) published ||= words.join(" ");
            if (words[0] === "if") branches.push(test === "exit" ? null : test);
            else if (words[0] === "elif" && branches.length > 0) branches[branches.length - 1] = test === "exit" ? null : test;
            else if (words[0] === "else" && branches.length > 0) {
              const was = branches[branches.length - 1];
              branches[branches.length - 1] = was === "empty" ? "set" : was === "set" ? "empty" : null;
            }
            const command = words.filter((word) => !SHELL_PREFIXES.has(word));
            if (command[0] === "exit" && /^[1-9]/.test(command[1] ?? "") && branches.includes("empty")) exits = true;
            if (words[0] === "fi") branches.pop();
          }
          if (exits && published && !guarded) {
            bad.push(`${file}: job ${job.id} fails on an empty secret after it has already run \`${published}\`; check the secret before publishing`);
            guarded = true;
          }
        }
      }
    }
  }
  return bad;
}

/**
 * Workflows routed through `ci-router.yml` via `workflow_call` on pull requests.
 */
export const ROUTED_PR_WORKFLOWS = [
  "rust.yml",
  "selected-tests.yml",
  "analysis-plane.yml",
  "compile.yml",
  "ci.yml",
  "consumer-compat.yml",
  "npm-publish.yml",
];

const ROUTER_DOMAIN_FLAGS = [
  "rust_kernel",
  "analysis_plane",
  "go_orchestrator",
  "npm_packaging",
  "release_files",
  "docs_only",
];

const SHARED_BINARIES = ["devmap", "dcverify", "dcstore", "dcgrep", "devcouncil"];

/**
 * True when `yaml` declares a `workflow_call:` trigger before `jobs:`.
 * @param {string} yaml
 * @returns {boolean}
 */
export function triggersWorkflowCall(yaml) {
  const jobsAt = yaml.search(/^jobs\s*:/m);
  const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
  let inOn = false;
  for (const line of head.split(/\r?\n/)) {
    if (/^\s*#/.test(line)) continue;
    const top = /^(on|permissions|env|concurrency|name|jobs|defaults)\s*:/.exec(line);
    if (top) {
      inOn = top[1] === "on";
      const inline = /^on\s*:\s*\[(.*)\]/.exec(line);
      if (inline && inline[1].split(",").some((part) => part.trim() === "workflow_call")) return true;
      continue;
    }
    if (!inOn) continue;
    if (/^\s*-\s*workflow_call\s*(?:#.*)?$/.test(line)) return true;
    if (/^\s*workflow_call\s*:/.test(line)) return true;
  }
  return false;
}

/**
 * True when `yaml` has an unfiltered `pull_request` trigger (no `paths:` or
 * `branches:` filter under `pull_request:`).
 * @param {string} yaml
 * @returns {boolean}
 */
function hasUnfilteredPullRequestTrigger(yaml) {
  if (!triggersPullRequest(yaml)) return false;
  const jobsAt = yaml.search(/^jobs\s*:/m);
  const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);
  const lines = head.split(/\r?\n/);
  const start = lines.findIndex((l) => /^ {2}pull_request\s*:/.test(l));
  if (start < 0) return true;
  for (let i = start + 1; i < lines.length; i++) {
    const line = lines[i];
    if (/^\s*(#.*)?$/.test(line)) continue;
    if (/^\s{0,2}\S/.test(line)) break;
    if (/^ {4}(?:paths|paths-ignore|branches|branches-ignore)\s*:/.test(line)) return false;
  }
  return true;
}

/**
 * Enforces the single path-aware `ci-router.yml` topology for pull requests:
 * - `ci-router.yml` is the single unfiltered PR build/test router with
 *   read-only `contents: read` permissions, `detect-changes`, a shared binary
 *   build stage, and a final `gate` job (`if: always()`).
 * - Overlapping build/test workflows (`ROUTED_PR_WORKFLOWS`) use
 *   `workflow_call` instead of triggering directly on `pull_request`.
 * - No duplicate `pull_request` workflows invoke `cargo` or `go` builds.
 * - `pr-gate.yml` / `pr-gate-post.yml` remain outside the router.
 *
 * @param {Record<string, string>} workflows
 * @returns {string[]}
 */
export function pullRequestTopologyFailures(workflows) {
  /** @type {string[]} */
  const failures = [];
  const router = workflows["ci-router.yml"];
  if (typeof router !== "string") {
    failures.push("missing .github/workflows/ci-router.yml; pull request build/test workflows must route through one ci-router.yml");
  } else {
    const routerCode = router
      .split(/\r?\n/)
      .filter((l) => !/^\s*#/.test(l))
      .join("\n");
    if (!hasUnfilteredPullRequestTrigger(router)) {
      failures.push("ci-router.yml: must declare an unfiltered pull_request trigger (no paths/branches filter)");
    }
    const jobsAt = router.search(/^jobs\s*:/m);
    const head = jobsAt === -1 ? router : router.slice(0, jobsAt);
    const perms = permissionsAt(head, 0);
    if (!perms.found || perms.writeAll || perms.contents !== "read" || perms.idToken === "write") {
      failures.push("ci-router.yml: must declare workflow-level permissions: contents: read only");
    }
    if (/:\s*write\b/.test(routerCode)) {
      failures.push("ci-router.yml: must not request write permissions; keep privileged workflows separate");
    }
    if (/pr-gate(?:-post)?\.yml/.test(routerCode)) {
      failures.push("ci-router.yml: must not reference or route pr-gate.yml or pr-gate-post.yml");
    }
    const routerJobs = jobsOf(router);
    const detectJob = routerJobs.find((j) => j.id === "detect-changes");
    if (!detectJob) {
      failures.push("ci-router.yml: missing detect-changes job");
    } else {
      for (const flag of ROUTER_DOMAIN_FLAGS) {
        if (!new RegExp(`\\b${flag}\\b`).test(detectJob.body)) {
          failures.push(`ci-router.yml: detect-changes job must output domain flag ${flag}`);
        }
      }
      if (!/rust\/testsupport\//.test(detectJob.body)) {
        failures.push("ci-router.yml: detect-changes must match rust/testsupport/ for rust_kernel");
      }
    }
    const sharedBuildJob = routerJobs.find((j) => j.id === "build-shared-binaries");
    if (!sharedBuildJob) {
      failures.push("ci-router.yml: missing build-shared-binaries job");
    } else {
      for (const bin of SHARED_BINARIES) {
        if (!new RegExp(`\\b${bin}\\b`).test(sharedBuildJob.body)) {
          failures.push(`ci-router.yml: build-shared-binaries must build and stage ${bin}`);
        }
      }
    }
    const gateJob = routerJobs.find((j) => j.id === "gate");
    if (!gateJob) {
      failures.push("ci-router.yml: missing final gate aggregation job");
    } else if (!/\balways\(\)/.test(gateJob.condition)) {
      failures.push("ci-router.yml: gate job must use if: always() so skipped jobs never stall branch protection");
    }
  }

  for (const name of ROUTED_PR_WORKFLOWS) {
    const yaml = workflows[name];
    if (typeof yaml !== "string") continue;
    if (triggersPullRequest(yaml)) {
      failures.push(`${name}: must not trigger directly on pull_request; route it via ci-router.yml (workflow_call)`);
    }
    if (!triggersWorkflowCall(yaml)) {
      failures.push(`${name}: must declare workflow_call so ci-router.yml can invoke it`);
    }
  }

  // Separate workflows with specialized triggers/permissions that legitimately
  // run outside ci-router.yml: mutants.yml (cargo-mutants diff shards),
  // codeql.yml (security-events: write), release.yml (cargo-dist plan dry-run).
  const cargoExempt = new Set(["mutants.yml", "release.yml"]);
  const goExempt = new Set(["codeql.yml", "release.yml"]);
  const prCargoWorkflows = [];
  const prGoWorkflows = [];
  for (const [name, yaml] of Object.entries(workflows)) {
    if (!triggersPullRequest(yaml)) continue;
    const bodies = runBodies(yaml).join("\n");
    if (!cargoExempt.has(name) && /\bcargo\s+(?:build|test|check|clippy)\b/.test(bodies)) {
      prCargoWorkflows.push(name);
    }
    if (!goExempt.has(name) && /\bgo\s+(?:build|test|vet|run)\b/.test(bodies)) {
      prGoWorkflows.push(name);
    }
  }
  if (prCargoWorkflows.length > 1) {
    failures.push(
      `multiple pull_request workflows invoke cargo (${prCargoWorkflows.sort().join(", ")}); route them through ci-router.yml`,
    );
  }
  if (prGoWorkflows.length > 1) {
    failures.push(
      `multiple pull_request workflows invoke go (${prGoWorkflows.sort().join(", ")}); route them through ci-router.yml`,
    );
  }
  return failures;
}

/**
 * Structural checks that need no actionlint. Returns the failures.
 * @param {string} repoRoot
 * @returns {string[]}
 */
export function structuralFailures(repoRoot) {
  const workflows = readWorkflows(path.join(repoRoot, ".github", "workflows"));
  const failures = [];
  failures.push(...pullRequestTopologyFailures(workflows));
  const channel = workflowsNamingAChannel(workflows);
  if (channel.length > 0) {
    failures.push(`workflows name a Rust channel instead of using .github/actions/setup-rust: ${channel.join(", ")}`);
  }
  const noConcurrency = workflowsMissingConcurrency(workflows);
  if (noConcurrency.length > 0) {
    failures.push(`workflows without a top-level concurrency group: ${noConcurrency.join(", ")}`);
  }
  const split = workflowsWithSplitConcurrency(workflows);
  if (split.length > 0) {
    failures.push(
      `workflows run on a branch push and a pull_request with different concurrency groups, so a push to a branch with an open PR runs twice; key the group on github.head_ref && format('refs/heads/{0}', github.head_ref) || github.ref: ${split.join(", ")}`,
    );
  }
  const nonLinux = unconditionalNonLinuxJobsOnPullRequest(
    Object.fromEntries(["rust.yml", "analysis-plane.yml"].filter((n) => n in workflows).map((n) => [n, workflows[n]])),
  );
  for (const at of nonLinux) {
    failures.push(`${at}: runs on a macOS or Windows runner on every pull_request (gate it on github.event_name == 'schedule' or the main/train refs)`);
  }
  for (const name of gatedMatrixGroupsWithoutRunShape(workflows)) {
    failures.push(`${name}: what it runs differs by event but its concurrency group does not, so a pull_request run can cancel the full push run of the same branch; end the group in 'nightly' / 'full' / 'linux' or 'selected'`);
  }
  for (const at of rustCacheStepsWithoutSaveIf(workflows)) {
    failures.push(`${at}: Swatinem/rust-cache step has no save-if (use github.ref == 'refs/heads/main')`);
  }
  // Every workflow but release.yml and npm-publish.yml is Rust CI; the scope
  // check reads all of them, because any workflow may be the one that tests a crate.
  const members = workspaceMembers(path.join(repoRoot, "rust"));
  const out = membersOutOfScope(members, workflows);
  for (const m of out) {
    failures.push(
      `workspace member ${m.name} is not both triggered and tested by any workflow ` +
        "(add its path to a workflow's paths filter and name it in a cargo test command)",
    );
  }
  failures.push(...featureOffGaps(members, { compile: workflows["compile.yml"] ?? "", rust: workflows["rust.yml"] ?? "" }));
  // A cargo build, test, check, or clippy that omits --locked rewrites
  // Cargo.lock on the runner and can still exit 0. fmt, run, and mutants
  // are a different contract; ignored-tests.yml already passes the flag.
  for (const name of ["rust.yml", "analysis-plane.yml", "compile.yml", "ci-router.yml"]) {
    const yaml = workflows[name];
    if (typeof yaml !== "string") {
      failures.push(`missing workflow ${name}; cargo --locked was not checked`);
      continue;
    }
    failures.push(...cargoStepsMissingLocked(yaml, name));
    if (name === "rust.yml") failures.push(...testsupportPathsMissing(yaml, name));
  }
  const ignored = workflows["ignored-tests.yml"];
  if (typeof ignored !== "string") {
    failures.push("missing workflow ignored-tests.yml; the rustlabel golden test has no runner");
  } else {
    failures.push(...rustlabelGoldenMissing(ignored, "ignored-tests.yml"));
    failures.push(...tslabelGoldenMissing(ignored, "ignored-tests.yml"));
  }
  const verifyPath = path.join(repoRoot, "rust", "verify.sh");
  if (!existsSync(verifyPath)) {
    failures.push("missing rust/verify.sh; cargo --locked was not checked");
  } else {
    failures.push(...cargoStepsMissingLocked(readFileSync(verifyPath, "utf8"), "rust/verify.sh"));
  }
  failures.push(...secretGuardsAfterPublish(workflows));
  failures.push(...supplyChainFailures({ ...workflows, ...readCompositeActions(repoRoot) }));
  return failures;
}

export function main() {
  const files = workflowFiles(WORKFLOW_DIR);
  if (files.length === 0) {
    console.error(`FAIL: no workflow files found in ${WORKFLOW_DIR} — nothing was checked`);
    return 2;
  }
  const missing = workflowsMissingPermissions(WORKFLOW_DIR);
  if (missing.length > 0) {
    console.error(
      `FAIL: workflows missing a top-level permissions block: ${missing.join(", ")}`,
    );
    return 1;
  }
  const structural = structuralFailures(REPO_ROOT);
  if (structural.length > 0) {
    for (const f of structural) console.error(`FAIL: ${f}`);
    return 1;
  }
  const result = spawnSync("actionlint", ["-color"], { cwd: REPO_ROOT, stdio: "inherit" });
  const { code, message } = interpret(result);
  if (code === 0) {
    console.log(`OK: ${files.length} workflow files lint clean (${files.join(", ")})`);
    return 0;
  }
  console.error(`FAIL: ${message}`);
  return code;
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = main();
}