#!/usr/bin/env node
/**
 * Fail-closed cross-repository release-train verifier and dispatcher.
 *
 * 1. Verifies that a published upstream GitHub Release exists, is not a draft,
 *    and contains every required asset declared in `protocols/release-train/v1.json`
 *    (e.g. `devmap-cli-installer.sh`, `devmap-cli-installer.ps1`, or cross-platform
 *    GitPulse installers). Fails closed if any required asset is missing.
 * 2. Updates `protocols/release-train/v1.json` ONLY after asset verification passes.
 * 3. Dispatches `stack-release-train` `repository_dispatch` events in release-train
 *    order (`DevCouncil` -> `Manvi` -> `GitPulse` -> `Jarvis`) using
 *    `CONSUMER_DISPATCH_TOKEN`.
 *
 * Usage:
 *   node scripts/dispatch-release-train.mjs --repo DevCouncil --tag v0.2.5
 *     [--release-json FILE] [--root DIR] [--update-manifest] [--all-downstream] [--dry-run]
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { computeManifestDigest, readManifest, verifyManifest, verifyReleaseTrainManifest } from "../packages/shared-contracts/index.mjs";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?$/;

export function expandAssetPattern(pattern, tag) {
  const version = tag.startsWith("v") ? tag.slice(1) : tag;
  return pattern.replaceAll("{tag}", tag).replaceAll("{version}", version);
}

/**
 * Verify that `releaseObj` (from GitHub Releases API) is published (non-draft)
 * and contains every required asset for `repoName` at `tag`.
 * Throws an Error listing missing assets if verification fails (fail closed).
 */
export function verifyReleaseAssets(train, repoName, tag, releaseObj) {
  if (!TAG_RE.test(tag)) {
    throw new Error(`invalid release tag ${JSON.stringify(tag)}`);
  }
  const repoEntry = train.repositories?.[repoName];
  if (!repoEntry) {
    throw new Error(`unknown repository ${JSON.stringify(repoName)} in release-train/v1.json`);
  }
  if (!releaseObj || typeof releaseObj !== "object") {
    throw new Error(`release metadata for ${repoEntry.repo}@${tag} is missing`);
  }
  if (releaseObj.draft === true) {
    throw new Error(`release ${repoEntry.repo}@${tag} is still a draft; refusing to promote`);
  }
  if (releaseObj.tag_name && releaseObj.tag_name !== tag) {
    throw new Error(`release tag_name ${releaseObj.tag_name} does not match expected ${tag}`);
  }

  const assetNames = new Set(
    (Array.isArray(releaseObj.assets) ? releaseObj.assets : [])
      .map((a) => (typeof a === "string" ? a : a?.name))
      .filter(Boolean),
  );

  const required = (repoEntry.required_assets || []).map((pat) => expandAssetPattern(pat, tag));
  const missing = required.filter((name) => !assetNames.has(name));
  if (missing.length > 0) {
    throw new Error(
      `fail-closed: release ${repoEntry.repo}@${tag} is missing required assets: ${missing.join(", ")}`,
    );
  }

  return {
    repo: repoEntry.repo,
    tag,
    verifiedAssets: required,
  };
}

/**
 * Return an updated copy of `train` after upstream release verification succeeds.
 */
export function applyVerifiedReleaseToManifest(train, repoName, tag) {
  const next = JSON.parse(JSON.stringify(train));
  const entry = next.repositories[repoName];
  entry.published_tag = tag;
  entry.published_assets_complete = true;
  entry.published_installers_available = true;
  if (Array.isArray(entry.published_missing_assets)) {
    entry.published_missing_assets = [];
  }
  if (Array.isArray(entry.target_platforms)) {
    entry.published_platforms = [...entry.target_platforms];
  }
  return next;
}

/**
 * Determine downstream repositories in release_order after `repoName`.
 * By default returns the immediate next repo in the train; with `allDownstream`
 * returns every subsequent repo in order.
 */
