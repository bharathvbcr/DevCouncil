#!/usr/bin/env node
/**
 * Central cross-repo release-train orchestrator.
 *
 * Tracks upstream HEAD commits for DevCouncil, Manvi, and gusset plus shared
 * Go and Rust toolchain versions in `release-train.json`. On daily schedule or
 * manual dispatch:
 *   1. Checks pause flags (`release-train.json#paused` and `RELEASE_TRAIN_PAUSED`).
 *   2. Resolves upstream HEAD commits + Go pseudo-versions (via GitHub API or
 *      local checkouts when `--local-workspace` is supplied).
 *   3. Detects drift across DevCouncil, Manvi, Jarvis, GitPulse, and gusset.
 *   4. Opens or updates synchronized PRs on `chore/release-train-<train-id>`
 *      branches using a scoped GitHub App token limited to branches and PRs in
 *      the five repositories (never pushes directly to `main`).
 *   5. Evaluates downstream CI & contract checks on open train PRs, blocking
 *      automatic merge whenever any downstream suite fails and reporting every
 *      failing repository in the train summary.
 *
 * Usage:
 *   node scripts/release-train.mjs [--mode plan|sync|status]
 *     [--manifest PATH] [--local-workspace DIR] [--train-id ID]
 *     [--go-version X.Y.Z] [--rust-version X.Y.Z]
 *     [--auto-merge] [--force] [--dry-run] [--summary-file PATH] [--json]
 */
import { createSign } from "node:crypto";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { isLanguageFloor, parseGoModDirectives } from "./check-pin-parity.mjs";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_MANIFEST = path.join(DEFAULT_ROOT, "release-train.json");
const SHA40_RE = /^[0-9a-f]{40}$/;
const PATCH_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;

export const MANAGED_REPOS = Object.freeze([
  "bharathvbcr/DevCouncil",
  "bharathvbcr/Manvi",
  "bharathvbcr/Jarvis",
  "bharathvbcr/GitPulse",
  "bharathvbcr/gusset",
]);

export const UPSTREAM_REPOS = Object.freeze({
  DevCouncil: {
    repo: "bharathvbcr/DevCouncil",
    branch: "main",
    goModule: "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator",
    pseudoPrefix: "v0.0.0-",
  },
  Manvi: {
    repo: "bharathvbcr/Manvi",
    branch: "main",
    goModule: "github.com/bharathvbcr/Manvi/manvi",
    pseudoPrefix: "v0.0.0-",
  },
  gusset: {
    repo: "bharathvbcr/gusset",
    branch: "main",
    goModule: "github.com/bharathvbcr/gusset",
    pseudoPrefix: "v0.0.4-0.",
  },
});

/**
 * Format a Go pseudo-version from an ISO-8601 commit timestamp and 40-char SHA.
 * @param {string} isoTimestamp
 * @param {string} sha40
 * @param {string} [prefix]
 * @returns {string}
 */
export function formatPseudoVersion(isoTimestamp, sha40, prefix = "v0.0.0-") {
  if (!SHA40_RE.test(sha40)) {
    throw new Error(`invalid 40-char commit SHA: ${JSON.stringify(sha40)}`);
  }
  const dt = new Date(isoTimestamp);
  if (Number.isNaN(dt.getTime())) {
    throw new Error(`invalid commit timestamp: ${JSON.stringify(isoTimestamp)}`);
  }
  const pad = (/** @type {number} */ n) => String(n).padStart(2, "0");
  const stamp = [
    dt.getUTCFullYear(),
    pad(dt.getUTCMonth() + 1),
    pad(dt.getUTCDate()),
    pad(dt.getUTCHours()),
    pad(dt.getUTCMinutes()),
    pad(dt.getUTCSeconds()),
  ].join("");
  return `${prefix}${stamp}-${sha40.slice(0, 12)}`;
}

/**
 * Check whether the release train is paused via manifest or env flag.
 * @param {any} manifest
 * @param {NodeJS.ProcessEnv} [env]
 * @returns {{ paused: boolean, reason: string }}
 */
export function checkPauseState(manifest, env = process.env) {
  const envFlag = (env.RELEASE_TRAIN_PAUSED || "").trim().toLowerCase();
  if (envFlag === "true" || envFlag === "1" || envFlag === "yes") {
    return {
      paused: true,
      reason: env.RELEASE_TRAIN_PAUSE_REASON || "RELEASE_TRAIN_PAUSED repository flag is set",
    };
  }
  if (manifest?.paused === true) {
    return {
      paused: true,
      reason: manifest.pause_reason || "release-train.json has paused=true",
    };
  }
  return { paused: false, reason: "" };
}

/**
 * Build a signed RS256 JWT for GitHub App authentication.
 * @param {string} appId
 * @param {string} privateKeyPem
 * @param {number} [nowSec]
 * @returns {string}
 */
