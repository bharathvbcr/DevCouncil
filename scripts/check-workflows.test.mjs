import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";
import {
  INSTALL_HINT,
  hasWorkflowLevelPermissions,
  interpret,
  membersOutOfScope,
  pipesCurlToShell,
  pullRequestTopologyFailures,
  readWorkflows,
  ROUTED_PR_WORKFLOWS,
  rustlabelGoldenMissing,
  tslabelGoldenMissing,
  triggersWorkflowCall,
  cargoStepsMissingLocked,
  cargoFeatures,
  featureOffConfigs,
  featureOffGaps,
  runBodies,
  secretGuardsAfterPublish,
  structuralFailures,
  testsupportPathsMissing,
  supplyChainFailures,
  npmPackagesByName,
  testedPackages,
  triggerPaths,
  workflowsMissingConcurrency,
  workflowsWithSplitConcurrency,
  unconditionalNonLinuxJobsOnPullRequest,
  gatedMatrixGroupsWithoutRunShape,
  rustCacheStepsWithoutSaveIf,
  workflowsNamingAChannel,
  workspaceMembers,
  workflowFiles,
  workflowsMissingPermissions,
} from "./check-workflows.mjs";

describe("check:workflows", () => {
  it("finds the repository's workflow files", () => {
    const files = workflowFiles(fileURLToPath(new URL("../.github/workflows", import.meta.url)));
    assert.ok(files.includes("ci.yml"));
    assert.ok(files.includes("release.yml"));
    assert.ok(files.includes("npm-publish.yml"));
    assert.ok(files.includes("rust.yml"));
    assert.ok(files.includes("analysis-plane.yml"));
  });

  it("reports a missing directory as empty rather than throwing", () => {
    assert.deepEqual(workflowFiles("/nonexistent/workflows"), []);
  });

  it("separates 'actionlint is absent' from 'workflows are faulty'", () => {
    const enoent = Object.assign(new Error("spawn actionlint ENOENT"), { code: "ENOENT" });
    assert.deepEqual(interpret({ status: null, error: enoent }), { code: 2, message: INSTALL_HINT });
    assert.equal(interpret({ status: 1 }).code, 1);
    assert.deepEqual(interpret({ status: 0 }), { code: 0, message: null });
  });

  it("treats actionlint's own failure codes as a check that could not run", () => {
    assert.equal(interpret({ status: 2 }).code, 2);
    assert.equal(interpret({ status: 3 }).code, 2);
  });

  it("requires a workflow-level permissions block so GITHUB_TOKEN is fail-closed", () => {
    assert.equal(hasWorkflowLevelPermissions("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n"), false);
    assert.equal(
      hasWorkflowLevelPermissions(
        "on: push\npermissions:\n  contents: read\njobs:\n  a:\n    runs-on: ubuntu-latest\n",
      ),
      true,
    );
    assert.equal(
      hasWorkflowLevelPermissions("on: push\njobs:\n  a:\n    permissions:\n      contents: read\n"),
      false,
    );

    const dir = fileURLToPath(new URL("../.github/workflows", import.meta.url));
    assert.deepEqual(workflowsMissingPermissions(dir), []);
  });

  it("builds the Go host only after the Gusset sibling and staticlib exist", () => {
    const root = fileURLToPath(new URL("../.github/workflows", import.meta.url));
    const uses = (name) =>
      readFileSync(path.join(root, name), "utf8")
        .split("\n")
        .filter((line) => line.includes("./.github/actions/setup-gusset")).length;
    // One step per job that compiles the host. Dropping a call site puts
    // `replacement directory ../../../gusset does not exist` back on the tag.
    assert.equal(uses("ci.yml"), 2);
    assert.equal(uses("analysis-plane.yml"), 3);
    // verify.sh gates, embedder shape, and the static musl host.
    assert.equal(uses("rust.yml"), 3);
    assert.equal(uses("codeql.yml"), 1);
  });

  it("pins release actions and keeps contents write off pull_request jobs", () => {
    const source = readFileSync(
      fileURLToPath(new URL("../.github/workflows/release.yml", import.meta.url)),
      "utf8",
    );
    const head = source.slice(0, source.search(/^jobs\s*:/m));
    assert.match(head, /"contents": "read"/);
    assert.doesNotMatch(head, /"contents": "write"/);
    for (const ref of [
      "actions/checkout@v7",
      "actions/setup-node@v7",
      "actions/setup-go@v7",
      "actions/upload-artifact@v7",
      "actions/download-artifact@v8",
    ]) {
      assert.equal(source.includes(`uses: ${ref}\n`) || source.includes(`uses: ${ref} `), false, ref);
    }
    const pins = {
      "actions/checkout": "3d3c42e5aac5ba805825da76410c181273ba90b1 # v7",
      "actions/setup-node": "8fccf151e3ba8038c300f83b40c8fd1e94f9c5ce # v7",
      "actions/setup-go": "d8cbb8045d7f43706b9177cceb36c1f91a6644d5 # v7.1.0",
      "actions/upload-artifact": "cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7",
      "actions/download-artifact": "9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8",
    };
    for (const [action, pin] of Object.entries(pins)) {
      assert.ok(source.includes(`uses: ${action}@${pin}`), action);
    }
    const job = (name) => {
      const matched = source.match(new RegExp(`\\n  ${name}:\\n([\\s\\S]*?)(?=\\n  [a-z0-9-]+:\\n|$)`));
      assert.ok(matched, name);
      return matched[1];
    };
    for (const name of ["identity", "ci-gate", "plan", "build-local-artifacts", "build-global-artifacts", "verify-standalone-bundles", "announce"]) {
      assert.match(job(name), /"contents": "read"/, name);
      assert.doesNotMatch(job(name), /"contents": "write"/, name);
    }
    assert.match(job("ci-gate"), /"actions": "read"/, "ci-gate must grant actions: read");
    assert.doesNotMatch(head, /"actions": "read"/, "workflow-level permissions must not grant actions: read");
    for (const name of ["create-release", "host"]) {
      assert.match(job(name), /"contents": "write"/, name);
    }
    assert.ok(source.includes("workflow_dispatch:"), "release.yml must support workflow_dispatch dry-run");
    assert.ok(!source.includes("store schema 30"), "release.yml must not hardcode store schema 30");
    assert.ok(!source.includes("(schema 30)"), "release.yml must not hardcode schema 30 in step names");
    assert.ok(source.includes("protocols/schema-versions/v1.json"), "release.yml must read schema version from protocols/schema-versions/v1.json");
    assert.ok(source.includes("persist-credentials: false"));
    assert.ok(source.includes("dist host --steps=create"));
    assert.ok(source.includes('dist host --steps=upload --steps=release --tag="$DIST_TAG"'));
  });

  it("invokes the archive gate before publishing, including the Windows zip", () => {
    const source = readFileSync(
      fileURLToPath(new URL("../.github/workflows/release.yml", import.meta.url)),
      "utf8",
    );
    const artifactChecks = source.split("\n").filter((line) => line.includes("./cmd/dcrelease --artifacts"));
    assert.ok(
      artifactChecks.length >= 2,
      "release.yml must run the archive gate before cargo-dist publish and again after the flattened download",
    );
  });

  it("signs the sidecar manifest before dist host and fails closed when the signing secret is unset", () => {
    const source = readFileSync(
      fileURLToPath(new URL("../.github/workflows/release.yml", import.meta.url)),
      "utf8",
    );
    const manifestStepIdx = source.indexOf("Generate and sign Waylode sidecar release manifest");
    const distHostIdx = source.indexOf('dist host --steps=upload --steps=release --tag="$DIST_TAG"');
    assert.ok(manifestStepIdx !== -1, "release.yml must include the sidecar manifest signing step");
    assert.ok(distHostIdx !== -1, "release.yml must include the dist host publish step");
    assert.ok(
      manifestStepIdx < distHostIdx,
      "sidecar manifest signing must run before dist host publishes the release",
    );
    const manifestBlock = source.slice(manifestStepIdx, distHostIdx);
    assert.match(
      manifestBlock,
      /if \[\[ -z "\$\{WAYLODE_RELEASE_MANIFEST_SIGNING_KEY:-\}" \]\]; then[\s\S]*?exit 1/,
      "release.yml must fail closed when WAYLODE_RELEASE_MANIFEST_SIGNING_KEY is unset on real publishes",
    );
  });

  describe("a secret that a release needs", () => {
    const job = (...steps) => "on: push\njobs:\n  host:\n    steps:\n" + steps.join("");
    const publish = (command) => `      - run: |\n          set -euo pipefail\n          ${command}\n`;
    const guard = (...lines) =>
      "      - env:\n          KEY: ${{ secrets.SIGNING_KEY }}\n          HAS_KEY: ${{ secrets.SIGNING_KEY != '' }}\n          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n" +
      `        run: |\n${lines.map((l) => `          ${l}\n`).join("")}`;
    const flags = (...steps) => secretGuardsAfterPublish({ "a.yml": job(...steps) }).length === 1;
    const release = publish('dist host --steps=upload --steps=release --tag="$DIST_TAG" > dist-manifest.json');
    const empty = guard('if [[ -z "${KEY:-}" ]]; then', '  echo "::error::KEY is required" >&2', "  exit 1", "fi");

    it("must be checked before the job publishes, not after (#673)", () => {
      assert.equal(flags(release, empty), true);
      assert.equal(flags(empty, release), false);
      // Another job's publish is another job's order.
      assert.deepEqual(secretGuardsAfterPublish({ "a.yml": job(release) + "  sign:\n    steps:\n" + empty }), []);
      assert.deepEqual(secretGuardsAfterPublish(readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)))), []);
    });

    it("is found after every command that publishes, and after nothing else", () => {
      for (const command of ["gh release create v1 a.zip", "npm publish --access public", "npm --silent publish", "cargo publish -p a", "if ! npm publish; then exit 1; fi", "dist host --steps release", "dist host \\\n            --steps=release"]) {
        assert.equal(flags(publish(command), empty), true, command);
      }
      for (const command of ["dist host --steps=create", "npm publish --dry-run", "npm run publish", "gh release view v1", "# npm publish", 'echo "then npm publish"', "npm pack"]) {
        assert.equal(flags(publish(command), empty), false, command);
      }
    });

    it("counts each way to fail on an empty secret, and not a skip or an unrelated failure", () => {
      for (const lines of [
        ['if [ "$HAS_KEY" != "true" ]; then exit 1; fi'],
        ['[ -n "$KEY" ] || exit 1'],
        ['[[ -z "$KEY" ]] && { echo missing; exit 1; }'],
        [': "${KEY:?is required}"'],
        ['if [ -n "$KEY" ]; then', "  sign", "else", "  exit 1", "fi"],
      ]) {
        assert.equal(flags(release, guard(...lines)), true, lines.join("; "));
      }
      for (const lines of [
        ['if [ -z "$KEY" ]; then', "  echo skipped", "  exit 0", "fi"],
        ['if [ -n "$KEY" ]; then', "  exit 1", "fi"],
        ['if [ -z "$KEY" ]; then echo skipped; fi', "[ -s out.json ] || exit 1"],
        ['if [ -z "$GH_TOKEN" ]; then exit 1; fi'],
        ["if [ ! -s out.json ]; then", "  exit 1", "fi"],
      ]) {
        assert.equal(flags(release, guard(...lines)), false, lines.join("; "));
      }
    });

    it("is checked first by release.yml and by npm-publish.yml, which starts on the same tag", () => {
      const workflow = (name) => readFileSync(fileURLToPath(new URL(`../.github/workflows/${name}`, import.meta.url)), "utf8");
      const step = (yaml, jobName) => {
        const block = yaml.slice(yaml.indexOf(`\n  ${jobName}:\n`));
        const first = block.slice(block.indexOf("    steps:\n"));
        return first.slice(first.indexOf("- name:"), first.indexOf("- name: ", first.indexOf("- name:") + 1)).split("- uses:")[0];
      };
      const early = step(workflow("release.yml"), "identity");
      const npm = step(workflow("npm-publish.yml"), "publish");
      assert.match(early, /if: \$\{\{ github\.event_name != 'pull_request' \}\}/, "a tag push and a dry run both check it");
      assert.doesNotMatch(npm, /\bif: /);
      for (const text of [early, npm]) {
        assert.match(text, /SIGNING_KEY_IS_SET: \$\{\{ secrets\.WAYLODE_RELEASE_MANIFEST_SIGNING_KEY != '' \}\}/);
        // Presence only: the value itself never reaches the step.
        assert.doesNotMatch(text, /secrets\.\w+ \}\}/);
        const [body] = runBodies(text);
        const run = (value) => spawnSync("bash", ["-e", "-c", body], { encoding: "utf8", env: { ...process.env, SIGNING_KEY_IS_SET: value } });
        assert.equal(run("true").status, 0);
        assert.equal(run("false").status, 1);
        assert.match(run("false").stdout, /WAYLODE_RELEASE_MANIFEST_SIGNING_KEY secret is not set/);
        assert.equal(run("").status, 1, "an unknown state is not a pass");
      }
    });
  });

  describe("feature-off compile jobs", () => {
    const root = fileURLToPath(new URL("..", import.meta.url));
    const workflow = (name) => readFileSync(path.join(root, ".github", "workflows", name), "utf8");
    const loop = (words, command = 'cargo check --locked -p "$c" --no-default-features --all-targets') =>
      `jobs:\n  t:\n    env:\n      CRATE_CONFIGS: >-\n        ${words}\n    steps:\n      - run: |\n          for c in $CRATE_CONFIGS; do\n            ${command}\n          done\n`;
    const plain = { name: "a", manifest: '[package]\nname = "a"\n' };
    const featured = { name: "b", manifest: '[features]\ndefault = ["parse"]\nparse = [\n  "dep:x", # why\n]\n\n[dependencies]\nc = ["no"]\n' };

    it("name every workspace member, so a new crate cannot be forgotten", () => {
      const both = [plain, featured];
      assert.deepEqual(featureOffGaps(both, { compile: loop("a b"), rust: loop("b") }), []);
      const planted = featureOffGaps([...both, { name: "planted", manifest: "" }], { compile: loop("a b"), rust: loop("b") });
      assert.equal(planted.length, 1);
      assert.match(planted[0], /compile\.yml never compiles workspace member planted/);
      assert.match(featureOffGaps(both, { compile: loop("a b"), rust: loop("a") }).join(), /rust\.yml never tests b/);
      // A missing workflow, a commented list, or a loop that checks another shape covers nothing.
      assert.equal(featureOffGaps(both, { compile: "", rust: loop("b") }).length, 2);
      assert.equal(featureOffConfigs(loop("a b").replace("CRATE_CONFIGS: >-", "# CRATE_CONFIGS: >-")).size, 0);
      assert.equal(featureOffConfigs(loop("a b", 'cargo check --workspace')).size, 0);
    });

    it("need an entry for a feature that default does not turn on", () => {
      const schema = { name: "b", manifest: '[features]\ndefault = ["parse"]\nparse = []\nschema = ["dep:s"]\n' };
      assert.match(featureOffGaps([schema], { compile: loop("b"), rust: loop("b") }).join(), /add b\+schema to CRATE_CONFIGS/);
      assert.deepEqual(featureOffGaps([schema], { compile: loop("b b+schema"), rust: loop("b") }), []);
      assert.deepEqual([...cargoFeatures(featured.manifest)], [["default", ["parse"]], ["parse", ["dep:x"]]]);
    });

    it("cover this repository, dc-breaking-check included", () => {
      const members = workspaceMembers(path.join(root, "rust"));
      assert.deepEqual(featureOffGaps(members, { compile: workflow("compile.yml"), rust: workflow("rust.yml") }), []);
      assert.ok(featureOffConfigs(workflow("rust.yml")).has("dc-breaking-check"));
    });

    // Runs the workflows' own shell with a stub cargo and go, so what is held is
    // what the steps do and not how they are spelled.
    const runStep = (yaml, marker, env) => {
      const body = runBodies(yaml).find((b) => b.includes(marker));
      assert.ok(body, `no run step contains ${marker}`);
      const tmp = mkdtempSync(path.join(os.tmpdir(), "compile-loop-"));
      try {
        const bin = path.join(tmp, "bin");
        mkdirSync(bin);
        const stub = `#!/usr/bin/env bash
echo "$(basename "$0") GOOS=\${GOOS:-} CGO=\${CGO_ENABLED:-} $*" >> "$CALLS"
if [[ "$1" == list && "$BREAK" == list ]]; then exit 1; fi
if [[ "$1" == list ]]; then printf '%s\\n' m/cmd/devcouncil m/cmd/devcouncil-app m/gussetfn m/policy; exit 0; fi
[[ "\${GOOS:-} $* " != *$BREAK* ]]
`;
        for (const tool of ["cargo", "go"]) writeFileSync(path.join(bin, tool), stub, { mode: 0o755 });
        const calls = path.join(tmp, "calls");
        const result = spawnSync("bash", ["-e", "-c", body], {
          encoding: "utf8",
          env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, RUNNER_TEMP: tmp, CALLS: calls, ...env },
        });
        return { status: result.status, calls: existsSync(calls) ? readFileSync(calls, "utf8") : "" };
      } finally {
        rmSync(tmp, { recursive: true, force: true });
      }
    };
    const crates = { CRATE_CONFIGS: "devmap-extract devmap-resolve devmap-analyze", BREAK: "-p\\ devmap-extract\\ " };

    it("go on to the other crates after one fails, checks before tests", () => {
      const rust = workflow("rust.yml");
      for (const [yaml, marker] of [
        [rust, "--no-default-features --all-targets"],
        [rust, "cargo test --locked -p \"$crate\" --no-default-features"],
        [workflow("compile.yml"), "--no-default-features --all-targets"],
      ]) {
        const { status, calls } = runStep(yaml, marker, crates);
        assert.equal(status, 1, "one failed crate fails the step");
        for (const crate of ["devmap-extract", "devmap-resolve", "devmap-analyze"]) assert.ok(calls.includes(`-p ${crate} `), `${marker}: ${crate} was never reached`);
        assert.equal(/\bcheck\b/.test(calls) && /\btest\b/.test(calls), false, "a check and a test must not share a step");
      }
      const at = (marker) => rust.indexOf(marker);
      assert.ok(at("- name: Check every crate feature-off") < at("- name: Test every crate feature-off"));
      assert.match(rust, /- name: Test every crate feature-off\n {8}if: \$\{\{ !cancelled\(\) \}\}/);
      assert.equal(runStep(workflow("compile.yml"), "--no-default-features --all-targets", { ...crates, BREAK: "nothing" }).status, 0);
    });

    it("vet Go for all three systems, and only darwin leaves the Gusset packages out", () => {
      const yaml = workflow("compile.yml");
      const list = /GOOS_LIST: (.*)$/m.exec(yaml)?.[1];
      assert.equal(list, "linux windows darwin");
      const { status, calls } = runStep(yaml, "go vet $packages", { GOOS_LIST: list, BREAK: "linux" });
      assert.equal(status, 1);
      assert.match(calls, /GOOS=linux CGO=1 vet \.\/\.\.\.\n/);
      assert.match(calls, /GOOS=windows CGO=0 vet \.\/\.\.\.\n/);
      assert.match(calls, /GOOS=darwin CGO=0 vet m\/cmd\/devcouncil-app m\/policy\n/);
      // A package list that could not be read is a failure, not an empty one.
      assert.equal(runStep(yaml, "go vet $packages", { GOOS_LIST: "darwin", BREAK: "nothing" }).status, 0);
      assert.equal(runStep(yaml, "go vet $packages", { GOOS_LIST: "darwin", BREAK: "list" }).status, 1);
    });

    it("name each configuration that failed or was never reached", () => {
      const tmp = mkdtempSync(path.join(os.tmpdir(), "report-configs-"));
      try {
        const results = path.join(tmp, "results");
        const summary = path.join(tmp, "summary");
        const report = (...args) =>
          spawnSync("bash", [path.join(root, "scripts", "report-configs.sh"), ...args], { encoding: "utf8", env: { ...process.env, GITHUB_STEP_SUMMARY: summary } });
        writeFileSync(results, "ok a\nfailed a-b\n");
        const mixed = report("check", results, "a", "a-b", "c");
        assert.equal(mixed.status, 1);
        assert.match(mixed.stdout, /^ok {7}a$/m);
        assert.match(mixed.stdout, /^FAILED {3}a-b$/m);
        assert.match(mixed.stdout, /^NOT RUN {2}c$/m);
        assert.match(readFileSync(summary, "utf8"), /NOT RUN {2}c/);
        assert.equal(report("check", results, "a").status, 0);
        const none = report("check", path.join(tmp, "absent"), "a", "c");
        assert.equal(none.status, 1);
        assert.equal(none.stdout.match(/^NOT RUN/gm)?.length, 2);
        assert.equal(report("check", results).status, 2, "nothing named is not a pass");
      } finally {
        rmSync(tmp, { recursive: true, force: true });
      }
    });
  });

  describe("pull_request ci-router topology", () => {
    const validRouter = `name: ci-router
on:
  pull_request:
permissions:
  contents: read
concurrency:
  group: ci-router-\${{ github.ref }}
  cancel-in-progress: true
jobs:
  detect-changes:
    runs-on: ubuntu-latest
    outputs:
      rust_kernel: \${{ steps.classify.outputs.rust_kernel }}
      analysis_plane: \${{ steps.classify.outputs.analysis_plane }}
      go_orchestrator: \${{ steps.classify.outputs.go_orchestrator }}
      npm_packaging: \${{ steps.classify.outputs.npm_packaging }}
      release_files: \${{ steps.classify.outputs.release_files }}
      docs_only: \${{ steps.classify.outputs.docs_only }}
    steps:
      - id: classify
        run: echo rust/testsupport/
  build-shared-binaries:
    runs-on: ubuntu-latest
    steps:
      - run: |
          cargo build --locked -p devmap-cli --bin devmap
          cargo build --locked -p dc-verify --bin dcverify -p dc-store --bin dcstore -p dc-grep --bin dcgrep
          go build -o devcouncil ./cmd/devcouncil
  gate:
    if: always()
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
`;
    const reusable = (extra = "") => `on:\n  workflow_call:\n  push:\n    branches: [main]\n${extra}jobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n`;

    it("accepts a single ci-router.yml with reusable routed workflows", () => {
      const wfs = {
        "ci-router.yml": validRouter,
        ...Object.fromEntries(ROUTED_PR_WORKFLOWS.map((name) => [name, reusable()])),
      };
      assert.deepEqual(pullRequestTopologyFailures(wfs), []);
    });

    it("fails when multiple pull_request workflows duplicate cargo or go builds", () => {
      const dup = {
        "ci-router.yml": validRouter,
        "rust.yml": "on:\n  pull_request:\njobs:\n  t:\n    steps:\n      - run: cargo test --locked --workspace\n",
        "compile.yml": "on:\n  pull_request:\njobs:\n  t:\n    steps:\n      - run: go vet ./...\n",
      };
      const failures = pullRequestTopologyFailures(dup);
      assert.ok(failures.some((f) => f.includes("rust.yml: must not trigger directly on pull_request")), JSON.stringify(failures));
      assert.ok(failures.some((f) => f.includes("multiple pull_request workflows invoke cargo")), JSON.stringify(failures));
      assert.ok(failures.some((f) => f.includes("multiple pull_request workflows invoke go")), JSON.stringify(failures));
    });

    it("fails when ci-router.yml is missing, filters pull_request, requests write permissions, or routes pr-gate.yml", () => {
      assert.ok(pullRequestTopologyFailures({}).some((f) => f.includes("missing .github/workflows/ci-router.yml")));
      const filtered = validRouter.replace("  pull_request:\n", "  pull_request:\n    paths:\n      - rust/**\n");
      assert.ok(pullRequestTopologyFailures({ "ci-router.yml": filtered }).some((f) => f.includes("unfiltered pull_request")));
      const writable = validRouter.replace("  contents: read", "  contents: read\n  pull-requests: write");
      assert.ok(pullRequestTopologyFailures({ "ci-router.yml": writable }).some((f) => f.includes("must not request write permissions")));
      const routesPrGate = validRouter + "  bad:\n    uses: ./.github/workflows/pr-gate.yml\n";
      assert.ok(pullRequestTopologyFailures({ "ci-router.yml": routesPrGate }).some((f) => f.includes("pr-gate.yml")));
    });

    it("detects workflow_call in block and flow forms", () => {
      assert.equal(triggersWorkflowCall("on:\n  workflow_call:\njobs: {}\n"), true);
      assert.equal(triggersWorkflowCall("on: [push, workflow_call]\njobs: {}\n"), true);
      assert.equal(triggersWorkflowCall("on:\n  pull_request:\njobs: {}\n"), false);
    });

    it("classifies Rust kernel, docs-only, npm packaging, and testsupport paths accurately in ci-router.yml", () => {
      const router = readFileSync(fileURLToPath(new URL("../.github/workflows/ci-router.yml", import.meta.url)), "utf8");
      const classifyBody = runBodies(router).find((b) => b.includes("CHANGED_FILES_OVERRIDE"));
      assert.ok(classifyBody, "ci-router.yml classify step not found");
      const runClassify = (files) => {
        const tmp = mkdtempSync(path.join(os.tmpdir(), "dc-router-"));
        try {
          const outFile = path.join(tmp, "out");
          writeFileSync(outFile, "");
          const res = spawnSync("bash", ["-e", "-c", classifyBody], {
            encoding: "utf8",
            env: {
              ...process.env,
              GITHUB_OUTPUT: outFile,
              CHANGED_FILES_OVERRIDE: files.join("\n"),
              BASE_SHA: "0".repeat(40),
              HEAD_SHA: "1".repeat(40),
            },
          });
          assert.equal(res.status, 0, res.stdout + res.stderr);
          return Object.fromEntries(
            readFileSync(outFile, "utf8")
              .trim()
              .split("\n")
              .filter(Boolean)
              .map((line) => line.split("=")),
          );
        } finally {
          rmSync(tmp, { recursive: true, force: true });
        }
      };

      const rustKernel = runClassify(["rust/devmap-resolve/src/lib.rs"]);
      assert.equal(rustKernel.rust_kernel, "true");
      assert.equal(rustKernel.analysis_plane, "true");
      assert.equal(rustKernel.go_orchestrator, "false");
      assert.equal(rustKernel.npm_packaging, "false");
      assert.equal(rustKernel.release_files, "false");
      assert.equal(rustKernel.docs_only, "false");

      const docsOnly = runClassify(["README.md", "docs/architecture.md"]);
      assert.equal(docsOnly.docs_only, "true");
      assert.equal(docsOnly.rust_kernel, "false");
      assert.equal(docsOnly.analysis_plane, "false");
      assert.equal(docsOnly.go_orchestrator, "false");
      assert.equal(docsOnly.npm_packaging, "false");

      const testsupport = runClassify(["README.md", "rust/testsupport/restriction.rs"]);
      assert.equal(testsupport.docs_only, "false");
      assert.equal(testsupport.rust_kernel, "true");

      const npmOnly = runClassify(["bin/devcouncil.js"]);
      assert.equal(npmOnly.npm_packaging, "true");
      assert.equal(npmOnly.rust_kernel, "false");
      assert.equal(npmOnly.docs_only, "false");
    });

    it("aggregates router gate results: passes with skipped jobs and fails on failure or cancellation", () => {
      const router = readFileSync(fileURLToPath(new URL("../.github/workflows/ci-router.yml", import.meta.url)), "utf8");
      const gateBody = runBodies(router).find((b) => b.includes("RESULT_DETECT_CHANGES"));
      assert.ok(gateBody, "ci-router.yml gate step not found");
      const baseEnv = {
        RESULT_DETECT_CHANGES: "success",
        RESULT_DOCS_CHECKS: "skipped",
        RESULT_BUILD_SHARED_BINARIES: "success",
        RESULT_CI: "success",
        RESULT_COMPILE: "success",
        RESULT_RUST: "success",
        RESULT_ANALYSIS_PLANE: "skipped",
        RESULT_SELECTED_TESTS: "success",
        RESULT_CONSUMER_COMPAT: "success",
        RESULT_NPM_PUBLISH: "skipped",
      };
      const runGate = (overrides = {}) =>
        spawnSync("bash", ["-e", "-c", gateBody], {
          encoding: "utf8",
          env: { ...process.env, ...baseEnv, ...overrides },
        });
      assert.equal(runGate().status, 0);
      assert.equal(
        runGate({
          RESULT_DOCS_CHECKS: "success",
          RESULT_BUILD_SHARED_BINARIES: "skipped",
          RESULT_CI: "skipped",
          RESULT_COMPILE: "skipped",
          RESULT_RUST: "skipped",
          RESULT_SELECTED_TESTS: "skipped",
          RESULT_CONSUMER_COMPAT: "skipped",
        }).status,
        0,
        "docs-only run with skipped code workflows must pass gate",
      );
      assert.equal(runGate({ RESULT_RUST: "failure" }).status, 1, "failed reusable workflow must fail gate");
      assert.equal(runGate({ RESULT_CI: "cancelled" }).status, 1, "cancelled reusable workflow must fail gate");
      assert.equal(runGate({ RESULT_DETECT_CHANGES: "failure" }).status, 1, "failed detect-changes must fail gate");
    });
  });

  it("passes the structural checks on this repository", () => {
    assert.deepEqual(structuralFailures(fileURLToPath(new URL("..", import.meta.url))), []);
  });

  describe("workspace scope", () => {
    const members = [
      { dir: "devmap-a", name: "devmap-a" },
      { dir: "dc-b", name: "dc-b" },
    ];
    const rust = `on:
  push:
    paths:
      - "rust/devmap-*/**"
jobs:
  t:
    steps:
      - run: cargo test --workspace --exclude dc-b --no-fail-fast
`;

    it("flags a member no workflow names or triggers on", () => {
      const out = membersOutOfScope(members, { "rust.yml": rust });
      assert.deepEqual(out.map((m) => m.name), ["dc-b"]);
      assert.equal(out[0].tested, false);
    });

    it("flags a planted crate that is tested by --workspace but outside every paths filter", () => {
      const planted = [...members, { dir: "planted", name: "planted" }];
      const out = membersOutOfScope(planted, { "rust.yml": rust });
      assert.deepEqual(out.map((m) => m.name).sort(), ["dc-b", "planted"]);
      assert.equal(out.find((m) => m.name === "planted").tested, true);
    });

    it("accepts a member another workflow triggers on and names with -p", () => {
      const analysis = `on:
  push:
    paths:
      - "rust/**"
jobs:
  t:
    steps:
      - run: cargo test -p dc-b --no-fail-fast
`;
      assert.deepEqual(membersOutOfScope(members, { "rust.yml": rust, "analysis-plane.yml": analysis }), []);
    });

    it("reads -p, a for-loop list, line continuations and ignores comments", () => {
      const names = ["a", "b", "c", "d"];
      const yaml = `jobs:
  t:
    steps:
      # cargo test -p d
      - run: |
          for crate in a b; do
            cargo test -p "$crate"
          done
          cargo test -p c \
            --no-fail-fast
          cargo test -p d --test only_one
`;
      assert.deepEqual([...testedPackages(yaml, names)].sort(), ["a", "b", "c"]);
    });

    it("treats a workflow with no paths filter as covering every path", () => {
      assert.equal(triggerPaths("on:\n  push:\n    branches: [main]\njobs:\n"), "all");
    });

    it("lists this repository's real members", () => {
      const rustDir = fileURLToPath(new URL("../rust", import.meta.url));
      const names = workspaceMembers(rustDir).map((m) => m.name);
      assert.ok(names.includes("dc-regress"));
      assert.ok(names.includes("devmap-soak"));
    });
  });

  it("refuses a workflow that names a Rust channel, or has no concurrency group", () => {
    assert.deepEqual(
      workflowsNamingAChannel({
        "a.yml": "jobs:\n  t:\n    steps:\n      - uses: dtolnay/rust-toolchain@stable\n",
        "b.yml": "jobs:\n  t:\n    steps:\n      - uses: ./.github/actions/setup-rust\n",
      }),
      ["a.yml"],
    );
    assert.deepEqual(
      workflowsMissingConcurrency({
        "a.yml": "on: push\njobs:\n  t: {}\n",
        "b.yml": "on: push\nconcurrency:\n  group: g\njobs:\n  t: {}\n",
      }),
      ["a.yml"],
    );
    const real = readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)));
    assert.deepEqual(workflowsNamingAChannel(real), []);
    assert.deepEqual(workflowsMissingConcurrency(real), []);
  });

  it("requires one concurrency group for a workflow's push and pull_request runs on a branch", () => {
    const wf = (on, group) => `on:\n${on}\nconcurrency:\n  group: ${group}\n  cancel-in-progress: true\njobs:\n  t: {}\n`;
    const both = "  push:\n    paths:\n      - rust/**\n  pull_request:";
    const shared = "${{ github.workflow }}-${{ github.head_ref && format('refs/heads/{0}', github.head_ref) || github.ref }}";
    const byRef = "${{ github.workflow }}-${{ github.ref }}";
    // The bare branch name puts a branch and a same-named tag in one group, so a
    // branch push could cancel a release run; the group keeps the refs/heads/ prefix.
    const byName = "${{ github.workflow }}-${{ github.head_ref || github.ref_name }}";
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf(both, byRef) }), ["a.yml"]);
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf(both, byName) }), ["a.yml"]);
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf(both, shared) }), []);
    // A push filter of every branch, written as branches, is the same shape.
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf('  push:\n    branches: ["**"]\n  pull_request:', byRef) }), ["a.yml"]);
    // Runs that cannot share a ref need no shared group: main only, tags only, or no push.
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf('  push:\n    branches: ["main"]\n  pull_request:', byRef) }), []);
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf("  push:\n    tags:\n      - 'v*'\n  pull_request:", byRef) }), []);
    assert.deepEqual(workflowsWithSplitConcurrency({ "a.yml": wf("  pull_request:", byRef) }), []);
    assert.deepEqual(workflowsWithSplitConcurrency(readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)))), []);
  });

  it("requires every rust-cache step to say whether it saves", () => {
    const pin = "Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6 # v2.9.2";
    const on = "on:\n  push:\njobs:\n";
    const bare = `${on}  t:\n    steps:\n      - uses: ${pin}\n        with:\n          cache-on-failure: true\n`;
    const saving = `${on}  t:\n    steps:\n      - uses: ${pin}\n        with:\n          save-if: \${{ github.ref == 'refs/heads/main' }}\n      - uses: ${pin}\n        with:\n          # save-if: commented out\n          cache-on-failure: true\n`;
    assert.deepEqual(rustCacheStepsWithoutSaveIf({ "a.yml": bare }), ["a.yml:6"]);
    assert.deepEqual(rustCacheStepsWithoutSaveIf({ "a.yml": `${on}  t:\n    steps:\n      - uses: ${pin}\n` }), ["a.yml:6"]);
    assert.deepEqual(rustCacheStepsWithoutSaveIf({ "a.yml": saving }), ["a.yml:9"]);
    // A workflow that never runs on a branch push is not examined.
    assert.deepEqual(rustCacheStepsWithoutSaveIf({ "a.yml": bare.replace("push:", "schedule:") }), []);
    assert.deepEqual(rustCacheStepsWithoutSaveIf(readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)))), []);
  });

  it("keeps macOS and Windows runners off pull_request unless a job's condition or matrix gates them", () => {
    const real = readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)));
    const gate = "github.event_name == 'schedule' || github.ref == 'refs/heads/main'";
    const wf = (job) => "on:\n  pull_request:\njobs:\n  j:\n" + job;
    const only = (job) => unconditionalNonLinuxJobsOnPullRequest({ "a.yml": wf(job) });
    assert.deepEqual(only("    runs-on: macos-15\n"), ["a.yml:j"]);
    assert.deepEqual(only("    runs-on: windows-latest\n"), ["a.yml:j"]);
    assert.deepEqual(only("    runs-on: ubuntu-latest\n"), []);
    assert.deepEqual(only("    runs-on: [self-hosted, windows-latest]\n"), ["a.yml:j"]);
    assert.deepEqual(only("    if: ${{ " + gate + " }}\n    runs-on: windows-latest\n"), []);
    assert.deepEqual(only("    if: ${{ github.event_name == 'push' }}\n    runs-on: windows-latest\n"), ["a.yml:j"]);
    assert.deepEqual(only("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest, macos-15]\n"), ["a.yml:j"]);
    assert.deepEqual(only("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n"), []);
    assert.deepEqual(
      only("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: ${{ fromJSON(" + gate + " && '[\"ubuntu-latest\",\"macos-15\"]' || '[\"ubuntu-latest\"]') }}\n"),
      [],
    );
    assert.deepEqual(
      only("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: ${{ fromJSON('[\"ubuntu-latest\",\"macos-15\"]') }}\n"),
      ["a.yml:j"],
    );
    // A workflow with no pull_request trigger is out of scope.
    assert.deepEqual(unconditionalNonLinuxJobsOnPullRequest({ "a.yml": "on: push\njobs:\n  j:\n    runs-on: macos-15\n" }), []);
    assert.deepEqual(unconditionalNonLinuxJobsOnPullRequest({ "rust.yml": real["rust.yml"], "analysis-plane.yml": real["analysis-plane.yml"] }), []);
    // Naming schedule is not gating on it: != 'schedule' still runs macOS on every PR.
    assert.deepEqual(only("    if: github.event_name != 'schedule'\n    runs-on: macos-15\n"), ["a.yml:j"]);
  });

  it("keeps a gated workflow's Linux-only, full-matrix and nightly runs in different concurrency groups", () => {
    const gated = "${{ fromJSON((github.event_name == 'schedule' || github.ref == 'refs/heads/main') && '[\"ubuntu-latest\",\"macos-15\"]' || '[\"ubuntu-latest\"]') }}";
    const wf = (group) => `on:\n  push:\n  pull_request:\n  schedule:\n    - cron: "1 1 * * *"\nconcurrency:\n  group: ${group}\njobs:\n  t:\n    runs-on: \${{ matrix.os }}\n    strategy:\n      matrix:\n        os: ${gated}\n`;
    const branchOnly = "${{ github.workflow }}-${{ github.head_ref && format('refs/heads/{0}', github.head_ref) || github.ref }}";
    // A PR run (Linux only) and a train/main push run (full matrix) of one branch shared a group,
    // so whichever started second cancelled the other; a push to main cancelled the nightly.
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": wf(branchOnly) }), ["a.yml"]);
    const shaped = branchOnly + "-${{ github.event_name == 'schedule' && 'nightly' || ((github.event_name == 'workflow_dispatch' || github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/heads/train/')) && 'full' || 'linux') }}";
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": wf(shaped) }), []);
    // A job env that switches the run's shape on the event is gated the same way
    // (selected-tests.yml: the selection alone on a PR, then the full suite on main).
    const envGated = (group) => `on:\n  push:\n  pull_request:\n  schedule:\n    - cron: "1 1 * * *"\nconcurrency:\n  group: ${group}\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      FULL_RUN: \${{ github.event_name == 'schedule' || github.ref == 'refs/heads/main' }}\n`;
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": envGated(branchOnly) }), ["a.yml"]);
    const selectedShape = shaped.replace("'linux'", "'selected'");
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": envGated(selectedShape) }), []);
    // Naming 'nightly' and 'full' without a pull-request shape is not enough.
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": envGated(shaped.replace("'linux'", "'other'")) }), ["a.yml"]);
    // A workflow without a gated matrix is not examined.
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape({ "a.yml": "on: push\nconcurrency:\n  group: g\njobs:\n  t:\n    runs-on: ubuntu-latest\n" }), []);
    assert.deepEqual(gatedMatrixGroupsWithoutRunShape(readWorkflows(fileURLToPath(new URL("../.github/workflows", import.meta.url)))), []);
  });

  describe("testsupport path filter", () => {
    const covered = [
      "on:",
      "  push:",
      "    paths:",
      '      - "rust/devmap-*/**"',
      '      - "rust/testsupport/**"',
      "  pull_request:",
      "    paths:",
      '      - "rust/testsupport/**"',
      "jobs:",
      "  test: {}",
      "",
    ].join("\n");

    it("accepts a push and a pull_request filter that each match a nested testsupport path", () => {
      assert.deepEqual(testsupportPathsMissing(covered, "rust.yml"), []);
      const unfiltered = "on:\n  push:\n  pull_request:\njobs:\n  test: {}\n";
      assert.deepEqual(testsupportPathsMissing(unfiltered, "rust.yml"), []);
    });

    it("rejects a filter that names the file only in a comment, only on one event, or only after jobs", () => {
      const comment = covered.replace('      - "rust/testsupport/**"\n', '      # - "rust/testsupport/**"\n');
      assert.deepEqual(testsupportPathsMissing(comment, "rust.yml"), [
        "rust.yml: push paths do not match rust/testsupport/**",
      ]);
      const pushOnly = covered.replace(
        '      - "rust/testsupport/**"\njobs:',
        "jobs:",
      );
      assert.ok(
        testsupportPathsMissing(pushOnly, "rust.yml").some((line) => line.includes("pull_request")),
      );
      const afterJobs = [
        "on:",
        "  push:",
        "    paths:",
        '      - "rust/devmap-*/**"',
        "  pull_request:",
        "    paths:",
        '      - "rust/devmap-*/**"',
        "jobs:",
        '  test:\n    # - "rust/testsupport/**"',
        "",
      ].join("\n");
      const missed = testsupportPathsMissing(afterJobs, "rust.yml");
      assert.equal(missed.length, 2);
      assert.deepEqual(testsupportPathsMissing(covered.replace(/\n/g, "\r\n"), "rust.yml"), []);
      assert.deepEqual(
        testsupportPathsMissing(covered.replaceAll("rust/testsupport/**", "rust/testsupport/*"), "rust.yml"),
        [
          "rust.yml: push paths do not match rust/testsupport/**",
          "rust.yml: pull_request paths do not match rust/testsupport/**",
        ],
      );
    });

    it("rejects a missing label and an oversized workflow", () => {
      assert.throws(() => testsupportPathsMissing(covered, ""), TypeError);
      assert.throws(() => testsupportPathsMissing("x".repeat(2_000_001), "rust.yml"), RangeError);
    });
  });

  describe("cargo --locked", () => {
    const root = fileURLToPath(new URL("..", import.meta.url));

    it("rejects a build, test, check, or clippy line that omits --locked and accepts one that has it", () => {
      for (const verb of ["build", "test", "check", "clippy"]) {
        assert.deepEqual(cargoStepsMissingLocked(`cargo ${verb} --locked`, "f"), []);
        assert.deepEqual(cargoStepsMissingLocked(`cargo ${verb}`, "f"), [`f:1: cargo ${verb} omits --locked`]);
        assert.deepEqual(cargoStepsMissingLocked(`cargo ${verb} -- --locked`, "f"), [
          `f:1: cargo ${verb} omits --locked`,
        ]);
      }
    });

    it("requires --locked on the rust workflows and verify.sh", () => {
      const workflows = readWorkflows(path.join(root, ".github", "workflows"));
      const verify = readFileSync(path.join(root, "rust", "verify.sh"), "utf8");
      assert.deepEqual(
        [
          ...cargoStepsMissingLocked(workflows["rust.yml"], "rust.yml"),
          ...cargoStepsMissingLocked(workflows["analysis-plane.yml"], "analysis-plane.yml"),
          ...cargoStepsMissingLocked(verify, "rust/verify.sh"),
        ],
        [],
      );
    });

    it("keeps --locked on ignored-tests.yml and the existing release-probe lines", () => {
      const ignored = readFileSync(path.join(root, ".github", "workflows", "ignored-tests.yml"), "utf8");
      assert.deepEqual(cargoStepsMissingLocked(ignored, "ignored-tests.yml"), []);
      const rust = readFileSync(path.join(root, ".github", "workflows", "rust.yml"), "utf8");
      const verify = readFileSync(path.join(root, "rust", "verify.sh"), "utf8");
      assert.match(rust, /cargo run --release --locked -p devmap-serve --example worker_recovery_probe/);
      assert.match(verify, /cargo run --release --locked -q -p devmap-serve --example worker_recovery_probe/);
      assert.match(verify, /cargo build --release --locked -q -p devmap-soak/);
      assert.match(verify, /cargo run --release --locked -q -p devmap-soak/);
    });

    // `cargo run -p <pkg>` with no --bin or --example stops working the day
    // that package gains a second binary target ("could not determine which
    // binary to run"). devmap-soak's src/bin/diskwatch.rs did exactly that to
    // verify.sh's soak step. Every unpinned call must name a one-binary package.
    it("pins the binary on every cargo run whose package has more than one", () => {
      const rustDir = path.join(root, "rust");
      /** @param {string} dir @returns {string[]} */
      const binTargets = (dir) => {
        const pkgDir = path.join(rustDir, dir);
        const manifest = readFileSync(path.join(pkgDir, "Cargo.toml"), "utf8");
        const names = new Set();
        const claimed = new Set();
        for (const section of manifest.split(/^\[\[bin\]\]\s*$/m).slice(1)) {
          const body = section.split(/^\[/m)[0];
          const name = /^name\s*=\s*"([^"]+)"/m.exec(body)?.[1];
          if (name) names.add(name);
          const binPath = /^path\s*=\s*"([^"]+)"/m.exec(body)?.[1];
          if (binPath) claimed.add(path.normalize(binPath));
        }
        if (/^autobins\s*=\s*false/m.test(manifest)) return [...names];
        const pkgName = /^name\s*=\s*"([^"]+)"/m.exec(manifest)?.[1] ?? dir;
        if (existsSync(path.join(pkgDir, "src", "main.rs")) && !claimed.has(path.normalize("src/main.rs"))) {
          names.add(pkgName);
        }
        const binDir = path.join(pkgDir, "src", "bin");
        if (existsSync(binDir)) {
          for (const entry of readdirSync(binDir, { withFileTypes: true })) {
            const rel = entry.isDirectory() ? `src/bin/${entry.name}/main.rs` : `src/bin/${entry.name}`;
            if (claimed.has(path.normalize(rel))) continue;
            if (entry.isFile() && entry.name.endsWith(".rs")) names.add(entry.name.slice(0, -3));
            if (entry.isDirectory() && existsSync(path.join(binDir, entry.name, "main.rs"))) names.add(entry.name);
          }
        }
        return [...names];
      };
      const members = new Map(workspaceMembers(rustDir).map((m) => [m.name, m.dir]));
      const sources = [
        ["rust/verify.sh", readFileSync(path.join(rustDir, "verify.sh"), "utf8")],
        ...workflowFiles(path.join(root, ".github", "workflows")).map((f) => [
          `.github/workflows/${f}`,
          readFileSync(path.join(root, ".github", "workflows", f), "utf8"),
        ]),
      ];
      const ambiguous = [];
      let checked = 0;
      for (const [file, text] of sources) {
        for (const line of text.split("\n")) {
          if (/^\s*#/.test(line)) continue;
          const call = /\bcargo run\b([^\n]*)/.exec(line)?.[1];
          if (call === undefined) continue;
          const args = call.split(" -- ")[0];
          const pkg = /(?:^|\s)(?:-p|--package)\s+([\w-]+)/.exec(args)?.[1];
          if (!pkg || /(?:^|\s)--(?:bin|example)\b/.test(args)) continue;
          const dir = members.get(pkg);
          assert.ok(dir, `${file}: cargo run -p ${pkg} names no workspace member`);
          checked += 1;
          const bins = binTargets(dir);
          if (bins.length !== 1) ambiguous.push(`${file}: cargo run -p ${pkg} (binaries: ${bins.join(", ") || "none"})`);
        }
      }
      assert.ok(checked > 0, "found no unpinned cargo run to check; the scan no longer reads the call sites");
      assert.deepEqual(ambiguous, []);
    });

    it("ignores comments, cargo run, cargo fmt, cargo mutants, and echo of a cargo verb", () => {
      const text = [
        "# cargo test --workspace",
        "cargo test --locked # cargo build",
        "cargo run --release",
        "cargo fmt --all -- --check",
        "cargo mutants -p devmap-resolve",
        "echo cargo test --workspace",
        "name: cargo build",
        "echo 'cargo test --workspace'",
      ].join("\n");
      assert.deepEqual(cargoStepsMissingLocked(text, "f"), []);
    });

    it("joins continuations, counts a quoted flag, and rejects a glued or late flag", () => {
      assert.deepEqual(cargoStepsMissingLocked("cargo test --workspace \\\n  --locked\n", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --workspace \\\r\n  --no-fail-fast\r\n", "f"), [
        "f:1: cargo test omits --locked",
      ]);
      assert.deepEqual(cargoStepsMissingLocked('run: "cargo test --locked -p pkg"', "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo test \"--locked\"", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo test '--locked'", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --locked-extra", "f"), [
        "f:1: cargo test omits --locked",
      ]);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --locked=true", "f"), [
        "f:1: cargo test omits --locked",
      ]);
      assert.deepEqual(cargoStepsMissingLocked("cargo clippy --locked --workspace -- -D warnings", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("FOO=bar cargo test --locked", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --locked && cargo build", "f"), [
        "f:1: cargo build omits --locked",
      ]);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --locked -p \"名前\"", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo\ttest\t--locked", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("cargo\ttest", "f"), ["f:1: cargo test omits --locked"]);
      assert.deepEqual(cargoStepsMissingLocked("command cargo test --locked", "f"), []);
      assert.deepEqual(cargoStepsMissingLocked("exec cargo build", "f"), ["f:1: cargo build omits --locked"]);
      assert.deepEqual(cargoStepsMissingLocked("echo \"$(cargo test --workspace)\"", "f"), [
        "f:1: cargo test omits --locked",
      ]);
      assert.deepEqual(cargoStepsMissingLocked("cargo test --locked `cargo build`", "f"), [
        "f:1: cargo build omits --locked",
      ]);
    });

    it("rejects an empty label, a non-string, and a script over the scan cap", () => {
      assert.throws(() => cargoStepsMissingLocked("", ""), TypeError);
      assert.throws(() => cargoStepsMissingLocked(/** @type {string} */ (null), "f"), TypeError);
      assert.throws(() => cargoStepsMissingLocked("x".repeat(2_000_001), "f"), RangeError);
      assert.deepEqual(cargoStepsMissingLocked("", "f"), []);
    });
  });

  describe("supply chain", () => {
    const pinned = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7";

    it("fails when curl output is piped to a shell", () => {
      assert.equal(pipesCurlToShell("bash <(curl -fsSL https://example.com/install.sh) 1.7.12"), true);
      assert.equal(
        pipesCurlToShell(
          "curl --proto '=https' --tlsv1.2 -LsSf https://github.com/axodotdev/cargo-dist/releases/download/v0.32.0/cargo-dist-installer.sh | sh",
        ),
        true,
      );
      assert.equal(
        pipesCurlToShell("curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y"),
        true,
      );
      assert.equal(pipesCurlToShell('echo "${sha}  ${archive}" | sha256sum -c -'), false);
      const failures = supplyChainFailures({
        "ci.yml": "on: push\njobs:\n  t:\n    steps:\n      - run: bash <(curl -fsSL https://example.com/i.sh)\n",
      });
      assert.ok(failures.some((f) => f.includes("pipes curl output to a shell")));
    });

    it("fails when a run step interpolates a matrix expression", () => {
      const failures = supplyChainFailures({
        "release.yml": `on: push
jobs:
  build-local-artifacts:
    steps:
      - run: dist build \${{ matrix.dist_args }}
      - run: \${{ matrix.install_dist.run }}
`,
      });
      assert.ok(failures.some((f) => f.includes("matrix expression in run")));
    });

    it("fails when a third-party action is not pinned to a commit", () => {
      const failures = supplyChainFailures({
        "ci.yml": "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v7\n      - uses: ./.github/actions/setup-rust\n",
      });
      assert.deepEqual(failures, ["ci.yml: unpinned action actions/checkout@v7"]);
      assert.deepEqual(
        supplyChainFailures({
          "ci.yml": `on: push\njobs:\n  t:\n    steps:\n      - uses: ${pinned}\n      - uses: ./.github/actions/setup-rust\n`,
          "codeql.yml": "jobs:\n  t:\n    steps:\n    #   uses: actions/setup-example@v1\n      - run: echo ok\n",
        }),
        [],
      );
    });

    it("fails when a run step interpolates a ref or event expression", () => {
      const failures = supplyChainFailures({
        "release.yml": `on: push
jobs:
  identity:
    steps:
      - run: |
          go run ./cmd/dcrelease --tag "\${{ github.ref_name }}"
          echo \${{ github.head_ref }}
          dist \${{ github.event.pull_request && 'plan' || 'host' }}
`,
      });
      assert.ok(failures.some((f) => f.includes("event expression in run")));
      assert.deepEqual(
        supplyChainFailures({
          "release.yml": `on: push
jobs:
  identity:
    steps:
      - env:
          RELEASE_TAG: \${{ github.ref_name }}
        run: |
          case "$RELEASE_TAG" in
            *[!A-Za-z0-9._+-]*) exit 1 ;;
          esac
`,
        }),
        [],
      );
    });

    it("fails when a pull_request job holds contents or id-token write", () => {
      const contents = supplyChainFailures({
        "release.yml": `on:
  pull_request:
permissions:
  contents: write
jobs:
  plan:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
`,
      });
      assert.ok(contents.some((f) => f.includes("contents: write on pull_request")));
      const token = supplyChainFailures({
        "npm-publish.yml": `on:
  pull_request:
permissions:
  contents: read
  id-token: write
jobs:
  verify:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
`,
      });
      assert.ok(token.some((f) => f.includes("id-token: write")));
      assert.deepEqual(
        supplyChainFailures({
          "npm-publish.yml": `on:
  pull_request:
permissions:
  contents: read
jobs:
  publish:
    if: startsWith(github.ref, 'refs/tags/v')
    permissions:
      contents: read
      id-token: write
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
  host:
    if: github.event_name != 'pull_request'
    permissions:
      contents: write
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
`,
        }),
        [],
      );
    });

    it("fails an npm install of a named package, even at an exact version, and accepts npm ci", () => {
      for (const spec of ["@anthropic-ai/claude-code", "@anthropic-ai/claude-code@2.1.300"]) {
        const failures = supplyChainFailures({
          "ignored-tests.yml": "on: push\njobs:\n  t:\n    steps:\n      - run: npm install --global " + spec + "\n",
        });
        assert.ok(failures.some((f) => f.includes("npm fetches " + spec + " by name")), spec);
      }
      assert.deepEqual(
        supplyChainFailures({
          "ignored-tests.yml":
            'on: push\njobs:\n  t:\n    steps:\n      - run: npm ci --prefix "$RUNNER_TEMP/t" --ignore-scripts\n      - run: node "$RUNNER_TEMP/t/node_modules/@anthropic-ai/claude-code/install.cjs"\n',
        }),
        [],
      );
    });

    it("fails the other curl-to-shell shapes, including a continued pipe", () => {
      const script = (body) => ({
        "ci.yml": `on: push\njobs:\n  t:\n    steps:\n      - run: |\n          ${body}\n`,
      });
      for (const body of [
        "curl -fsSL https://example.com/i.sh | sh",
        "curl -fsSL https://example.com/i.sh | sudo bash",
        "bash <(curl -fsSL https://example.com/install.sh)",
        "wget -qO- https://example.com/i.sh | sh",
        "curl -fsSL https://example.com/i.sh \\\n            | sh",
      ]) {
        const failures = supplyChainFailures(script(body));
        assert.ok(
          failures.some((f) => f.includes("pipes curl output to a shell")),
          `accepted: ${JSON.stringify(failures)} for ${JSON.stringify(body)}`,
        );
      }
    });

    it("fails short, uppercase, and comment-only action pins", () => {
      const uses = (value) =>
        supplyChainFailures({
          "ci.yml": `on: push\njobs:\n  t:\n    steps:\n      - uses: ${value}\n`,
        });
      assert.deepEqual(uses("actions/checkout@v7"), ["ci.yml: unpinned action actions/checkout@v7"]);
      assert.deepEqual(uses("actions/checkout@3d3c42e5"), ["ci.yml: unpinned action actions/checkout@3d3c42e5"]);
      assert.deepEqual(uses("actions/checkout@3D3C42E5AAC5BA805825DA76410C181273BA90B1"), [
        "ci.yml: unpinned action actions/checkout@3D3C42E5AAC5BA805825DA76410C181273BA90B1",
      ]);
      assert.deepEqual(uses("actions/checkout # 3d3c42e5aac5ba805825da76410c181273ba90b1"), [
        "ci.yml: unpinned action actions/checkout",
      ]);
      assert.deepEqual(uses(`${pinned}\n      - uses: ./.github/actions/setup-rust`), []);
    });

    it("fails when a run body reads a pull request title", () => {
      const failures = supplyChainFailures({
        "release.yml": "on: push\njobs:\n  t:\n    steps:\n      - run: echo ${{ github.event.pull_request.title }}\n",
      });
      assert.ok(failures.some((f) => f.includes("event expression in run")), `accepted: ${JSON.stringify(failures)}`);
    });

    it("fails write-all and a pull_request job with no permissions block", () => {
      const writeAll = supplyChainFailures({
        "rel.yml": `on:\n  pull_request:\npermissions: write-all\njobs:\n  plan:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n`,
      });
      assert.ok(writeAll.some((f) => f.includes("contents: write on pull_request")), `accepted: ${JSON.stringify(writeAll)}`);
      assert.ok(writeAll.some((f) => f.includes("id-token: write")), `accepted: ${JSON.stringify(writeAll)}`);
      const missing = supplyChainFailures({
        "rel.yml": `on:\n  pull_request:\njobs:\n  plan:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n`,
      });
      assert.ok(
        missing.some((f) => f.includes("has no permissions on pull_request")),
        `accepted: ${JSON.stringify(missing)}`,
      );
    });

    it("fails when pull_request is excluded only in an or branch", () => {
      const orBranch = (condition) =>
        supplyChainFailures({
          "rel.yml": `on:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  host:\n    if: ${condition}\n    permissions:\n      contents: write\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n`,
        });
      for (const condition of [
        "github.event_name != 'pull_request' || true",
        "false || github.event_name != 'pull_request'",
        "(github.event_name != 'pull_request' || true) && always()",
      ]) {
        const failures = orBranch(condition);
        assert.ok(
          failures.some((f) => f.includes("contents: write on pull_request")),
          `accepted: ${JSON.stringify(failures)} for ${condition}`,
        );
      }
    });

    it("fails when an or operator cancels a pull_request exclusion", () => {
      const failures = supplyChainFailures({
        "rel.yml": `on:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  host:\n    if: github.event_name != 'pull_request' && false || true\n    permissions:\n      contents: write\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n`,
      });
      assert.ok(
        failures.some((f) => f.includes("contents: write on pull_request")),
        `accepted: ${JSON.stringify(failures)}`,
      );
    });

    it("rejects every shape of curl piped, substituted or sourced into a shell", () => {
      const shapes = [
        'bash -c "$(curl -fsSL https://example.com/i.sh)"',
        "sh -ec '$(curl -fsSL https://example.com/i.sh)'",
        'eval "$(curl -fsSL https://example.com/i.sh)"',
        "eval $(wget -qO- https://example.com/i.sh)",
        "curl -fsSL https://example.com/i.sh | /usr/bin/env bash",
        "curl -fsSL https://example.com/i.sh | env bash -s --",
        "curl -fsSL https://example.com/i.sh | sudo -E bash",
        "curl -fsSL https://example.com/i.sh | sudo -E /usr/bin/env bash -s",
        "source <(curl -fsSL https://example.com/i.sh)",
        ". <(curl -fsSL https://example.com/i.sh)",
        "CURL -fsSL https://example.com/i.sh | sh",
        "curl -fsSL https://example.com/i.sh | zsh",
        "curl -fsSL https://example.com/i.sh \\\n  | sh",
      ];
      for (const shape of shapes) {
        assert.equal(pipesCurlToShell(shape), true, shape);
      }
    });

    it("accepts a download that is compared to a digest and does not execute the fetch", () => {
      const safe = [
        'curl --proto "=https" -fsSL -o "$archive" "$url"\nsha256sum "$archive"',
        'echo "$(curl -fsSL https://example.com/version.txt)"',
        "curl -fsSL https://example.com/i.sh | sha256sum",
        "curl -fsSL https://example.com/data.json | jq .",
      ];
      for (const body of safe) {
        assert.equal(pipesCurlToShell(body), false, body);
      }
    });

    it("fails a run body that reaches a matrix or ref value through brackets", () => {
      const bodies = [
        "dist build ${{ matrix['dist_args'] }}",
        'dist build ${{ matrix["dist_args"] }}',
        "echo ${{ github['ref_name'] }}",
        'echo ${{ github["head_ref"] }}',
        "echo ${{ github['event']['pull_request']['title'] }}",
        "echo ${{ github.event['head_commit'].message }}",
        "echo ${{ toJSON(github.event) }}",
        "echo ${{ toJSON(matrix) }}",
      ];
      for (const body of bodies) {
        const failures = supplyChainFailures({
          "rel.yml": "on: push\npermissions:\n  contents: read\njobs:\n  b:\n    steps:\n      - run: " + body + "\n",
        });
        assert.ok(
          failures.some((f) => f.includes("expression in run")),
          body + " -> " + JSON.stringify(failures),
        );
      }
    });

    it("keeps github.event_name and an env-passed ref usable", () => {
      assert.deepEqual(
        supplyChainFailures({
          "rel.yml":
            "on: push\npermissions:\n  contents: read\njobs:\n  b:\n    if: github.event_name == 'push'\n    steps:\n      - env:\n          T: ${{ github.ref_name }}\n        run: echo \"$T\"\n",
        }),
        [],
      );
    });

    it("treats a quoted write-all or inline contents write as a pull_request write grant", () => {
      const wf = (grant) =>
        "on:\n  pull_request:\njobs:\n  j:\n    permissions: " + grant + "\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n";
      for (const grant of ['"write-all"', "'write-all'", "write-all # everything"]) {
        const failures = supplyChainFailures({ "rel.yml": wf(grant) });
        assert.ok(failures.some((f) => f.includes("j holds contents: write on pull_request")), grant);
        assert.ok(failures.some((f) => f.includes("j holds id-token: write on pull_request")), grant);
      }
      for (const grant of ["{ contents: write }", "{contents: write, id-token: write}"]) {
        const failures = supplyChainFailures({ "rel.yml": wf(grant) });
        assert.ok(failures.some((f) => f.includes("j holds contents: write on pull_request")), grant);
      }
      assert.equal(
        supplyChainFailures({ "rel.yml": wf('"read-all"') }).some((f) => f.includes("holds")),
        false,
      );
    });

    it("keeps build-local-artifacts on a host-specific dist installer with no cached ubuntu dist", () => {
      const source = readFileSync(
        fileURLToPath(new URL("../.github/workflows/release.yml", import.meta.url)),
        "utf8",
      );
      const job = source.match(/\n  build-local-artifacts:\n([\s\S]*?)(?=\n  [a-z0-9-]+:\n|$)/);
      assert.ok(job, "build-local-artifacts job");
      assert.doesNotMatch(job[1], /cargo-dist-cache/);
      assert.match(job[1], /case "\$\{RUNNER_OS\}" in/);
      assert.match(job[1], /sha256sum|shasum -a 256/);
      assert.doesNotMatch(job[1], /matrix\.(?:dist_args|install_dist|packages_install)/);
      assert.doesNotMatch(source, /sh\.rustup\.rs/);
      assert.doesNotMatch(source, /cargo-dist-installer\.sh/);
    });
  });

  describe("rustlabel golden runner", () => {
    const ignoredYaml = readFileSync(
      fileURLToPath(new URL("../.github/workflows/ignored-tests.yml", import.meta.url)),
      "utf8",
    );

    it("accepts ignored-tests.yml as committed", () => {
      assert.deepEqual(rustlabelGoldenMissing(ignoredYaml, "ignored-tests.yml"), []);
    });

    it("rejects a runner without the components, the exact test, or the one-passed guard", () => {
      const noInstall = ignoredYaml.replace("rustup component add rust-analyzer rust-src", "true");
      assert.ok(
        rustlabelGoldenMissing(noInstall, "w").some((f) => f.includes("rustup component add")),
      );
      const notExact = ignoredYaml.replace(" --exact", "");
      assert.ok(rustlabelGoldenMissing(notExact, "w").some((f) => f.includes("--exact --ignored")));
      const noGuard = ignoredYaml.replaceAll("1 passed", "passed");
      assert.ok(rustlabelGoldenMissing(noGuard, "w").some((f) => f.includes("exactly one test")));
    });

    it("does not count a commented-out step", () => {
      const commented = ignoredYaml
        .split("\n")
        .map((line) => (line.includes("golden::the_fixture_labels") ? `# ${line}` : line))
        .join("\n");
      assert.ok(rustlabelGoldenMissing(commented, "w").some((f) => f.includes("--exact --ignored")));
      assert.equal(rustlabelGoldenMissing("jobs: {}\n", "w").length, 3);
    });
  });

  describe("tslabel golden runner", () => {
    const ignoredYaml = readFileSync(
      fileURLToPath(new URL("../.github/workflows/ignored-tests.yml", import.meta.url)),
      "utf8",
    );

    it("accepts ignored-tests.yml as committed", () => {
      assert.deepEqual(tslabelGoldenMissing(ignoredYaml, "ignored-tests.yml"), []);
    });

    it("rejects a runner without the locked install, the env, the tests, or the three-passed guard", () => {
      const noInstall = ignoredYaml.replaceAll('npm ci --prefix "$tools"', 'npm install --prefix "$tools"');
      assert.ok(tslabelGoldenMissing(noInstall, "w").some((f) => f.includes("npm ci")));
      const noEnv = ignoredYaml.replace("TSLABEL_NODE_MODULES=", "TSLABEL_MODULES=");
      assert.ok(tslabelGoldenMissing(noEnv, "w").some((f) => f.includes("TSLABEL_NODE_MODULES")));
      const notIgnored = ignoredYaml.replace("-p devmap-tslabel --test it -- golden:: --ignored", "-p devmap-tslabel --test it -- golden::");
      assert.ok(tslabelGoldenMissing(notIgnored, "w").some((f) => f.includes("--ignored")));
      const noGuard = ignoredYaml.replaceAll("3 passed", "passed");
      assert.ok(tslabelGoldenMissing(noGuard, "w").some((f) => f.includes("all three tests")));
    });

    it("fails check:workflows when only the tslabel install drops npm ci", () => {
      const tslabelOnly = ignoredYaml.replace(
        /(rust\/tools\/tslabel\/shim\/package-lock\.json "\$tools\/"\n\s*)npm ci/,
        "$1npm install",
      );
      assert.notEqual(tslabelOnly, ignoredYaml);
      assert.ok(
        supplyChainFailures({ "ignored-tests.yml": tslabelOnly }).some((f) => f.includes("package.json ranges via npm install")),
      );
    });

    it("does not count a commented-out step", () => {
      const commented = ignoredYaml
        .split("\n")
        .map((line) => (line.includes("-p devmap-tslabel") ? `# ${line}` : line))
        .join("\n");
      assert.ok(tslabelGoldenMissing(commented, "w").some((f) => f.includes("golden:: tests")));
      assert.equal(tslabelGoldenMissing("jobs: {}\n", "w").length, 4);
    });
  });
});


