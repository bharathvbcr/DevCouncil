import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import {
  checkPauseState,
  evaluateTrainGate,
  formatPseudoVersion,
  planRepoUpdates,
  renderTrainPrBody,
  updateGitPulseContainerfileText,
  updateGitPulseWorkflowText,
  updateGoModText,
  updateGussetWorkflowText,
  updateModulePinsText,
  updateRustToolchainText,
  updateUpstreamLockText,
} from "./release-train.mjs";

const SAMPLE_MANIFEST = {
  schema_version: 1,
  train_id: "2026-12-19-7a38ae64",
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
};

describe("release-train orchestrator", () => {
  it("formats Go pseudo-versions in UTC from commit timestamps", () => {
    const pv = formatPseudoVersion(
      "2026-12-19T09:04:59-06:00",
      "7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131",
    );
    assert.equal(pv, "v0.0.0-20261219150459-7a38ae6409e9");
  });

  it("honors both manifest pause flag and RELEASE_TRAIN_PAUSED env var", () => {
    assert.equal(checkPauseState({ paused: false }, {}).paused, false);
    assert.equal(checkPauseState({ paused: true, pause_reason: "breaking API" }, {}).paused, true);
    const envPaused = checkPauseState({ paused: false }, { RELEASE_TRAIN_PAUSED: "true" });
    assert.equal(envPaused.paused, true);
    assert.match(envPaused.reason, /RELEASE_TRAIN_PAUSED/);
  });

  it("updates go.mod directives, adds missing toolchain, and bumps pseudo-versions without touching v0.0.0 replace", () => {
    const before = [
      "module github.com/bharathvbcr/Jarvis",
      "",
      "go 1.27.4",
      "",
      "require (",
      "\tgithub.com/bharathvbcr/DevCouncil/backend/go_orchestrator v0.0.0-20261218222757-2801992a6121",
      "\tgithub.com/bharathvbcr/Manvi/manvi v0.0.0-20261218223047-47f520777238",
      ")",
      "",
    ].join("\n");
    const after = updateGoModText(before, {
      goVersion: "1.27.0",
      goToolchain: "go1.27.5",
      modulePins: {
        "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator": "v0.0.0-20261219150459-7a38ae6409e9",
        "github.com/bharathvbcr/Manvi/manvi": "v0.0.0-20261219144918-f13549ef90d0",
      },
    });
    assert.match(after, /^go 1\.27\.0$/m);
    assert.match(after, /^toolchain go1\.27\.5$/m);
    assert.match(after, /DevCouncil\/backend\/go_orchestrator v0\.0\.0-20261219150459-7a38ae6409e9/);
    assert.match(after, /Manvi\/manvi v0\.0\.0-20261219144918-f13549ef90d0/);

    const floor = "module x\n\ngo 1.27.0\n\ntoolchain go1.27.4\n";
    assert.equal(
      updateGoModText(floor, { goVersion: "1.27.5", goToolchain: "go1.27.5" }),
      "module x\n\ngo 1.27.0\n\ntoolchain go1.27.5\n",
    );

    const replaceMod = "module x\n\ngo 1.27.4\n\nrequire github.com/bharathvbcr/gusset v0.0.0\n";
    const replaceAfter = updateGoModText(replaceMod, {
      goVersion: "1.27.5",
      goToolchain: "go1.27.5",
      modulePins: { "github.com/bharathvbcr/gusset": "v0.0.4-0.20261205023559-4bf426aeaa18" },
    });
    assert.match(replaceAfter, /require github\.com\/bharathvbcr\/gusset v0\.0\.0/);
  });

  it("updates Manvi module-pins.txt, Jarvis upstream.lock.json, GitPulse workflows, and gusset workflows", () => {
    const pins = updateModulePinsText(
      "# comment\nDevCouncil\thttps://github.com/bharathvbcr/DevCouncil.git\t64529217aecdb7594b3aa625aa51bcda6a8a0e2e\n",
      { DevCouncil: SAMPLE_MANIFEST.upstreams.DevCouncil.commit },
    );
    assert.match(pins, /DevCouncil\thttps:\/\/github\.com\/bharathvbcr\/DevCouncil\.git\t7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131/);

    const lock = JSON.parse(
      updateUpstreamLockText(
        JSON.stringify({
          schema_version: 1,
          manvi: { url: "u", revision: "0000000000000000000000000000000000000000" },
          devcouncil: { url: "u", revision: "0000000000000000000000000000000000000000" },
          gusset: { url: "u", revision: "0000000000000000000000000000000000000000" },
        }),
        {
          DevCouncil: SAMPLE_MANIFEST.upstreams.DevCouncil.commit,
          Manvi: SAMPLE_MANIFEST.upstreams.Manvi.commit,
          gusset: SAMPLE_MANIFEST.upstreams.gusset.commit,
        },
      ),
    );
    assert.equal(lock.devcouncil.revision, SAMPLE_MANIFEST.upstreams.DevCouncil.commit);
    assert.equal(lock.manvi.revision, SAMPLE_MANIFEST.upstreams.Manvi.commit);
    assert.equal(lock.gusset.revision, SAMPLE_MANIFEST.upstreams.gusset.commit);

    const gpWf = updateGitPulseWorkflowText(
      "  DEVMAP_REV: a123c9ee5ba14111d550e0a40b4abc94f93d3621\n  MANVI_REV: 1b32e25ad3fdc3a9ceb7100a345b0fa885d6526f\n      DEVCOUNCIL_PIN: 3b58dd7ce790fedb8510fa581cba492727e749ad\n      GUSSET_PIN: 92c205609f02ab116a12844a074a8b424c121359\n",
      {
        DevCouncil: SAMPLE_MANIFEST.upstreams.DevCouncil.commit,
        Manvi: SAMPLE_MANIFEST.upstreams.Manvi.commit,
        gusset: SAMPLE_MANIFEST.upstreams.gusset.commit,
      },
    );
    assert.match(gpWf, /DEVMAP_REV: 7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131/);
    assert.match(gpWf, /DEVCOUNCIL_PIN: 7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131/);
    assert.match(gpWf, /MANVI_REV: f13549ef90d089d9c333ba54a99f6162f90e8cfb/);
    assert.match(gpWf, /GUSSET_PIN: 4bf426aeaa18a3f70908b87f7385835be553bd9a/);

    const cf = updateGitPulseContainerfileText(
      "ARG DEVMAP_REV=a123c9ee5ba14111d550e0a40b4abc94f93d3621\nARG MANVI_REV=1b32e25ad3fdc3a9ceb7100a345b0fa885d6526f\n",
      {
        DevCouncil: SAMPLE_MANIFEST.upstreams.DevCouncil.commit,
        Manvi: SAMPLE_MANIFEST.upstreams.Manvi.commit,
      },
    );
    assert.match(cf, /ARG DEVMAP_REV=7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131/);
    assert.match(cf, /ARG MANVI_REV=f13549ef90d089d9c333ba54a99f6162f90e8cfb/);

    const gussetWf = updateGussetWorkflowText(
      "          toolchain: stable\n          go-version: '1.27.x'\n          toolchain: '1.97'\n          go-version: '1.27.0'\n          /tmp/rustup-init -y --default-toolchain stable --profile minimal\n",
      { goVersion: "1.27.5", rustVersion: "1.100.0" },
    );
    assert.match(gussetWf, /toolchain: '1\.100\.0'/);
    assert.match(gussetWf, /go-version: '1\.27\.5'/);
    assert.match(gussetWf, /toolchain: '1\.97'/);
    assert.match(gussetWf, /go-version: '1\.27\.0'/);
    assert.match(gussetWf, /--default-toolchain 1\.100\.0/);

    const newRustToml = updateRustToolchainText(null, "1.100.0");
    assert.match(newRustToml, /channel = "1\.100\.0"/);
  });

  it("blocks automatic merge when any downstream check fails and reports the failing repo", () => {
    const gate = evaluateTrainGate([
      {
        repo: "bharathvbcr/Manvi",
        prNumber: 101,
        prUrl: "https://github.com/bharathvbcr/Manvi/pull/101",
        checks: [{ name: "go-test", status: "completed", conclusion: "success" }],
      },
      {
        repo: "bharathvbcr/GitPulse",
        prNumber: 202,
        prUrl: "https://github.com/bharathvbcr/GitPulse/pull/202",
        checks: [
          { name: "Frontend", status: "completed", conclusion: "success" },
          { name: "Gusset engine (Linux)", status: "completed", conclusion: "failure" },
        ],
      },
    ]);
    assert.equal(gate.allowAutoMerge, false);
    assert.equal(gate.failingRepos.length, 1);
    assert.equal(gate.failingRepos[0].repo, "bharathvbcr/GitPulse");
    assert.match(gate.summaryMarkdown, /BLOCKED/);
    assert.match(gate.summaryMarkdown, /bharathvbcr\/GitPulse/);
    assert.match(gate.summaryMarkdown, /Gusset engine \(Linux\) \(failure\)/);
  });

  it("allows automatic merge only when every downstream repo passes all checks", () => {
    const gate = evaluateTrainGate([
      {
        repo: "bharathvbcr/Manvi",
        prNumber: 101,
        checks: [{ name: "verify", status: "completed", conclusion: "success" }],
      },
      {
        repo: "bharathvbcr/Jarvis",
        prNumber: 102,
        checks: [{ name: "ci", status: "completed", conclusion: "success" }],
      },
    ]);
    assert.equal(gate.allowAutoMerge, true);
    assert.equal(gate.failingRepos.length, 0);
    assert.match(gate.summaryMarkdown, /ALLOWED/);
  });

  it("plans gusset updates including missing rust-toolchain.toml", () => {
    const dir = mkdtempSync(path.join(tmpdir(), "rt-gusset-"));
    try {
      writeFileSync(path.join(dir, "go.mod"), "module github.com/bharathvbcr/gusset\n\ngo 1.27\n");
      mkdirSync(path.join(dir, ".github", "workflows"), { recursive: true });
      writeFileSync(
        path.join(dir, ".github", "workflows", "matrix.yml"),
        "          toolchain: stable\n          go-version: '1.27.x'\n",
      );
      const plan = planRepoUpdates("gusset", dir, SAMPLE_MANIFEST);
      const files = plan.changes.map((c) => c.file).sort();
      assert.deepEqual(files, [".github/workflows/matrix.yml", "go.mod", "rust-toolchain.toml"]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("renders cross-linked PR bodies", () => {
    const body = renderTrainPrBody(SAMPLE_MANIFEST, "bharathvbcr/Manvi", {
      "bharathvbcr/DevCouncil": "https://github.com/bharathvbcr/DevCouncil/pull/1",
    });
    assert.match(body, /7a38ae6409e99254fa3d2cd7a2bef97f5f6d8131/);
    assert.match(body, /https:\/\/github\.com\/bharathvbcr\/DevCouncil\/pull\/1/);
    assert.match(body, /never pushed directly to `main`/);
  });
});