export function buildGitHubAppJwt(appId, privateKeyPem, nowSec = Math.floor(Date.now() / 1000)) {
  const encode = (/** @type {object} */ obj) =>
    Buffer.from(JSON.stringify(obj), "utf8").toString("base64url");
  const header = encode({ alg: "RS256", typ: "JWT" });
  const payload = encode({
    iat: nowSec - 60,
    exp: nowSec + 540,
    iss: String(appId),
  });
  const unsigned = `${header}.${payload}`;
  const signer = createSign("RSA-SHA256");
  signer.update(unsigned);
  signer.end();
  const signature = signer.sign(privateKeyPem).toString("base64url");
  return `${unsigned}.${signature}`;
}

/**
 * Mint a scoped GitHub App installation token limited strictly to branches and
 * pull requests across the five managed repositories.
 *
 * @param {{
 *   appId: string,
 *   installationId: string,
 *   privateKeyPem: string,
 *   repositories?: string[],
 *   fetchImpl?: typeof fetch,
 * }} opts
 * @returns {Promise<string>}
 */
export async function mintScopedGitHubAppToken({
  appId,
  installationId,
  privateKeyPem,
  repositories = MANAGED_REPOS.map((r) => r.split("/")[1]),
  fetchImpl = fetch,
}) {
  const jwt = buildGitHubAppJwt(appId, privateKeyPem);
  const res = await fetchImpl(
    `https://api.github.com/app/installations/${encodeURIComponent(installationId)}/access_tokens`,
    {
      method: "POST",
      headers: {
        Authorization: `Bearer ${jwt}`,
        Accept: "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "Content-Type": "application/json",
      },
      body: JSON.stringify({
        repositories,
        permissions: {
          contents: "write",
          pull_requests: "write",
        },
      }),
    },
  );
  if (!res.ok) {
    throw new Error(`failed to mint GitHub App token: HTTP ${res.status} ${await res.text()}`);
  }
  const data = /** @type {{ token?: string }} */ (await res.json());
  if (!data.token) {
    throw new Error("GitHub App access_tokens response omitted token");
  }
  return data.token;
}

/**
 * Update go.mod text with target `go`, `toolchain`, and module pseudo-versions.
 * A module on the target release's `.0` language floor keeps it, and only its
 * toolchain moves.
 * @param {string} text
 * @param {{ goVersion?: string, goToolchain?: string, modulePins?: Record<string, string> }} opts
 * @returns {string}
 */
export function updateGoModText(text, { goVersion, goToolchain, modulePins = {} }) {
  let out = text;
  if (goVersion && goToolchain && isLanguageFloor(parseGoModDirectives(text), goVersion)) {
    goVersion = goVersion.replace(/\.\d+$/, ".0");
  }
  if (goVersion) {
    if (/^go\s+\S+/m.test(out)) {
      out = out.replace(/^go\s+\S+/m, `go ${goVersion}`);
    } else {
      out = out.replace(/^(module\s+\S+\s*\n)/m, `$1\ngo ${goVersion}\n`);
    }
  }
  if (goToolchain && goToolchain !== `go${goVersion}`) {
    if (/^toolchain\s+\S+/m.test(out)) {
      out = out.replace(/^toolchain\s+\S+/m, `toolchain ${goToolchain}`);
    } else if (/^go\s+\S+/m.test(out)) {
      out = out.replace(/^(go\s+\S+\s*\n)/m, `$1\ntoolchain ${goToolchain}\n`);
    }
  } else if (goToolchain && goToolchain === `go${goVersion}`) {
    out = out.replace(/\n?^toolchain\s+\S+\s*\n/m, "\n");
  }
  for (const [modPath, version] of Object.entries(modulePins)) {
    const escaped = modPath.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const re = new RegExp(`(^\\s*(?:require\\s+)?${escaped}\\s+)(\\S+)`, "gm");
    out = out.replace(re, (full, prefix, curVer) => {
      if (curVer === "v0.0.0") return full; // local replace module
      return `${prefix}${version}`;
    });
  }
  return out;
}

/**
 * Update Manvi/scripts/module-pins.txt with new upstream commits.
 * @param {string} text
 * @param {{ DevCouncil?: string, gusset?: string }} commits
 * @returns {string}
 */
export function updateModulePinsText(text, commits) {
  return text
    .split("\n")
    .map((line) => {
      if (!line || line.startsWith("#")) return line;
      const parts = line.split("\t");
      if (parts.length < 3) return line;
      const [name, url] = parts;
      if (name === "DevCouncil" && commits.DevCouncil) {
        return `${name}\t${url}\t${commits.DevCouncil}`;
      }
      if (name === "gusset" && commits.gusset) {
        return `${name}\t${url}\t${commits.gusset}`;
      }
      return line;
    })
    .join("\n");
}

/**
 * Update Jarvis/upstream.lock.json text with new upstream commits.
 * @param {string} text
 * @param {{ DevCouncil?: string, Manvi?: string, gusset?: string }} commits
 * @returns {string}
 */
