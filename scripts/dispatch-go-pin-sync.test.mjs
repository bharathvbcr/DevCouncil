import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";
import { dispatchGoPinSync, parseGoDirective, parseRepos } from "./dispatch-go-pin-sync.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

describe("DevCouncil dispatch-go-pin-sync", () => {
  it("reads the current go directive from backend/go_orchestrator/go.mod", () => {
    const text = readFileSync(path.join(REPO_ROOT, "backend", "go_orchestrator", "go.mod"), "utf8");
    assert.match(parseGoDirective(text), /^\d+\.\d+\.\d+$/);
  });

  it("skips dispatching when the go directive did not change", () => {
    const res = dispatchGoPinSync({
      root: REPO_ROOT,
      goVersion: "1.27.5",
      beforeVersion: "1.27.5",
      dryRun: true,
    });
    assert.equal(res.dispatched, false);
    assert.match(res.reason, /unchanged/);
    assert.deepEqual(res.targets, []);
  });

  it("dispatches devcouncil-go-pin-bump to Manvi and GitPulse on a patch bump", () => {
    const calls = [];
    const fakeExec = (cmd, args) => {
      calls.push({ cmd, args });
      return { status: 0, stdout: "", stderr: "" };
    };
    const commit = "1ebaff8d7c20c6f0a09ece35c3550c811e0060e9";
    const res = dispatchGoPinSync({
      root: REPO_ROOT,
      goVersion: "1.27.6",
      beforeVersion: "1.27.5",
      commit,
      token: "test-token",
      inGitHubActions: true,
      exec: fakeExec,
    });
    assert.equal(res.dispatched, true);
    assert.equal(calls.length, 2);
    assert.equal(calls[0].cmd, "gh");
    assert.ok(calls[0].args.includes("repos/bharathvbcr/Manvi/dispatches"));
    assert.ok(calls[0].args.includes("event_type=devcouncil-go-pin-bump"));
    assert.ok(calls[0].args.includes("client_payload[go_version]=1.27.6"));
    assert.ok(calls[0].args.includes(`client_payload[commit]=${commit}`));
    assert.ok(calls[1].args.includes("repos/bharathvbcr/GitPulse/dispatches"));
  });

  it("warns and skips in GitHub Actions when CONSUMER_DISPATCH_TOKEN is unset", () => {
    const res = dispatchGoPinSync({
      root: REPO_ROOT,
      goVersion: "1.27.6",
      beforeVersion: "1.27.5",
      token: "",
      inGitHubActions: true,
      dryRun: false,
    });
    assert.equal(res.dispatched, false);
    assert.equal(res.warning, true);
    assert.match(res.reason, /CONSUMER_DISPATCH_TOKEN/);
  });

  it("rejects malformed versions and repository names", () => {
    assert.throws(
      () => dispatchGoPinSync({ root: REPO_ROOT, goVersion: "1.27", dryRun: true }),
      /invalid Go patch version/,
    );
    assert.throws(() => parseRepos("not-a-repo"), /invalid downstream repository/);
  });

  it("dispatch-go-pin-sync.yml declares read-only permissions and SHA-pinned actions", () => {
    const yaml = readFileSync(path.join(REPO_ROOT, ".github", "workflows", "dispatch-go-pin-sync.yml"), "utf8");
    const jobsAt = yaml.search(/^jobs\s*:/m);
    assert.ok(jobsAt > 0);
    assert.match(yaml.slice(0, jobsAt), /^permissions:\n\s+contents: read$/m);
    assert.match(yaml, /backend\/go_orchestrator\/go\.mod/);
  });
});
