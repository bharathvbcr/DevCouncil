import assert from "node:assert/strict";
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { checkContracts } from "./check-contracts.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

describe("check-contracts (DevCouncil)", () => {
  it("passes on the live DevCouncil repository without sibling checkouts", () => {
    const res = checkContracts(REPO_ROOT);
    assert.equal(res.ok, true, `unexpected errors: ${res.errors.join("; ")}`);
    assert.match(res.version, /^\d+\.\d+\.\d+/);
    assert.match(res.digest, /^[0-9a-f]{64}$/);
  });

  it("fails when protocols/schema-versions/v1.json drifts from packages/shared-contracts", () => {
    const tmp = mkdtempSync(path.join(tmpdir(), "dc-contracts-test-"));
    try {
      cpSync(path.join(REPO_ROOT, "packages", "shared-contracts"), path.join(tmp, "packages", "shared-contracts"), { recursive: true });
      cpSync(path.join(REPO_ROOT, "protocols", "schema-versions", "v1.json"), path.join(tmp, "protocols", "schema-versions", "v1.json"));
      const drifted = readFileSync(path.join(tmp, "protocols", "schema-versions", "v1.json"), "utf8").replace('"csr_graph_version": 2', '"csr_graph_version": 99');
      writeFileSync(path.join(tmp, "protocols", "schema-versions", "v1.json"), drifted, "utf8");

      const res = checkContracts(tmp);
      assert.equal(res.ok, false);
      assert.ok(res.errors.some((e) => e.includes("protocols/schema-versions/v1.json differs")));
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });
});