export function updateUpstreamLockText(text, commits) {
  const doc = JSON.parse(text);
  if (commits.DevCouncil && doc.devcouncil) doc.devcouncil.revision = commits.DevCouncil;
  if (commits.Manvi && doc.manvi) doc.manvi.revision = commits.Manvi;
  if (commits.gusset && doc.gusset) doc.gusset.revision = commits.gusset;
  return `${JSON.stringify(doc, null, 2)}\n`;
}

/**
 * Update GitPulse workflow env vars (DEVMAP_REV, DEVCOUNCIL_PIN, MANVI_REV, GUSSET_PIN).
 * @param {string} text
 * @param {{ DevCouncil?: string, Manvi?: string, gusset?: string }} commits
 * @returns {string}
 */
export function updateGitPulseWorkflowText(text, commits) {
  let out = text;
  if (commits.DevCouncil) {
    out = out.replace(/^(\s+DEVMAP_REV:\s*)[0-9a-f]{40}(\s*)$/gm, `$1${commits.DevCouncil}$2`);
    out = out.replace(/^(\s+DEVCOUNCIL_PIN:\s*)[0-9a-f]{40}(\s*)$/gm, `$1${commits.DevCouncil}$2`);
  }
  if (commits.Manvi) {
    out = out.replace(/^(\s+MANVI_REV:\s*)[0-9a-f]{40}(\s*)$/gm, `$1${commits.Manvi}$2`);
  }
  if (commits.gusset) {
    out = out.replace(/^(\s+GUSSET_PIN:\s*)[0-9a-f]{40}(\s*)$/gm, `$1${commits.gusset}$2`);
  }
  return out;
}

/**
 * Update GitPulse Containerfile.linux-test ARG DEVMAP_REV / MANVI_REV.
 * @param {string} text
 * @param {{ DevCouncil?: string, Manvi?: string }} commits
 * @returns {string}
 */
export function updateGitPulseContainerfileText(text, commits) {
  let out = text;
  if (commits.DevCouncil) {
    out = out.replace(/^(ARG DEVMAP_REV=)[0-9a-f]{40}(\s*)$/gm, `$1${commits.DevCouncil}$2`);
  }
  if (commits.Manvi) {
    out = out.replace(/^(ARG MANVI_REV=)[0-9a-f]{40}(\s*)$/gm, `$1${commits.Manvi}$2`);
  }
  return out;
}

/**
 * Update or create rust-toolchain.toml content pinned to a concrete Rust channel.
 * @param {string | null} existingText
 * @param {string} rustVersion
 * @returns {string}
 */
export function updateRustToolchainText(existingText, rustVersion) {
  if (!existingText) {
    return `[toolchain]\nchannel = "${rustVersion}"\nprofile = "minimal"\ncomponents = ["rustfmt", "clippy"]\n`;
  }
  if (/^\s*channel\s*=\s*"[^"]*"\s*$/m.test(existingText)) {
    return existingText.replace(/^(\s*channel\s*=\s*)"[^"]*"(\s*)$/m, `$1"${rustVersion}"$2`);
  }
  return `${existingText.trimEnd()}\nchannel = "${rustVersion}"\n`;
}

/**
 * Replace floating Go `1.27.x` and Rust `stable` pins in gusset CI workflows
 * with train-managed concrete versions (preserving intentional floor/skew legs).
 * @param {string} text
 * @param {{ goVersion: string, rustVersion: string }} toolchains
 * @returns {string}
 */
