import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { checkDevCouncilParity, validateManifest } from "./check-pin-parity.mjs";

function makeFixture(overrides = {}) {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-pin-parity-"));
  const manifest = {
    schema_version: 1,
    train_id: "test-train",
    paused: false,
    pause_reason: "",
    lag_limits: { max_commits: 50, max_days: 7 },
    toolchains: { go: "1.27.5", go_toolchain: "go1.27.5", rust: "1.100.0" },
    upstreams: {
      DevCouncil: {
        repo: "bharathvbcr/DevCouncil",
        branch: "main",
        commit: "7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131",
        pseudo_version: "v0.0.0-20261219150459-7a38ae6409e9",
      },
      Manvi: {
        repo: "bharathvbcr/Manvi",
        branch: "main",
        commit: "f13549ef90d089d9c333ba54a99f6162f90e8cfb",
        pseudo_version: "v0.0.0-20261219144918-f13549ef90d0",
      },
      gusset: {
        repo: "bharathvbcr/gusset",
        branch: "main",
        commit: "4bf426aeaa18a3f70908b87f7385835be553bd9a",
        pseudo_version: "v0.0.4-0.20261205023559-4bf426aeaa18",
      },
    },
    consumers: ["bharathvbcr/Manvi", "bharathvbcr/Jarvis", "bharathvbcr/GitPulse", "bharathvbcr/gusset"],
    ...overrides.manifest,
  };
  writeFileSync(path.join(dir, "release-train.json"), JSON.stringify(manifest, null, 2));
  mkdirSync(path.join(dir, "backend", "go_orchestrator"), { recursive: true });
  writeFileSync(
    path.join(dir, "backend", "go_orchestrator", "go.mod"),
    overrides.goMod ?? "module example.com/dc\n\ngo 1.27.5\n\ntoolchain go1.27.5\n",
  );
  writeFileSync(
    path.join(dir, "rust-toolchain.toml"),
    overrides.rustToolchain ?? '[toolchain]\nchannel = "1.100.0"\n',
  );
  return dir;
}

describe("DevCouncil check-pin-parity", () => {
  it("passes when manifest, go.mod, rust-toolchain.toml, and lag are aligned", () => {
    const dir = makeFixture();
    try {
      const res = checkDevCouncilParity({ root: dir, lagOverrides: { DevCouncil: 0, Manvi: 2, gusset: 0 } });
      assert.equal(res.ok, true, res.errors.join("\n"));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("passes when go.mod uses a .0 minor-series floor paired with the matching toolchain", () => {
    const dir = makeFixture({
      goMod: "module example.com/dc\n\ngo 1.27.0\n\ntoolchain go1.27.5\n",
    });
    try {
      const res = checkDevCouncilParity({ root: dir });
      assert.equal(res.ok, true, res.errors.join("\n"));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails when go.mod uses a .0 minor-series floor without the matching toolchain", () => {
    const dir = makeFixture({
      goMod: "module example.com/dc\n\ngo 1.27.0\n",
    });
    try {
      const res = checkDevCouncilParity({ root: dir });
      assert.equal(res.ok, false);
      assert.match(res.errors.join("\n"), /declares go 1\.27\.0, expected go 1\.27\.5/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails when toolchain directive is removed from go.mod when go_toolchain > go", () => {
    const dir = makeFixture({
      manifest: { toolchains: { go: "1.27.0", go_toolchain: "go1.27.5", rust: "1.100.0" } },
      goMod: "module example.com/dc\n\ngo 1.27.0\n",
    });
    try {
      const res = checkDevCouncilParity({ root: dir });
      assert.equal(res.ok, false);
      assert.match(res.errors.join("\n"), /missing toolchain directive/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails when go version diverges from release-train.json", () => {
    const dir = makeFixture({ goMod: "module example.com/dc\n\ngo 1.27.4\n\ntoolchain go1.27.4\n" });
    try {
      const res = checkDevCouncilParity({ root: dir });
      assert.equal(res.ok, false);
      assert.match(res.errors.join("\n"), /declares go 1\.27\.4, expected go 1\.27\.5/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails when rust-toolchain.toml channel disagrees with manifest", () => {
    const dir = makeFixture({ rustToolchain: '[toolchain]\nchannel = "stable"\n' });
    try {
      const res = checkDevCouncilParity({ root: dir });
      assert.equal(res.ok, false);
      assert.match(res.errors.join("\n"), /rust-toolchain\.toml: channel is "stable", expected "1\.100\.0"/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails when upstream lag exceeds the configured ceiling", () => {
    const dir = makeFixture();
    try {
      const res = checkDevCouncilParity({ root: dir, lagOverrides: { DevCouncil: 0, Manvi: 51, gusset: 0 } });
      assert.equal(res.ok, false);
      assert.match(res.errors.join("\n"), /upstream Manvi pin .* lags HEAD by 51 commits \(limit: 50\)/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects mismatched pseudo_version in manifest", () => {
    const errs = validateManifest({
      schema_version: 1,
      lag_limits: { max_commits: 50 },
      toolchains: { go: "1.27.5", go_toolchain: "go1.27.5", rust: "1.100.0" },
      upstreams: {
        DevCouncil: {
          commit: "7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131",
          pseudo_version: "v0.0.0-20261219150459-aaaaaaaaaaaa",
        },
        Manvi: {
          commit: "f13549ef90d089d9c333ba54a99f6162f90e8cfb",
          pseudo_version: "v0.0.0-20261219144918-f13549ef90d0",
        },
        gusset: {
          commit: "4bf426aeaa18a3f70908b87f7385835be553bd9a",
          pseudo_version: "v0.0.4-0.20261205023559-4bf426aeaa18",
        },
      },
    });
    assert.ok(errs.some((e) => e.includes("pseudo_version must end with -7a38ae6409e9")));
  });
});
