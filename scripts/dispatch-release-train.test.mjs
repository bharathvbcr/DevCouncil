import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  verifyReleaseTrainManifest,
  verifyManifest,
} from "../packages/shared-contracts/index.mjs";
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
  fs.cpSync(
    path.join(REPO_ROOT, "packages/shared-contracts"),
    path.join(tmp, "packages/shared-contracts"),
    { recursive: true },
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
          { name: "waylode-sidecar-manifest.json" },
        ],
      }),
    /fail-closed:.*devmap-cli-installer\.sh/,
  );
});

test("verifyReleaseAssets fails closed when waylode-sidecar-manifest.json is missing from DevCouncil or Manvi", () => {
  const train = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/release-train/v1.json"), "utf8"),
  );
  assert.throws(
    () =>
      verifyReleaseAssets(train, "DevCouncil", "v0.2.5", {
        tag_name: "v0.2.5",
        draft: false,
        assets: [
          { name: "devmap-cli-installer.sh" },
          { name: "devmap-cli-installer.ps1" },
          { name: "release-compat.json" },
          { name: "SHA256SUMS" },
        ],
      }),
    /fail-closed:.*waylode-sidecar-manifest\.json/,
  );
  assert.throws(
    () =>
      verifyReleaseAssets(train, "Manvi", "v0.1.0", {
        tag_name: "v0.1.0",
        draft: false,
        assets: [
          { name: "manvi-v0.1.0-darwin-arm64" },
          { name: "manvi-v0.1.0-linux-amd64" },
          { name: "manvi-desktop-v0.1.0-darwin-arm64" },
          { name: "PROVENANCE.json" },
          { name: "SHA256SUMS" },
        ],
      }),
    /fail-closed:.*waylode-sidecar-manifest\.json/,
  );
  // Also verify required_schema_keys resolve to top-level schemas (dc_store_schema=12, workbench_schema=20).
  const verified = verifyReleaseTrainManifest(path.join(REPO_ROOT, "packages/shared-contracts"), {
    repoReleaseTrainPath: path.join(REPO_ROOT, "protocols/release-train/v1.json"),
  });
  assert.equal(verified.ok, true, verified.errors.join("; "));
  assert.equal(train.schemas.dc_store_schema, 12);
  assert.equal(train.schemas.workbench_schema, 20);
  for (const name of ["DevCouncil", "Manvi", "GitPulse", "Jarvis"]) {
    assert.ok(
      train.repositories[name].required_schema_keys.includes("dc_store_schema"),
      `${name}.required_schema_keys must include dc_store_schema`,
    );
    assert.ok(
      train.repositories[name].required_schema_keys.includes("workbench_schema"),
      `${name}.required_schema_keys must include workbench_schema`,
    );
    assert.equal(
      verified.resolvedSchemas[name].dc_store_schema,
      train.schemas.dc_store_schema,
      `${name} resolved dc_store_schema must match top-level schemas`,
    );
    assert.equal(
      verified.resolvedSchemas[name].workbench_schema,
      train.schemas.workbench_schema,
      `${name} resolved workbench_schema must match top-level schemas`,
    );
  }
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
              { name: "waylode-sidecar-manifest.json" },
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
          { name: "waylode-sidecar-manifest.json" },
        ],
      },
    });
    assert.equal(res.manifestUpdated, true);
    assert.equal(res.dispatched, true);
    assert.equal(res.targets.length, 1);
    assert.equal(res.targets[0].repo, "bharathvbcr/Manvi");
    assert.equal(res.contracts.package, "@bharathvbcr/shared-contracts");
    assert.match(res.contracts.manifest_digest, /^[0-9a-f]{64}$/);
    assert.match(res.contracts.schema_versions_digest, /^[0-9a-f]{64}$/);
    assert.ok(
      res.targets[0].args.includes(`client_payload[contracts_package]=${res.contracts.package}`),
    );
    assert.ok(
      res.targets[0].args.includes(`client_payload[contracts_version]=${res.contracts.version}`),
    );
    assert.ok(
      res.targets[0].args.includes(
        `client_payload[contracts_manifest_digest]=${res.contracts.manifest_digest}`,
      ),
    );
    assert.ok(
      res.targets[0].args.includes(
        `client_payload[schema_versions_digest]=${res.contracts.schema_versions_digest}`,
      ),
    );

    const updated = JSON.parse(
      fs.readFileSync(path.join(tmp, "protocols/release-train/v1.json"), "utf8"),
    );
    assert.equal(updated.repositories.DevCouncil.published_tag, "v0.2.5");
    assert.equal(updated.repositories.DevCouncil.published_installers_available, true);
    assert.equal(updated.repositories.DevCouncil.published_assets_complete, true);

    // The workflow runs gen-docs next, which refuses a mirror that drifted.
    const contractsDir = path.join(tmp, "packages/shared-contracts");
    assert.deepEqual(verifyManifest(contractsDir).errors, []);
    assert.deepEqual(
      verifyReleaseTrainManifest(contractsDir, {
        repoReleaseTrainPath: path.join(tmp, "protocols/release-train/v1.json"),
      }).errors,
      [],
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("dispatchReleaseTrain fails closed when shared-contracts manifest is tampered", () => {
  const tmp = makeTempManifestDir();
  try {
    const manifestPath = path.join(tmp, "packages/shared-contracts/manifest.json");
    const tampered = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    tampered.digest = "0".repeat(64);
    fs.writeFileSync(manifestPath, `${JSON.stringify(tampered, null, 2)}\n`, "utf8");

    assert.throws(
      () =>
        dispatchReleaseTrain({
          root: tmp,
          repoName: "DevCouncil",
          tag: "v0.2.5",
          dryRun: true,
          releaseObj: {
            tag_name: "v0.2.5",
            draft: false,
            assets: [
              { name: "devmap-cli-installer.sh" },
              { name: "devmap-cli-installer.ps1" },
              { name: "release-compat.json" },
              { name: "SHA256SUMS" },
              { name: "waylode-sidecar-manifest.json" },
            ],
          },
        }),
      /shared-contracts manifest verification failed/,
    );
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

test("dispatchReleaseTrain fails closed when protocols/release-train/v1.json drifts from shared-contracts", () => {
  const tmp = makeTempManifestDir();
  try {
    const rtPath = path.join(tmp, "protocols/release-train/v1.json");
    const drifted = JSON.parse(fs.readFileSync(rtPath, "utf8"));
    drifted.repositories.Manvi.required_schema_keys.push("unknown_key");
    fs.writeFileSync(rtPath, `${JSON.stringify(drifted, null, 2)}\n`, "utf8");

    assert.throws(
      () =>
        dispatchReleaseTrain({
          root: tmp,
          repoName: "DevCouncil",
          tag: "v0.2.5",
          dryRun: true,
          releaseObj: {
            tag_name: "v0.2.5",
            draft: false,
            assets: [
              { name: "devmap-cli-installer.sh" },
              { name: "devmap-cli-installer.ps1" },
              { name: "release-compat.json" },
              { name: "SHA256SUMS" },
              { name: "waylode-sidecar-manifest.json" },
            ],
          },
        }),
      /release-train\/v1\.json verification failed/,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("verifyReleaseTrainManifest reports an unreadable repository copy as an error", () => {
  // A directory exists but cannot be read as a file.
  const result = verifyReleaseTrainManifest(path.join(REPO_ROOT, "packages/shared-contracts"), {
    repoReleaseTrainPath: path.join(REPO_ROOT, "protocols/release-train"),
  });
  assert.equal(result.ok, false);
  assert.match(result.errors.join("; "), /could not be compared/);
});