export function updateGussetWorkflowText(text, { goVersion, rustVersion }) {
  let out = text;
  out = out.replace(/^(\s+go-version:\s*)['"]?1\.\d+\.x['"]?(\s*)$/gm, `$1'${goVersion}'$2`);
  out = out.replace(/^(\s+toolchain:\s*)['"]?stable['"]?(\s*)$/gm, `$1'${rustVersion}'$2`);
  out = out.replace(/(--default-toolchain\s+)stable\b/g, `$1${rustVersion}`);
  return out;
}

/**
 * Resolve upstream HEAD commit and Go pseudo-version from a local git repo.
 * @param {string} repoDir
 * @param {string} pseudoPrefix
 * @returns {{ commit: string, timestamp: string, pseudo_version: string }}
 */
export function resolveLocalUpstreamHead(repoDir, pseudoPrefix) {
  const commit = execFileSync("git", ["-C", repoDir, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();
  const timestamp = execFileSync("git", ["-C", repoDir, "show", "-s", "--format=%cI", "HEAD"], {
    encoding: "utf8",
  }).trim();
  return {
    commit,
    timestamp,
    pseudo_version: formatPseudoVersion(timestamp, commit, pseudoPrefix),
  };
}

/**
 * Resolve upstream HEAD commit and Go pseudo-version from the GitHub API.
 * @param {string} repo
 * @param {string} branch
 * @param {string} pseudoPrefix
 * @param {{ token?: string, fetchImpl?: typeof fetch }} [opts]
 * @returns {Promise<{ commit: string, timestamp: string, pseudo_version: string }>}
 */
export async function resolveRemoteUpstreamHead(repo, branch, pseudoPrefix, { token = "", fetchImpl = fetch } = {}) {
  /** @type {Record<string, string>} */
  const headers = {
    Accept: "application/vnd.github+json",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetchImpl(`https://api.github.com/repos/${repo}/commits/${encodeURIComponent(branch)}`, {
    headers,
  });
  if (!res.ok) {
    throw new Error(`failed to resolve ${repo}@${branch}: HTTP ${res.status}`);
  }
  const data = /** @type {{ sha: string, commit: { committer: { date: string } } }} */ (await res.json());
  const commit = data.sha;
  const timestamp = data.commit.committer.date;
  return {
    commit,
    timestamp,
    pseudo_version: formatPseudoVersion(timestamp, commit, pseudoPrefix),
  };
}

/**
 * Compute planned file updates for a single repository on disk.
 * @param {string} repoName
 * @param {string} repoDir
 * @param {any} targetManifest
 * @returns {{ repo: string, changes: { file: string, before: string | null, after: string }[], needsRevendor: boolean }}
 */
export function planRepoUpdates(repoName, repoDir, targetManifest) {
  /** @type {{ file: string, before: string | null, after: string }[]} */
  const changes = [];
  const goVersion = targetManifest.toolchains.go;
  const goToolchain = targetManifest.toolchains.go_toolchain;
  const rustVersion = targetManifest.toolchains.rust;
  const commits = {
    DevCouncil: targetManifest.upstreams.DevCouncil.commit,
    Manvi: targetManifest.upstreams.Manvi.commit,
    gusset: targetManifest.upstreams.gusset.commit,
  };
  const modulePins = {
    [UPSTREAM_REPOS.DevCouncil.goModule]: targetManifest.upstreams.DevCouncil.pseudo_version,
    [UPSTREAM_REPOS.Manvi.goModule]: targetManifest.upstreams.Manvi.pseudo_version,
    [UPSTREAM_REPOS.gusset.goModule]: targetManifest.upstreams.gusset.pseudo_version,
  };

  /** @param {string} rel @param {(before: string | null) => string} transform */
  function planFile(rel, transform) {
    const full = path.join(repoDir, rel);
    const before = existsSync(full) ? readFileSync(full, "utf8") : null;
    const after = transform(before);
    if (before !== after) {
      changes.push({ file: rel, before, after });
    }
  }

  let needsRevendor = false;

  if (repoName === "DevCouncil") {
    planFile("release-train.json", () => `${JSON.stringify(targetManifest, null, 2)}\n`);
    planFile("rust-toolchain.toml", (b) => updateRustToolchainText(b, rustVersion));
    for (const rel of [
      "backend/go_orchestrator/go.mod",
      "benchmarks/agenttokens/go.mod",
      "benchmarks/ergonomics/go.mod",
      "benchmarks/plots/go.mod",
      "benchmarks/prgate-eval/go.mod",
      "benchmarks/prslice/go.mod",
      "tools/accuracy/go.mod",
      "tools/mcp-conformance/go.mod",
    ]) {
      if (existsSync(path.join(repoDir, rel))) {
        planFile(rel, (b) => updateGoModText(b ?? "", { goVersion, goToolchain }));
      }
    }
  } else if (repoName === "Manvi") {
    planFile("scripts/module-pins.txt", (b) => updateModulePinsText(b ?? "", commits));
    planFile("manvi/go.mod", (b) =>
      updateGoModText(b ?? "", {
        goVersion,
        goToolchain,
        modulePins: {
          [UPSTREAM_REPOS.DevCouncil.goModule]: modulePins[UPSTREAM_REPOS.DevCouncil.goModule],
          [UPSTREAM_REPOS.gusset.goModule]: modulePins[UPSTREAM_REPOS.gusset.goModule],
        },
      }),
    );
  } else if (repoName === "Jarvis") {
    planFile("upstream.lock.json", (b) => updateUpstreamLockText(b ?? "{}", commits));
    planFile("go.mod", (b) =>
      updateGoModText(b ?? "", {
        goVersion,
        goToolchain,
        modulePins,
      }),
    );
  } else if (repoName === "GitPulse") {
    planFile("go/go.mod", (b) => updateGoModText(b ?? "", { goVersion, goToolchain }));
    planFile("rust-toolchain.toml", (b) => updateRustToolchainText(b, rustVersion));
    for (const wf of [
      ".github/workflows/ci.yml",
      ".github/workflows/test-parallel.yml",
      ".github/workflows/coverage.yml",
      ".github/workflows/release.yml",
    ]) {
      if (existsSync(path.join(repoDir, wf))) {
        planFile(wf, (b) => updateGitPulseWorkflowText(b ?? "", commits));
      }
    }
    if (existsSync(path.join(repoDir, "Containerfile.linux-test"))) {
      planFile("Containerfile.linux-test", (b) => updateGitPulseContainerfileText(b ?? "", commits));
    }
    const vendorPath = path.join(repoDir, "src-tauri/vendored/VENDOR.json");
    if (existsSync(vendorPath)) {
      const vendor = JSON.parse(readFileSync(vendorPath, "utf8"));
      const devcouncilCrates = (vendor.crates || []).filter(
        (/** @type {any} */ c) => c.origin?.repo === "devcouncil",
      );
      if (devcouncilCrates.some((/** @type {any} */ c) => c.origin?.commit !== commits.DevCouncil)) {
        needsRevendor = true;
      }
    }
  } else if (repoName === "gusset") {
    for (const rel of ["go.mod", "bench/r14/host/go.mod", "bench/seed/go/go.mod", "bench/seed/esc/go.mod"]) {
      if (existsSync(path.join(repoDir, rel))) {
        planFile(rel, (b) => updateGoModText(b ?? "", { goVersion, goToolchain }));
      }
    }
    planFile("rust-toolchain.toml", (b) => updateRustToolchainText(b, rustVersion));
    const goPatch = goToolchain.replace(/^go/, "");
    for (const wf of [
      ".github/workflows/matrix.yml",
      ".github/workflows/adopter.yml",
      ".github/workflows/nightly.yml",
      ".github/workflows/tip.yml",
    ]) {
      if (existsSync(path.join(repoDir, wf))) {
        planFile(wf, (b) => updateGussetWorkflowText(b ?? "", { goVersion: goPatch, rustVersion }));
      }
    }
  }

  return { repo: repoName, changes, needsRevendor };
}

/**
 * Evaluate downstream PR CI checks and decide whether auto-merge is allowed.
 * Any failing, cancelled, timed_out, or missing required check blocks merge.
 *
 * @param {{ repo: string, prNumber: number | null, prUrl?: string, checks: { name: string, status: string, conclusion: string | null }[] }[]} repoStatuses
 * @returns {{
 *   allowAutoMerge: boolean,
 *   failingRepos: { repo: string, prNumber: number | null, prUrl?: string, failedChecks: string[], pendingChecks: string[] }[],
 *   passingRepos: string[],
 *   summaryMarkdown: string,
 * }}
 */
export function evaluateTrainGate(repoStatuses) {
  /** @type {{ repo: string, prNumber: number | null, prUrl?: string, failedChecks: string[], pendingChecks: string[] }[]} */
  const failingRepos = [];
  /** @type {string[]} */
  const passingRepos = [];

  for (const item of repoStatuses) {
    const failedChecks = [];
    const pendingChecks = [];
    if (!item.checks || item.checks.length === 0) {
      pendingChecks.push("(no check runs reported yet)");
    } else {
      for (const chk of item.checks) {
        if (chk.status !== "completed") {
          pendingChecks.push(chk.name);
        } else if (chk.conclusion !== "success" && chk.conclusion !== "skipped" && chk.conclusion !== "neutral") {
          failedChecks.push(`${chk.name} (${chk.conclusion ?? "unknown"})`);
        }
      }
    }
    if (failedChecks.length > 0 || pendingChecks.length > 0) {
      failingRepos.push({
        repo: item.repo,
        prNumber: item.prNumber,
        prUrl: item.prUrl,
        failedChecks,
        pendingChecks,
      });
    } else {
      passingRepos.push(item.repo);
    }
  }

  const allowAutoMerge = failingRepos.length === 0 && passingRepos.length > 0;
  const lines = [
    "## Release Train Gate Summary",
    "",
    `- **Auto-merge decision**: ${allowAutoMerge ? "ALLOWED (all downstream checks green)" : "BLOCKED"}`,
    `- **Passing repositories (${passingRepos.length})**: ${passingRepos.length ? passingRepos.join(", ") : "none"}`,
  ];
  if (failingRepos.length > 0) {
    lines.push(`- **Blocked / failing repositories (${failingRepos.length})**:`);
    for (const f of failingRepos) {
      const ref = f.prUrl ? `[#${f.prNumber}](${f.prUrl})` : f.prNumber ? `#${f.prNumber}` : "(no PR)";
      const details = [
        ...(f.failedChecks.length ? [`failed: ${f.failedChecks.join(", ")}`] : []),
        ...(f.pendingChecks.length ? [`pending: ${f.pendingChecks.join(", ")}`] : []),
      ].join("; ");
      lines.push(`  - \`${f.repo}\` ${ref}: ${details}`);
    }
  }
  lines.push("");
  return {
    allowAutoMerge,
    failingRepos,
    passingRepos,
    summaryMarkdown: lines.join("\n"),
  };
}

/**
 * Render a synchronized PR body linking all repositories in the train.
 * @param {any} manifest
 * @param {string} repoFull
 * @param {Record<string, string>} [prLinks]
 * @returns {string}
 */
export function renderTrainPrBody(manifest, repoFull, prLinks = {}) {
  const lines = [
    `Automated release-train pin & toolchain sync (**train \`${manifest.train_id}\`**) for \`${repoFull}\`.`,
    "",
    "### Target Upstream Pins",
    `- **DevCouncil**: \`${manifest.upstreams.DevCouncil.commit}\` (\`${manifest.upstreams.DevCouncil.pseudo_version}\`)`,
    `- **Manvi**: \`${manifest.upstreams.Manvi.commit}\` (\`${manifest.upstreams.Manvi.pseudo_version}\`)`,
    `- **gusset**: \`${manifest.upstreams.gusset.commit}\` (\`${manifest.upstreams.gusset.pseudo_version}\`)`,
    "",
    "### Target Toolchains",
    `- **Go**: \`go ${manifest.toolchains.go}\` (\`toolchain ${manifest.toolchains.go_toolchain}\`)`,
    `- **Rust**: \`${manifest.toolchains.rust}\``,
    "",
    "### Synchronized Train PRs",
  ];
  for (const r of MANAGED_REPOS) {
    const link = prLinks[r] ? prLinks[r] : "_pending_";
    lines.push(`- \`${r}\`: ${link}`);
  }
  lines.push(
    "",
    "> **Guardrail**: Opened by the scoped release-train GitHub App on a feature branch (never pushed directly to `main`). Automatic merge is blocked until every downstream test suite and parity/contract gate is green.",
  );
  return `${lines.join("\n")}\n`;
}

/**
 * Execute a GitHub REST API request.
 * @param {string} urlPath
 * @param {{ method?: string, token: string, body?: any, fetchImpl?: typeof fetch }} opts
 */
async function ghApi(urlPath, { method = "GET", token, body, fetchImpl = fetch }) {
  const res = await fetchImpl(`https://api.github.com${urlPath}`, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      ...(body ? { "Content-Type": "application/json" } : {}),
    },
    ...(body ? { body: JSON.stringify(body) } : {}),
  });
  if (!res.ok) {
    throw new Error(`GitHub API ${method} ${urlPath} failed: HTTP ${res.status} ${await res.text()}`);
  }
  return res.status === 204 ? null : res.json();
}

/**
 * Push a feature branch (never main) and open/update a PR in one repo.
 * @param {{
 *   repoFull: string,
 *   repoDir: string,
 *   branch: string,
 *   title: string,
 *   body: string,
 *   token: string,
 *   dryRun: boolean,
 * }} opts
 */
async function commitPushAndOpenPr({ repoFull, repoDir, branch, title, body, token, dryRun }) {
  if (branch === "main" || branch === "master") {
    throw new Error(`refusing to push directly to protected branch ${branch}`);
  }
  if (dryRun) {
    return { repo: repoFull, branch, prNumber: null, prUrl: `(dry-run:${branch})`, pushed: false };
  }
  execFileSync("git", ["-C", repoDir, "checkout", "-B", branch], { stdio: "pipe" });
  execFileSync("git", ["-C", repoDir, "add", "-A"], { stdio: "pipe" });
  const diffCheck = execFileSync("git", ["-C", repoDir, "status", "--porcelain"], { encoding: "utf8" }).trim();
  if (!diffCheck) {
    return { repo: repoFull, branch, prNumber: null, prUrl: null, pushed: false };
  }
  execFileSync("git", ["-C", repoDir, "config", "user.name", "release-train[bot]"], { stdio: "pipe" });
  execFileSync("git", ["-C", repoDir, "config", "user.email", "release-train[bot]@users.noreply.github.com"], {
    stdio: "pipe",
  });
  execFileSync("git", ["-C", repoDir, "commit", "-s", "-m", title], { stdio: "pipe" });
  const authHeader = `AUTHORIZATION: basic ${Buffer.from(`x-access-token:${token}`).toString("base64")}`;
  execFileSync(
    "git",
    ["-C", repoDir, "-c", `http.https://github.com/.extraheader=${authHeader}`, "push", "--force-with-lease", "origin", `HEAD:refs/heads/${branch}`],
    { stdio: "pipe" },
  );

  const [owner] = repoFull.split("/");
  const existing = await ghApi(`/repos/${repoFull}/pulls?state=open&head=${encodeURIComponent(`${owner}:${branch}`)}`, {
    token,
  });
  if (Array.isArray(existing) && existing.length > 0) {
    const pr = existing[0];
    await ghApi(`/repos/${repoFull}/pulls/${pr.number}`, {
      method: "PATCH",
      token,
      body: { title, body },
    });
    return { repo: repoFull, branch, prNumber: pr.number, prUrl: pr.html_url, pushed: true };
  }
  const created = await ghApi(`/repos/${repoFull}/pulls`, {
    method: "POST",
    token,
    body: { title, body, head: branch, base: "main" },
  });
  return { repo: repoFull, branch, prNumber: created.number, prUrl: created.html_url, pushed: true };
}

/**
 * Fetch check-runs for a PR's head SHA.
 * @param {string} repoFull
 * @param {number} prNumber
 * @param {string} token
 */
async function fetchPrCheckRuns(repoFull, prNumber, token) {
  const pr = await ghApi(`/repos/${repoFull}/pulls/${prNumber}`, { token });
  const sha = pr.head.sha;
  const runs = await ghApi(`/repos/${repoFull}/commits/${sha}/check-runs?per_page=100`, { token });
  return {
    repo: repoFull,
    prNumber,
    prUrl: pr.html_url,
    checks: (runs.check_runs || []).map((/** @type {any} */ r) => ({
      name: r.name,
      status: r.status,
      conclusion: r.conclusion,
    })),
  };
}

async function runCli(argv) {
  let mode = "plan";
  let manifestPath = DEFAULT_MANIFEST;
  let localWorkspace = "";
  let trainId = "";
  let goVersionOverride = "";
  let rustVersionOverride = "";
  let summaryFile = process.env.GITHUB_STEP_SUMMARY || "";
  let autoMerge = false;
  let force = false;
  let dryRun = false;
  let asJson = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--mode") mode = argv[++i] ?? "";
    else if (arg === "--manifest") manifestPath = path.resolve(argv[++i] ?? "");
    else if (arg === "--local-workspace") localWorkspace = path.resolve(argv[++i] ?? "");
    else if (arg === "--train-id") trainId = argv[++i] ?? "";
    else if (arg === "--go-version") goVersionOverride = argv[++i] ?? "";
    else if (arg === "--rust-version") rustVersionOverride = argv[++i] ?? "";
    else if (arg === "--summary-file") summaryFile = argv[++i] ?? "";
    else if (arg === "--auto-merge") autoMerge = true;
    else if (arg === "--force") force = true;
    else if (arg === "--dry-run") dryRun = true;
    else if (arg === "--json") asJson = true;
    else {
      console.error(`release-train: unknown argument: ${arg}`);
      return 2;
    }
  }

  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  const pause = checkPauseState(manifest);
  if (pause.paused && !force) {
    const msg = `Release train is PAUSED: ${pause.reason}`;
    if (summaryFile) writeFileSync(summaryFile, `## Release Train Paused\n\n${msg}\n`, { flag: "a" });
    console.log(asJson ? JSON.stringify({ paused: true, reason: pause.reason }) : msg);
    return 0;
  }

  let token = process.env.RELEASE_TRAIN_TOKEN || "";
  if (
    !token &&
    process.env.RELEASE_TRAIN_APP_ID &&
    process.env.RELEASE_TRAIN_INSTALLATION_ID &&
    process.env.RELEASE_TRAIN_APP_PRIVATE_KEY
  ) {
    token = await mintScopedGitHubAppToken({
      appId: process.env.RELEASE_TRAIN_APP_ID,
      installationId: process.env.RELEASE_TRAIN_INSTALLATION_ID,
      privateKeyPem: process.env.RELEASE_TRAIN_APP_PRIVATE_KEY,
    });
  }

  const targetManifest = structuredClone(manifest);
  if (goVersionOverride) {
    if (!PATCH_RE.test(goVersionOverride)) {
      throw new Error(`invalid --go-version ${JSON.stringify(goVersionOverride)} (expected X.Y.Z)`);
    }
    targetManifest.toolchains.go = goVersionOverride;
    targetManifest.toolchains.go_toolchain = `go${goVersionOverride}`;
  }
  if (rustVersionOverride) {
    if (!PATCH_RE.test(rustVersionOverride)) {
      throw new Error(`invalid --rust-version ${JSON.stringify(rustVersionOverride)} (expected X.Y.Z)`);
    }
    targetManifest.toolchains.rust = rustVersionOverride;
  }

  for (const [name, meta] of Object.entries(UPSTREAM_REPOS)) {
    const resolved = localWorkspace
      ? resolveLocalUpstreamHead(path.join(localWorkspace, name), meta.pseudoPrefix)
      : await resolveRemoteUpstreamHead(meta.repo, meta.branch, meta.pseudoPrefix, { token });
    targetManifest.upstreams[name].commit = resolved.commit;
    targetManifest.upstreams[name].pseudo_version = resolved.pseudo_version;
  }

  const today = new Date().toISOString().slice(0, 10);
  targetManifest.train_id =
    trainId || `${today}-${targetManifest.upstreams.DevCouncil.commit.slice(0, 8)}`;

  const branch = `chore/release-train-${targetManifest.train_id}`;
  const title = `chore(release-train): sync upstream pins & toolchains (${targetManifest.train_id})`;

  let workRoot = localWorkspace;
  let tempRoot = "";
  if (!workRoot) {
    tempRoot = mkdtempSync(path.join(tmpdir(), "release-train-"));
    workRoot = tempRoot;
    for (const repoFull of MANAGED_REPOS) {
      const name = repoFull.split("/")[1];
      const dest = path.join(workRoot, name);
      const cloneArgs = ["clone", "--depth", "1", `https://github.com/${repoFull}.git`, dest];
      if (token) {
        const authHeader = `AUTHORIZATION: basic ${Buffer.from(`x-access-token:${token}`).toString("base64")}`;
        execFileSync("git", ["-c", `http.https://github.com/.extraheader=${authHeader}`, ...cloneArgs], {
          stdio: "pipe",
        });
      } else {
        execFileSync("git", cloneArgs, { stdio: "pipe" });
      }
    }
  }

  try {
    const plans = [];
    for (const repoFull of MANAGED_REPOS) {
      const name = repoFull.split("/")[1];
      const repoDir = path.join(workRoot, name);
      if (!existsSync(repoDir)) continue;
      plans.push(planRepoUpdates(name, repoDir, targetManifest));
    }

    const drifted = plans.filter((p) => p.changes.length > 0 || p.needsRevendor);

    if (mode === "plan") {
      const output = {
        mode,
        train_id: targetManifest.train_id,
        drifted_repos: drifted.map((p) => p.repo),
        plans: plans.map((p) => ({
          repo: p.repo,
          changed_files: p.changes.map((c) => c.file),
          needs_revendor: p.needsRevendor,
        })),
      };
      if (asJson) console.log(JSON.stringify(output, null, 2));
      else {
        console.log(`release-train plan (${targetManifest.train_id}): ${drifted.length} repo(s) need updates`);
        for (const p of plans) {
          console.log(
            `  - ${p.repo}: ${p.changes.length} file(s)${p.needsRevendor ? " + re-vendor" : ""}`,
          );
        }
      }
      return 0;
    }

    if (mode === "sync") {
      if (drifted.length === 0 && !force) {
        console.log("release-train: all repositories are already synchronized.");
        return 0;
      }
      if (!dryRun && !token) {
        throw new Error(
          "missing scoped GitHub App credentials (RELEASE_TRAIN_APP_ID / RELEASE_TRAIN_INSTALLATION_ID / RELEASE_TRAIN_APP_PRIVATE_KEY) or RELEASE_TRAIN_TOKEN",
        );
      }

      /** @type {Record<string, string>} */
      const prLinks = {};
      const opened = [];
      for (const plan of drifted) {
        const repoFull = `bharathvbcr/${plan.repo}`;
        const repoDir = path.join(workRoot, plan.repo);
        if (!dryRun) {
          for (const ch of plan.changes) {
            const full = path.join(repoDir, ch.file);
            mkdirSync(path.dirname(full), { recursive: true });
            writeFileSync(full, ch.after, "utf8");
          }
          if (plan.repo === "GitPulse" && plan.needsRevendor) {
            const vendorJson = JSON.parse(
              readFileSync(path.join(repoDir, "src-tauri/vendored/VENDOR.json"), "utf8"),
            );
            const dcCrates = (vendorJson.crates || [])
              .filter((/** @type {any} */ c) => c.origin?.repo === "devcouncil")
              .map((/** @type {any} */ c) => c.name);
            for (const crateName of dcCrates) {
              execFileSync("node", ["scripts/vendor-crates.mjs", `--crate=${crateName}`], {
                cwd: repoDir,
                env: { ...process.env, GITPULSE_DEVCOUNCIL_ROOT: path.join(workRoot, "DevCouncil") },
                stdio: "pipe",
              });
            }
          }
        }
        const body = renderTrainPrBody(targetManifest, repoFull, prLinks);
        const res = await commitPushAndOpenPr({
          repoFull,
          repoDir,
          branch,
          title,
          body,
          token,
          dryRun,
        });
        if (res.prUrl) prLinks[repoFull] = res.prUrl;
        opened.push(res);
      }

      const summary = [
        `## Release Train Sync (\`${targetManifest.train_id}\`)`,
        "",
        `- **Branch**: \`${branch}\``,
        `- **Dry run**: ${dryRun}`,
        ...opened.map((o) => `- \`${o.repo}\`: ${o.prUrl ?? "no changes"}`),
        "",
      ].join("\n");
      if (summaryFile) writeFileSync(summaryFile, summary, { flag: "a" });
      console.log(asJson ? JSON.stringify({ train_id: targetManifest.train_id, opened }, null, 2) : summary);
      return 0;
    }

    if (mode === "status") {
      if (!token) {
        throw new Error("status mode requires a scoped GitHub token");
      }
      const statuses = [];
      for (const repoFull of MANAGED_REPOS) {
        const [owner] = repoFull.split("/");
        const prs = await ghApi(
          `/repos/${repoFull}/pulls?state=open&head=${encodeURIComponent(`${owner}:${branch}`)}`,
          { token },
        );
        if (Array.isArray(prs) && prs.length > 0) {
          statuses.push(await fetchPrCheckRuns(repoFull, prs[0].number, token));
        }
      }
      const gate = evaluateTrainGate(statuses);
      if (summaryFile) writeFileSync(summaryFile, gate.summaryMarkdown, { flag: "a" });
      console.log(asJson ? JSON.stringify(gate, null, 2) : gate.summaryMarkdown);
      if (autoMerge && !gate.allowAutoMerge) {
        console.error("release-train: auto-merge blocked by failing or pending downstream checks.");
        return 1;
      }
      return gate.allowAutoMerge ? 0 : 1;
    }

    throw new Error(`unknown --mode: ${mode}`);
  } finally {
    if (tempRoot) rmSync(tempRoot, { recursive: true, force: true });
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  runCli(process.argv.slice(2))
    .then((code) => process.exit(code))
    .catch((err) => {
      console.error(`release-train: ERROR: ${err instanceof Error ? err.message : String(err)}`);
      process.exit(1);
    });
}