export function getDownstreamRepos(train, repoName, { allDownstream = false } = {}) {
  const order = train.release_order || [];
  const idx = order.indexOf(repoName);
  if (idx < 0) {
    throw new Error(`repository ${repoName} is not in release_order`);
  }
  const rest = order.slice(idx + 1);
  const selected = allDownstream ? rest : rest.slice(0, 1);
  return selected.map((name) => ({
    name,
    repo: train.repositories[name].repo,
  }));
}

export function fetchGitHubRelease(repoSlug, tag, { token = "", exec = spawnSync } = {}) {
  const env = { ...process.env };
  if (token) env.GH_TOKEN = token;
  const res = exec("gh", ["api", `repos/${repoSlug}/releases/tags/${tag}`], {
    env,
    encoding: "utf8",
  });
  if (res.error) {
    throw new Error(`failed to run gh api for ${repoSlug}@${tag}: ${res.error.message}`);
  }
  if (res.status !== 0) {
    throw new Error(`gh api repos/${repoSlug}/releases/tags/${tag} failed (${res.status}): ${(res.stderr || "").trim()}`);
  }
  return JSON.parse(res.stdout);
}

export function dispatchReleaseTrain({
  root = DEFAULT_ROOT,
  repoName,
  tag,
  releaseObj = null,
  updateManifest = false,
  allDownstream = false,
  dryRun = false,
  token = process.env.CONSUMER_DISPATCH_TOKEN || "",
  inGitHubActions = process.env.GITHUB_ACTIONS === "true",
  exec = spawnSync,
} = {}) {
  const manifestPath = path.join(root, "protocols/release-train/v1.json");
  const train = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  const repoEntry = train.repositories?.[repoName];
  if (!repoEntry) {
    throw new Error(`unknown repository ${JSON.stringify(repoName)}`);
  }

  const release = releaseObj ?? fetchGitHubRelease(repoEntry.repo, tag, { token, exec });
  // Fail closed before mutating the manifest or dispatching anything.
  const verified = verifyReleaseAssets(train, repoName, tag, release);

  const contractsDir = path.join(root, "packages", "shared-contracts");
  const contractsCheck = verifyManifest(contractsDir);
  if (!contractsCheck.ok) {
    throw new Error(
      `fail-closed: @bharathvbcr/shared-contracts manifest verification failed: ${contractsCheck.errors.join("; ")}`,
    );
  }
  const releaseTrainCheck = verifyReleaseTrainManifest(contractsDir, {
    repoReleaseTrainPath: manifestPath,
  });
  if (!releaseTrainCheck.ok) {
    throw new Error(
      `fail-closed: release-train/v1.json verification failed: ${releaseTrainCheck.errors.join("; ")}`,
    );
  }
  const contractsManifest = readManifest(contractsDir);
  const contracts = {
    package: contractsManifest.package,
    version: contractsManifest.version,
    manifest_digest: contractsManifest.digest,
    schema_versions_digest: contractsManifest.files?.["schema-versions/v1.json"] ?? "",
    release_train_digest: contractsManifest.files?.["release-train/v1.json"] ?? "",
  };
  if (!contracts.schema_versions_digest) {
    throw new Error("fail-closed: @bharathvbcr/shared-contracts manifest.json missing schema-versions/v1.json digest");
  }
  if (!contracts.release_train_digest) {
    throw new Error("fail-closed: @bharathvbcr/shared-contracts manifest.json missing release-train/v1.json digest");
  }

  let manifestUpdated = false;
  if (updateManifest) {
    const updatedTrain = applyVerifiedReleaseToManifest(train, repoName, tag);
    if (!dryRun) {
      const text = `${JSON.stringify(updatedTrain, null, 2)}\n`;
      fs.writeFileSync(manifestPath, text, "utf8");
      // The bundled copy must stay byte-identical, and its digests with it, or
      // every later manifest check (gen-docs runs next) refuses the promotion.
      fs.writeFileSync(path.join(contractsDir, "release-train", "v1.json"), text, "utf8");
      const promoted = readManifest(contractsDir);
      promoted.files["release-train/v1.json"] = createHash("sha256").update(text).digest("hex");
      promoted.digest = computeManifestDigest(promoted);
      fs.writeFileSync(path.join(contractsDir, "manifest.json"), `${JSON.stringify(promoted, null, 2)}\n`, "utf8");
    }
    manifestUpdated = true;
  }

  const downstream = getDownstreamRepos(train, repoName, { allDownstream });
  if (downstream.length === 0) {
    return {
      verified,
      contracts,
      manifestUpdated,
      dispatched: false,
      dryRun,
      targets: [],
      reason: `${repoName} is the final repository in release_order`,
    };
  }

  if (!dryRun && inGitHubActions && !token) {
    throw new Error(
      `CONSUMER_DISPATCH_TOKEN is required in GitHub Actions to dispatch stack-release-train to ${downstream.map((d) => d.repo).join(", ")}`,
    );
  }

  const targets = [];
  for (const target of downstream) {
    const args = [
      "api",
      "--method",
      "POST",
      `repos/${target.repo}/dispatches`,
      "-f",
      "event_type=stack-release-train",
      "-f",
      `client_payload[upstream_repo]=${repoName}`,
      "-f",
      `client_payload[upstream_slug]=${repoEntry.repo}`,
      "-f",
      `client_payload[upstream_tag]=${tag}`,
      "-f",
      `client_payload[contracts_package]=${contracts.package}`,
      "-f",
      `client_payload[contracts_version]=${contracts.version}`,
      "-f",
      `client_payload[contracts_manifest_digest]=${contracts.manifest_digest}`,
      "-f",
      `client_payload[schema_versions_digest]=${contracts.schema_versions_digest}`,
      "-f",
      `client_payload[release_train_digest]=${contracts.release_train_digest}`,
    ];
    if (!dryRun) {
      const env = { ...process.env };
      if (token) env.GH_TOKEN = token;
      const res = exec("gh", args, { env, encoding: "utf8" });
      if (res.error) {
        throw new Error(`failed to dispatch to ${target.repo}: ${res.error.message}`);
      }
      if (res.status !== 0) {
        throw new Error(`gh api dispatch to ${target.repo} exited ${res.status}: ${(res.stderr || "").trim()}`);
      }
    }
    targets.push({ name: target.name, repo: target.repo, args });
  }

  return {
    verified,
    contracts,
    manifestUpdated,
    dispatched: !dryRun,
    dryRun,
    targets,
  };
}

