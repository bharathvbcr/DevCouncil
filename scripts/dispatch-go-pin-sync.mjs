#!/usr/bin/env node
/**
 * Dispatch `devcouncil-go-pin-bump` repository_dispatch events to downstream
 * workspace repositories (Manvi, GitPulse) when DevCouncil bumps the Go patch
 * version in `backend/go_orchestrator/go.mod`.
 *
 * Usage:
 *   node scripts/dispatch-go-pin-sync.mjs [--go-version X.Y.Z] [--before-version X.Y.Z]
 *     [--commit <40-hex>] [--repos owner/repo,...] [--root DIR] [--force] [--dry-run]
 */
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_REPOS = "bharathvbcr/Manvi,bharathvbcr/GitPulse";
const PATCH_VERSION_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const SHA40_RE = /^[0-9a-f]{40}$/;
const REPO_RE = /^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/;

/**
 * Extract the `go` directive from go.mod text.
 *
 * @param {string} text
 * @returns {string}
 */
export function parseGoDirective(text) {
  const match = /^go\s+(\S+)\s*$/m.exec(text);
  if (!match) {
    throw new Error("backend/go_orchestrator/go.mod declares no go directive");
  }
  return match[1];
}

/**
 * Parse comma- or whitespace-separated owner/repo list.
 *
 * @param {string} raw
 * @returns {string[]}
 */
export function parseRepos(raw) {
  const entries = (raw || "").split(/[\s,]+/).filter(Boolean);
  for (const entry of entries) {
    if (!REPO_RE.test(entry)) {
      throw new Error(`invalid downstream repository ${JSON.stringify(entry)} (expected owner/repo)`);
    }
  }
  return entries;
}

/**
 * Build and optionally send repository_dispatch calls for a Go patch bump.
 *
 * @param {object} [opts]
 * @param {string} [opts.root]
 * @param {string} [opts.goVersion]
 * @param {string} [opts.beforeVersion]
 * @param {string} [opts.commit]
 * @param {string} [opts.sourceRepo]
 * @param {string} [opts.reposRaw]
 * @param {boolean} [opts.force]
 * @param {boolean} [opts.dryRun]
 * @param {string} [opts.token]
 * @param {boolean} [opts.inGitHubActions]
 * @param {typeof spawnSync} [opts.exec]
 */
export function dispatchGoPinSync({
  root = DEFAULT_ROOT,
  goVersion = "",
  beforeVersion = "",
  commit = "",
  sourceRepo = process.env.GITHUB_REPOSITORY || "bharathvbcr/DevCouncil",
  reposRaw = process.env.GO_PIN_SYNC_REPOS || DEFAULT_REPOS,
  force = false,
  dryRun = false,
  token = process.env.CONSUMER_DISPATCH_TOKEN || "",
  inGitHubActions = process.env.GITHUB_ACTIONS === "true",
  exec = spawnSync,
} = {}) {
  const targetVersion =
    goVersion.trim() ||
    parseGoDirective(readFileSync(path.join(root, "backend", "go_orchestrator", "go.mod"), "utf8"));

  if (!PATCH_VERSION_RE.test(targetVersion)) {
    throw new Error(`invalid Go patch version ${JSON.stringify(targetVersion)} (expected X.Y.Z)`);
  }

  const cleanCommit = commit.trim();
  if (cleanCommit && !SHA40_RE.test(cleanCommit)) {
    throw new Error(`invalid 40-char commit SHA: ${JSON.stringify(cleanCommit)}`);
  }

  if (!force && beforeVersion.trim() && beforeVersion.trim() === targetVersion) {
    return {
      dispatched: false,
      reason: `go directive unchanged at ${targetVersion}`,
      goVersion: targetVersion,
      commit: cleanCommit || null,
      targets: [],
    };
  }

  const repos = parseRepos(reposRaw);
  if (repos.length === 0) {
    return {
      dispatched: false,
      reason: "no downstream repositories configured",
      goVersion: targetVersion,
      commit: cleanCommit || null,
      targets: [],
    };
  }

  if (!dryRun && inGitHubActions && !token) {
    return {
      dispatched: false,
      reason: `CONSUMER_DISPATCH_TOKEN is not set; skipping cross-repository dispatch to ${repos.join(", ")}`,
      goVersion: targetVersion,
      commit: cleanCommit || null,
      targets: repos,
      warning: true,
    };
  }

  const targets = [];
  for (const repo of repos) {
    const args = [
      "api",
      "--method",
      "POST",
      `repos/${repo}/dispatches`,
      "-f",
      "event_type=devcouncil-go-pin-bump",
      "-f",
      `client_payload[source_repo]=${sourceRepo}`,
      "-f",
      `client_payload[go_version]=${targetVersion}`,
    ];
    if (cleanCommit) {
      args.push("-f", `client_payload[commit]=${cleanCommit}`);
    }
    if (!dryRun) {
      const env = { ...process.env };
      if (token) env.GH_TOKEN = token;
      const res = exec("gh", args, { env, encoding: "utf8" });
      if (res.error) {
        throw new Error(`failed to run gh for ${repo}: ${res.error.message}`);
      }
      if (res.status !== 0) {
        throw new Error(`gh api dispatch to ${repo} exited ${res.status}: ${(res.stderr || "").trim()}`);
      }
    }
    targets.push({ repo, args });
  }

  return {
    dispatched: !dryRun,
    dryRun,
    goVersion: targetVersion,
    commit: cleanCommit || null,
    targets,
  };
}

function main(argv) {
  let goVersion = "";
  let beforeVersion = "";
  let commit = process.env.GITHUB_SHA || "";
  let reposRaw = process.env.GO_PIN_SYNC_REPOS || DEFAULT_REPOS;
  let root = DEFAULT_ROOT;
  let force = false;
  let dryRun = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--go-version") {
      goVersion = argv[++i] ?? "";
    } else if (arg === "--before-version") {
      beforeVersion = argv[++i] ?? "";
    } else if (arg === "--commit") {
      commit = argv[++i] ?? "";
    } else if (arg === "--repos") {
      reposRaw = argv[++i] ?? "";
    } else if (arg === "--root") {
      root = path.resolve(argv[++i] ?? "");
    } else if (arg === "--force") {
      force = true;
    } else if (arg === "--dry-run") {
      dryRun = true;
    } else {
      console.error(`dispatch-go-pin-sync: unknown argument: ${arg}`);
      return 1;
    }
  }

  const result = dispatchGoPinSync({ root, goVersion, beforeVersion, commit, reposRaw, force, dryRun });
  if (result.warning) {
    console.error(`dispatch-go-pin-sync: WARNING: ${result.reason}`);
  }
  console.log(JSON.stringify(result));
  return 0;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    process.exit(main(process.argv.slice(2)));
  } catch (err) {
    console.error(`ERROR: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }
}
