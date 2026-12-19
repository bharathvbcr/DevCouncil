import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  applyVerifiedReleaseToManifest,
  dispatchReleaseTrain,
  getDownstreamRepos,
  verifyReleaseAssets,
} from "./dispatch-release-train.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function makeTempManifestDir() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-release-train-"));
  const dstDir = path.join(tmp, "protocols/release-train");
  fs.mkdirSync(dstDir, { recursive: true });
  fs.copyFileSync(
    path.join(REPO_ROOT, "protocols/release-train/v1.json"),
    path.join(dstDir, "v1.json"),
  );
  return tmp;
}

test("verifyReleaseAssets fails closed when devmap-cli-installer.sh is missing", () => {
  const train = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/release-train/v1.json"), "utf8"),
  );
  assert.throws(
    () =>
      verifyReleaseAssets(train, "DevCouncil", "v0.2.5", {
        tag_name: "v0.2.5",
        draft: false,
        assets: [
          { name: "devmap-cli-installer.ps1" },
          { name: "release-compat.json" },
          { name: "SHA256SUMS" },
        ],
      }),
    /fail-closed:.*devmap-cli-installer\.sh/,
  );
});

test("verifyReleaseAssets fails closed when cross-platform GitPulse installers are missing", () => {
  const train = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/release-train/v1.json"), "utf8"),
  );
  assert.throws(
    () =>
      verifyReleaseAssets(train, "GitPulse", "v0.2.0-beta.2", {
        tag_name: "v0.2.0-beta.2",
        draft: false,
        assets: [
          { name: "Waylode_0.2.0-beta.2_universal.dmg" },
          { name: "Waylode_0.2.0-beta.2_universal.app.tar.gz" },
        ],
      }),
    /fail-closed:.*Waylode_0\.2\.0-beta\.2_x64_en-US\.msi/,
  );
});

test("dispatchReleaseTrain refuses draft releases and leaves manifest untouched", () => {
  const tmp = makeTempManifestDir();
  try {
    const manifestPath = path.join(tmp, "protocols/release-train/v1.json");
    const before = fs.readFileSync(manifestPath, "utf8");
    assert.throws(
      () =>
        dispatchReleaseTrain({
          root: tmp,
          repoName: "DevCouncil",
          tag: "v0.2.5",
          updateManifest: true,
          releaseObj: {
            tag_name: "v0.2.5",
            draft: true,
            assets: [
              { name: "devmap-cli-installer.sh" },
              { name: "devmap-cli-installer.ps1" },
              { name: "release-compat.json" },
              { name: "SHA256SUMS" },
            ],
          },
        }),
      /still a draft/,
    );
    assert.equal(fs.readFileSync(manifestPath, "utf8"), before);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("dispatchReleaseTrain verifies assets, updates manifest, and dispatches in release_order", () => {
  const tmp = makeTempManifestDir();
  try {
    const res = dispatchReleaseTrain({
      root: tmp,
      repoName: "DevCouncil",
      tag: "v0.2.5",
      updateManifest: true,
      dryRun: false,
      token: "test-token",
      exec: () => ({ status: 0, stdout: "", stderr: "" }),
      releaseObj: {
        tag_name: "v0.2.5",
        draft: false,
        assets: [
          { name: "devmap-cli-installer.sh" },
          { name: "devmap-cli-installer.ps1" },
          { name: "release-compat.json" },
          { name: "SHA256SUMS" },
        ],
      },
    });
    assert.equal(res.manifestUpdated, true);
    assert.equal(res.dispatched, true);
    assert.equal(res.targets.length, 1);
    assert.equal(res.targets[0].repo, "bharathvbcr/Manvi");

    const updated = JSON.parse(
      fs.readFileSync(path.join(tmp, "protocols/release-train/v1.json"), "utf8"),
    );
    assert.equal(updated.repositories.DevCouncil.published_tag, "v0.2.5");
    assert.equal(updated.repositories.DevCouncil.published_installers_available, true);
    assert.equal(updated.repositories.DevCouncil.published_assets_complete, true);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("getDownstreamRepos follows DevCouncil -> Manvi -> GitPulse -> Jarvis order", () => {
  const train = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/release-train/v1.json"), "utf8"),
  );
  assert.deepEqual(
    getDownstreamRepos(train, "DevCouncil").map((r) => r.name),
    ["Manvi"],
  );
  assert.deepEqual(
    getDownstreamRepos(train, "Manvi").map((r) => r.name),
    ["GitPulse"],
  );
  assert.deepEqual(
    getDownstreamRepos(train, "GitPulse").map((r) => r.name),
    ["Jarvis"],
  );
  assert.deepEqual(getDownstreamRepos(train, "Jarvis"), []);
  assert.deepEqual(
    getDownstreamRepos(train, "DevCouncil", { allDownstream: true }).map((r) => r.name),
    ["Manvi", "GitPulse", "Jarvis"],
  );

  const promoted = applyVerifiedReleaseToManifest(train, "GitPulse", "v0.2.0-beta.2");
  assert.deepEqual(promoted.repositories.GitPulse.published_platforms, ["macos", "windows", "linux"]);
});