function main(argv) {
  let root = DEFAULT_ROOT;
  let repoName = "";
  let tag = "";
  let releaseJsonPath = "";
  let updateManifest = false;
  let allDownstream = false;
  let dryRun = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--root") {
      root = path.resolve(argv[++i] ?? "");
    } else if (arg === "--repo") {
      repoName = argv[++i] ?? "";
    } else if (arg === "--tag") {
      tag = argv[++i] ?? "";
    } else if (arg === "--release-json") {
      releaseJsonPath = path.resolve(argv[++i] ?? "");
    } else if (arg === "--update-manifest") {
      updateManifest = true;
    } else if (arg === "--all-downstream") {
      allDownstream = true;
    } else if (arg === "--dry-run") {
      dryRun = true;
    } else {
      console.error(`dispatch-release-train: unknown argument: ${arg}`);
      return 1;
    }
  }

  if (!repoName || !tag) {
    console.error("Usage: node scripts/dispatch-release-train.mjs --repo <name> --tag <vX.Y.Z> [--dry-run]");
    return 1;
  }

  const releaseObj = releaseJsonPath ? JSON.parse(fs.readFileSync(releaseJsonPath, "utf8")) : null;
  const result = dispatchReleaseTrain({
    root,
    repoName,
    tag,
    releaseObj,
    updateManifest,
    allDownstream,
    dryRun,
  });
  console.log(JSON.stringify(result, null, 2));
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
