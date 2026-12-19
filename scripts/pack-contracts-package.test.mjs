import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { DEVCOUNCIL_OWNED_CONTRACTS, packContracts } from "./pack-contracts-package.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function sha256File(filePath) {
  return createHash("sha256").update(readFileSync(filePath)).digest("hex");
}

describe("DevCouncil pack-contracts-package", () => {
  it("packs deterministic @bharathvbcr/devcouncil-contracts tarballs with verified digests", async () => {
    const outA = mkdtempSync(path.join(tmpdir(), "dc-contracts-a-"));
    const outB = mkdtempSync(path.join(tmpdir(), "dc-contracts-b-"));
    const extractDir = mkdtempSync(path.join(tmpdir(), "dc-contracts-extract-"));
    try {
      const resA = packContracts({ root: ROOT, version: "0.2.5", outDir: outA });
      const resB = packContracts({ root: ROOT, version: "0.2.5", outDir: outB });

      assert.equal(resA.name, "@bharathvbcr/devcouncil-contracts");
      assert.equal(resA.version, "0.2.5");
      assert.equal(resA.tarballName, "devcouncil-contracts-0.2.5.tgz");
      assert.ok(existsSync(resA.tarballPath));
      assert.match(resA.tarballSha256, /^[0-9a-f]{64}$/);
      assert.equal(resA.tarballSha256, resB.tarballSha256, "tarball must be deterministic");

      const entries = execFileSync("tar", ["-tzf", resA.tarballPath], { encoding: "utf8" })
        .trim()
        .split("\n")
        .sort();
      assert.ok(entries.includes("package/package.json"));
      assert.ok(entries.includes("package/index.mjs"));
      assert.ok(entries.includes("package/CHECKSUMS"));
      assert.ok(entries.includes("package/contracts/devmap.mcp.schema.json"));
      assert.ok(entries.includes("package/protocols/isolation/v1.schema.json"));
      assert.ok(entries.includes("package/protocols/test-paths/v1.json"));

      // Must only include DevCouncil-owned contracts (never Manvi or GitPulse owned contracts).
      assert.ok(!entries.some((e) => e.endsWith("serve.ops.schema.json")));
      assert.ok(!entries.some((e) => e.endsWith("event.schema.json")));

      execFileSync("tar", ["-xzf", resA.tarballPath, "-C", extractDir]);
      const pkgDir = path.join(extractDir, "package");

      // Embedded CHECKSUMS must verify cleanly inside the extracted package.
      execFileSync("sha256sum", ["-c", "CHECKSUMS"], { cwd: pkgDir });

      // Every bundled file's SHA-256 must match canonical source files.
      for (const { source, pkgPath } of DEVCOUNCIL_OWNED_CONTRACTS) {
        const expected = sha256File(path.join(ROOT, source));
        assert.equal(resA.files[pkgPath], expected, `manifest digest mismatch for ${pkgPath}`);
        assert.equal(sha256File(path.join(pkgDir, pkgPath)), expected, `extracted file mismatch for ${pkgPath}`);
      }

      // Verify canonical features in the three previously drifted DevCouncil contracts.
      const mod = await import(pathToFileURL(path.join(pkgDir, "index.mjs")).href);
      assert.equal(mod.verifyChecksums(), true);

      const devmapMcp = mod.readContractText("contracts/devmap.mcp.schema.json");
      assert.ok(devmapMcp.includes("devmap_repo_map"), "devmap.mcp.schema.json must include devmap_repo_map");

      const isolation = mod.readContractJson("protocols/isolation/v1.schema.json");
      assert.equal(isolation.$defs.isolationPosture.default, "contained");

      const testPaths = mod.readContractText("protocols/test-paths/v1.json");
      assert.ok(testPaths.includes("src/foo_tests.rs"));
      assert.ok(testPaths.includes("src/foo.tests.ts"));
      assert.ok(testPaths.includes("src/foo-tests.js"));

      // Tampering with an extracted file must fail verifyChecksums().
      writeFileSync(path.join(pkgDir, "protocols/test-paths/v1.json"), "{}\n");
      assert.throws(() => mod.verifyChecksums(), /checksum mismatch/);
    } finally {
      rmSync(outA, { recursive: true, force: true });
      rmSync(outB, { recursive: true, force: true });
      rmSync(extractDir, { recursive: true, force: true });
    }
  });
});