describe("check:workflows adversarial pins", () => {
  const wf = (steps, on = "push") =>
    "on: " + on + "\npermissions:\n  contents: read\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n" + steps;
  const SHA = "a".repeat(40);

  it("rejects wrapper and path variants of fetch-into-shell", () => {
    for (const shape of [
      "wget -qO- https://example.com/i.sh | sh",
      "curl https://example.com/i.sh | sudo bash",
      "curl https://example.com/i.sh | bash -s -- a",
      "curl https://example.com/i.sh | bash /dev/stdin",
      "curl https://example.com/i.sh | env -i bash",
      "/usr/bin/curl https://example.com/i.sh | sh",
      "command curl https://example.com/i.sh | sh",
      "source <(wget -qO- https://example.com/i.sh)",
      'bash -lc "$(curl https://example.com/i.sh)"',
      'sudo bash -c "$(curl https://example.com/i.sh)"',
      "curl https://example.com/i.sh |\n  sh",
    ]) {
      assert.equal(pipesCurlToShell(shape), true, shape);
    }
  });

  it("rejects docker, short-sha, uppercase-sha, no-ref and reusable-workflow uses", () => {
    for (const uses of [
      "docker://alpine:latest",
      "docker://alpine@sha256:" + "a".repeat(64),
      "a/b@abcdef1",
      "a/b@" + "A".repeat(40),
      "a/b/c/d@main",
      "a/b",
      "a/b@main # " + SHA,
    ]) {
      const failures = supplyChainFailures({ "w.yml": wf("      - uses: " + uses + "\n") });
      assert.ok(failures.some((f) => f.includes("unpinned action")), uses + " -> " + JSON.stringify(failures));
    }
    const job = supplyChainFailures({
      "w.yml": "on: push\npermissions:\n  contents: read\njobs:\n  b:\n    uses: a/b/.github/workflows/x.yml@main\n",
    });
    assert.ok(job.some((f) => f.includes("unpinned action")), JSON.stringify(job));
  });

  it("rejects event expressions in folded, format-wrapped and pwsh run steps", () => {
    for (const step of [
      "      - run: echo \"${{ github.event.issue.title }}\"\n",
      "      - run: echo \"${{ format('{0}', github.event.issue.title) }}\"\n",
      "      - shell: pwsh\n        run: Write-Host \"${{ github.event.issue.title }}\"\n",
      "      - run: echo \"${{ github.event.head_commit.message }}\"\n",
      "      - run: echo \"${{ github.event.inputs.name }}\"\n",
    ]) {
      const failures = supplyChainFailures({ "w.yml": wf(step) });
      assert.ok(failures.some((f) => f.includes("event expression in run")), step + " -> " + JSON.stringify(failures));
    }
  });

  it("flags a folded or continued run that pipes curl to a shell", () => {
    for (const step of [
      "      - run: >\n          curl https://x |\n          sh\n",
      "      - run: |\n          curl https://x \\\n            | sh\n",
      "      - run: | # note\n          curl https://x | sh\n",
      "      - name: x\n        run: curl https://x | sh\n",
    ]) {
      const failures = supplyChainFailures({ "w.yml": wf(step) });
      assert.ok(failures.some((f) => f.includes("pipes curl")), step);
    }
  });

  it("sees pull_request in flow-list and typed block forms, and write grants in flow or quoted-key form", () => {
    const job = (on, perm) =>
      "on: " + on + "\npermissions:\n  contents: read\njobs:\n  b:\n    permissions:" + perm + "\n    runs-on: x\n    steps:\n      - run: echo hi\n";
    for (const [on, perm] of [
      ["[push,  pull_request ]", "\n      contents: write"],
      ["\n  pull_request: # c\n    types: [opened]", "\n      contents: write"],
      ["\n  pull_request:", " {contents: write}"],
      ["\n  pull_request:", '\n      "contents": "write"'],
    ]) {
      const failures = supplyChainFailures({ "w.yml": job(on, perm) });
      assert.ok(failures.some((f) => f.includes("contents: write on pull_request")), on + perm);
    }
  });

  it("keeps benign expressions and env-passed event values usable", () => {
    for (const body of ["github.event_name", "github.sha", "github.actor", "github.event_path", "secrets.X"]) {
      assert.deepEqual(supplyChainFailures({ "w.yml": wf("      - run: echo \"${{ " + body + " }}\"\n") }), [], body);
    }
  });

  it("rejects a claude-code install by name at any version spec", () => {
    for (const spec of ["@^1.0.0", "@latest", "", "@1.0.0-beta", "@2.1.310"]) {
      const failures = supplyChainFailures({
        "w.yml": wf("      - run: npm i -g @anthropic-ai/claude-code" + spec + "\n"),
      });
      assert.ok(failures.some((f) => f.includes("npm fetches @anthropic-ai/claude-code" + spec)), spec);
    }
  });

  it("rejects a choco install, which can pin a version but not a hash", () => {
    for (const cmd of ["choco install sqlite -y", "choco install sqlite --version=3.54.1 --require-checksums -y"]) {
      const bad = supplyChainFailures({ "w.yml": wf("      - run: " + cmd + "\n") });
      assert.ok(bad.some((f) => f.includes("choco install is not pinned by hash")), cmd);
    }
  });

  it("finds named npm packages across continuations, chains and option values, and not in comments", () => {
    assert.deepEqual(npmPackagesByName('npm install --prefix "$t" --no-audit \\\n  playwright@1.55.0'), ["playwright@1.55.0"]);
    assert.deepEqual(npmPackagesByName("cd x && npm add left-pad; echo ok"), ["left-pad"]);
    assert.deepEqual(npmPackagesByName("npx some-tool --flag"), ["a package via npx"]);
    assert.deepEqual(npmPackagesByName("npm exec -- some-tool"), ["a package via npm exec"]);
    assert.deepEqual(npmPackagesByName("npm ci --prefix /t --ignore-scripts\nnpm run build"), []);
    assert.deepEqual(npmPackagesByName('npm install --prefix "$t" --no-audit'), ["package.json ranges via npm install"]);
    assert.deepEqual(npmPackagesByName("echo hi # npm install left-pad"), []);
    assert.deepEqual(npmPackagesByName("npm install --omit dev --prefix /t"), ["package.json ranges via npm install"]);
  });

  it("setup-rust installs from the checkout it belongs to, not the workspace root", { skip: process.platform === "win32" }, () => {
    const action = readFileSync(new URL("../.github/actions/setup-rust/action.yml", import.meta.url), "utf8");
    const script = action
      .slice(action.indexOf("      run: |\n") + "      run: |\n".length)
      .split("\n")
      .map((line) => line.replace(/^ {8}/, ""))
      .join("\n");
    assert.match(script, /rustup toolchain install/);
    const workspace = realpathSync(mkdtempSync(path.join(os.tmpdir(), "setup-rust-")));
    try {
      const bin = path.join(workspace, "bin");
      mkdirSync(bin);
      for (const tool of ["rustup", "rustc", "cargo"]) {
        writeFileSync(path.join(bin, tool), `#!/bin/sh\necho "${tool} in $PWD"\n`, { mode: 0o755 });
      }
      // consumer-compat.yml checks DevCouncil out into a subdirectory;
      // every other workflow checks it out at the workspace root.
      for (const checkout of [path.join(workspace, "devcouncil"), workspace]) {
        const actionPath = path.join(checkout, ".github", "actions", "setup-rust");
        mkdirSync(actionPath, { recursive: true });
        const run = () =>
          spawnSync("bash", ["-c", script], {
            cwd: workspace,
            encoding: "utf8",
            env: { PATH: `${bin}:/usr/bin:/bin`, GITHUB_ACTION_PATH: actionPath, TARGETS: "" },
          });
        assert.notEqual(run().status, 0, "a checkout without rust-toolchain.toml must fail");
        writeFileSync(path.join(checkout, "rust-toolchain.toml"), "");
        const result = run();
        assert.equal(result.status, 0, result.stdout + result.stderr);
        assert.ok(result.stdout.includes(`rustup in ${checkout}\n`), result.stdout);
      }
    } finally {
      rmSync(workspace, { recursive: true, force: true });
    }
  });

  it("a workflow that fixes GOTOOLCHAIN=local installs the Go that go.work requires", () => {
    const root = fileURLToPath(new URL("..", import.meta.url));
    const goLine = (rel) => readFileSync(path.join(root, rel), "utf8").match(/^go (\S+)/m)?.[1];
    const required = goLine("go.work");
    assert.ok(required, "go.work declares a go version");
    let checked = 0;
    for (const name of workflowFiles(path.join(root, ".github/workflows"))) {
      const text = readFileSync(path.join(root, ".github/workflows", name), "utf8");
      // With GOTOOLCHAIN=local already in its environment, setup-go reads the
      // file's `go` line and ignores its `toolchain` line.
      if (!/^env:\n(?:[ #].*\n|\n)*? {2}GOTOOLCHAIN: local$/m.test(text)) continue;
      for (const [, rel] of text.matchAll(/^\s+go-version-file: (\S+)$/gm)) {
        assert.equal(goLine(rel), required, `${name}: ${rel} selects a Go older than go.work accepts`);
        checked += 1;
      }
    }
    assert.ok(checked > 0, "pr-gate-post.yml fixes GOTOOLCHAIN=local for the whole workflow");
  });

  it("no workflow rebuilds PATH from the env context, which does not hold the runner's PATH", () => {
    const dir = fileURLToPath(new URL("../.github/workflows", import.meta.url));
    const files = workflowFiles(dir);
    assert.ok(files.length > 0);
    for (const name of files) {
      assert.doesNotMatch(readFileSync(path.join(dir, name), "utf8"), /\$\{\{\s*env\.PATH\s*\}\}/, name);
    }
  });
});

describe("pr-gate-post.yml progress and settle jobs", () => {
  const text = readFileSync(fileURLToPath(new URL("../.github/workflows/pr-gate-post.yml", import.meta.url)), "utf8");
  // Comments out, so that prose about a job never satisfies a check on it.
  const code = text.replace(/^\s*#.*\n/gm, "");
  const job = (id) => {
    const found = code.slice(code.indexOf("\njobs:\n")).match(new RegExp(`\\n  ${id}:\\n([\\s\\S]*?)(?=\\n  [a-z]+:\\n|$)`));
    assert.ok(found, `job ${id} exists`);
    return found[1];
  };
  // A folded (`>-`) or one-line value of a job key, on one line.
  const value = (block, key) => {
    const found = block.match(new RegExp(`^ {4}${key}: (?:>-\\n((?: {6,}.*\\n)+)|(.*))`, "m"));
    assert.ok(found, `${key} is set`);
    return (found[1] ?? found[2]).trim().replace(/\s+/g, " ");
  };
  const permissions = (id) => job(id).match(/^ {4}permissions:\n((?: {6}.*\n)+)/m)[1].trim().split(/\n\s+/).sort();
  const WRITER = ["contents: read", "pull-requests: write", "statuses: write"];

  it("keeps write access away from the job that fetches pull request content", () => {
    assert.deepEqual(permissions("analysis"), ["contents: read", "pull-requests: read"]);
    for (const id of ["announce", "post", "settle"]) {
      assert.deepEqual(permissions(id), WRITER, id);
      assert.doesNotMatch(job(id), /_pr_head|refs\/pull/, id);
    }
    assert.deepEqual(job("announce").match(/^ {10}ref: .*$/gm), ["          ref: ${{ github.sha }}"]);
    for (const id of ["post", "settle"]) assert.doesNotMatch(job(id), /actions\/checkout|uses: \.\//, id);
  });

  it("announces without waiting, and never decides the result", () => {
    const announce = job("announce");
    assert.doesNotMatch(announce, /^ {4}needs:/m);
    assert.equal(value(announce, "continue-on-error"), "true");
    assert.equal(value(announce, "if"), value(job("analysis"), "if"), "both start for exactly the same runs");
    // The Rust release build is what this job exists to avoid.
    assert.match(announce, /setup-gusset\n {8}with:\n {10}build-engine: "false"/);
    assert.match(announce, /CGO_ENABLED: "0"/);
    // settle needs the binary and its digest for anything begin has written.
    const order = ["progress_sha256=", "name: pr-gate-progress-bin", "devcouncil-pr-progress\" begin"].map((s) => announce.indexOf(s));
    assert.ok(order[0] > 0 && order[0] < order[1] && order[1] < order[2], String(order));
  });

  it("posts the result after the announcement, whether or not that worked", () => {
    const post = job("post");
    assert.equal(value(post, "needs"), "[announce, analysis]");
    const cond = value(post, "if");
    assert.match(cond, /^always\(\) && !cancelled\(\) && needs\.analysis\.result != 'skipped' && /);
    assert.doesNotMatch(cond, /needs\.announce\.result/);
    assert.match(cond, /\(needs\.analysis\.result != 'cancelled' \|\| needs\.announce\.outputs\.status_pending != 'true'\)$/);
  });

  it("skips the analysis, but not the status, when the pull request is superseded", () => {
    const analysis = job("analysis");
    assert.match(analysis, /^ {6}superseded: \$\{\{ steps\.pr\.outputs\.superseded \}\}$/m);
    const steps = analysis.split(/^ {6}- name: /m).slice(1);
    const resolve = steps.findIndex((s) => /^ {8}id: pr$/m.test(s));
    assert.ok(resolve >= 0 && steps.length > resolve + 1);
    for (const s of steps.slice(resolve + 1)) {
      assert.match(s, /^ {8}if: .*steps\.pr\.outputs\.superseded != 'true'/m, s.split("\n", 1)[0]);
    }
    // `post` still runs, to put an `error` status on the commit.
    assert.doesNotMatch(value(job("post"), "if"), /superseded/);
    assert.match(job("post"), /^ {10}ANALYSIS_SUPERSEDED: \$\{\{ needs\.analysis\.outputs\.superseded \}\}$/m);
  });

  it("settles on every path that has no result", () => {
    const settle = job("settle");
    assert.equal(value(settle, "needs"), "[announce, analysis, post]");
    assert.equal(value(settle, "if"), "always() && (needs.post.result != 'success' || needs.analysis.outputs.superseded == 'true') && needs.announce.outputs.pr_number != ''");
  });

  it("lets a newer push cancel only an analysis of the same head branch", () => {
    const analysis = job("analysis");
    const concurrency = analysis.match(/^ {4}concurrency:\n {6}group: >-\n((?: {8}.*\n)+) {6}cancel-in-progress: true$/m);
    assert.ok(concurrency, "analysis has a cancelling group");
    const group = concurrency[1].trim().replace(/\s+/g, " ");
    // Skipped runs must not join, so the group repeats the job's condition.
    assert.equal(
      group,
      "pr-gate-analysis-${{ github.event.workflow_run.head_repository.id }}-${{ " +
        value(analysis, "if") +
        " && format('refs/heads/{0}', github.event.workflow_run.head_branch) || github.run_id }}",
    );
    for (const id of ["announce", "post", "settle"]) assert.doesNotMatch(job(id), /^ {4}concurrency:/m, id);
  });

  it("settle runs only the binary announce built", () => {
    const script = job("settle")
      .slice(job("settle").indexOf("        run: |\n") + "        run: |\n".length)
      .replace(/^ {10}/gm, "");
    const dir = realpathSync(mkdtempSync(path.join(os.tmpdir(), "settle-")));
    try {
      const bin = path.join(dir, "devcouncil-pr-progress");
      const marker = path.join(dir, "ran");
      const body = `#!/bin/sh\necho "$@" > ${marker}\n`;
      const digest = createHash("sha256").update(body).digest("hex");
      const run = (expected) =>
        spawnSync("bash", ["-c", script], {
          encoding: "utf8",
          env: { PATH: process.env.PATH, BIN_PATH: bin, EXPECTED_PROGRESS_SHA256: expected },
        });
      const refused = (expected, why) => {
        const result = run(expected);
        assert.equal(result.status, 2, why + result.stdout + result.stderr);
        assert.ok(!existsSync(marker), why);
      };
      refused(digest, "missing file");
      writeFileSync(bin, body);
      refused("", "no digest");
      refused("0".repeat(64), "wrong digest");
      const real = path.join(dir, "real");
      renameSync(bin, real);
      symlinkSync(real, bin);
      refused(digest, "symlink");
      rmSync(bin);
      renameSync(real, bin);
      const ok = run(digest);
      assert.equal(ok.status, 0, ok.stdout + ok.stderr);
      assert.equal(readFileSync(marker, "utf8"), "settle\n");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
