import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const INSTALL_SH = path.join(REPO_ROOT, "scripts", "install.sh");
const VERSION_GO = path.join(REPO_ROOT, "backend", "go_orchestrator", "devcouncil", "version", "version.go");

describe("scripts/install.sh", () => {
  it("prints a tag-pinned installer URL matching version.go and never uses releases/latest when Go is absent", () => {
    const versionText = readFileSync(VERSION_GO, "utf8");
    const match = /^const Version = "([^"]+)"/m.exec(versionText);
    assert.ok(match, "expected const Version in version.go");
    const tag = `v${match[1]}`;

    const res = spawnSync("/bin/sh", [INSTALL_SH], {
      env: { PATH: "/nonexistent" },
      encoding: "utf8",
    });

    assert.equal(res.status, 1, `expected exit 1 without go, got ${res.status}`);
    assert.ok(
      res.stderr.includes(`https://github.com/bharathvbcr/DevCouncil/releases/download/${tag}/devmap-cli-installer.sh`),
      `expected tag-pinned installer URL for ${tag} in stderr:\n${res.stderr}`,
    );
    assert.ok(
      res.stderr.includes(`https://github.com/bharathvbcr/DevCouncil/releases/download/${tag}/release-compat.json`),
      `expected release-compat.json URL for ${tag} in stderr:\n${res.stderr}`,
    );
    assert.ok(
      res.stderr.includes(`--tag ${tag} --locked`),
      `expected tag-pinned cargo fallback for ${tag} in stderr:\n${res.stderr}`,
    );
    assert.equal(
      res.stderr.includes("releases/latest"),
      false,
      `install.sh must not print releases/latest:\n${res.stderr}`,
    );
  });
});
