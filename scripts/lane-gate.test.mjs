import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";
import {
  cargoCheckArgs,
  changedFiles,
  classify,
  defaultJobs,
  dryRunEnvironment,
  goVetPackages,
  laneEnvironment,
  parseArgs,
  parsePlan,
  sanitiseBranch,
} from "./lane-gate.mjs";

const GATE = fileURLToPath(new URL("./lane-gate.mjs", import.meta.url));
const posix = process.platform !== "win32";

const SELECTED = {
  schema: 1,
  everything: false,
  selected: [{ units: [{ kind: "rust", pkg: "dc-a" }, { kind: "go", pkg: "example.com/orch/pkg" }] }],
  widened: [],
  notices: [],
  full: [{ argv: ["cargo", "test", "--locked", "--workspace", "--exclude", "dc-x", "--no-fail-fast"] }],
};
const WIDENED = { ...SELECTED, everything: true, selected: [], widened: [{ scope: "rust", reason: "Cargo.lock changed" }], notices: ["no blast"] };

const sh = (body) => "#!/bin/sh\n" + body + "\n";
const LOG = 'echo "$(basename "$0") $* | JOBS=$CARGO_BUILD_JOBS INC=$CARGO_INCREMENTAL TARGET=$CARGO_TARGET_DIR" >> "$FAKE_LOG"\n';
const pick = (env) => ({ CARGO_BUILD_JOBS: env.CARGO_BUILD_JOBS, CARGO_INCREMENTAL: env.CARGO_INCREMENTAL, CARGO_TARGET_DIR: env.CARGO_TARGET_DIR });

/**
 * A temp git repo on branch lane/test-x (main one commit behind) with fake
 * cargo, go, gofmt, rustfmt, devmap and dctestselect first on PATH. Every fake
 * appends its argv and the three cargo variables to one log.
 */
function lab({ devmap = true } = {}) {
  const root = realpathSync(mkdtempSync(path.join(tmpdir(), "lane-gate-test-")));
  const repo = path.join(root, "repo");
  const bin = path.join(root, "bin");
  const goroot = path.join(root, "goroot");
  mkdirSync(path.join(goroot, "bin"), { recursive: true });
  mkdirSync(bin);
  const put = (file, text, mode) => {
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, text);
    if (mode) chmodSync(file, mode);
  };
  const fake = (name, body) => put(path.join(bin, name), sh(LOG + body), 0o755);
  fake("cargo", "exit ${FAKE_EXIT_CARGO:-0}");
  fake("rustfmt", "exit ${FAKE_EXIT_RUSTFMT:-0}");
  if (devmap) fake("devmap", "exit 0");
  fake("go", 'if [ "$1" = env ]; then echo "$FAKE_GOROOT"; exit 0; fi\nif [ "$3" = build ]; then cp "$FAKE_SELECTOR" "$5"; exit 0; fi\nexit ${FAKE_EXIT_GO:-0}');
  put(path.join(goroot, "bin", "gofmt"), sh(LOG + 'printf "%s" "$FAKE_GOFMT_OUT"\nexit 0'), 0o755);
  put(
    path.join(root, "dctestselect"),
    sh(
      LOG +
        'if [ "$1" = plan ]; then while [ $# -gt 0 ]; do [ "$1" = --out ] && cp "$FAKE_PLAN" "$2"; shift; done; exit ${FAKE_EXIT_PLAN:-0}; fi\nexit ${FAKE_EXIT_RUN:-0}',
    ),
    0o755,
  );
  const git = (...args) => {
    const r = spawnSync("git", ["-C", repo, ...args], { encoding: "utf8" });
    assert.equal(r.status, 0, r.stderr);
    return r.stdout.trim();
  };
  mkdirSync(repo);
  git("init", "-q", "-b", "main");
  git("config", "user.email", "t@example.com");
  git("config", "user.name", "t");
  git("config", "commit.gpgsign", "false");
  put(path.join(repo, "rust", "Cargo.toml"), '[workspace.package]\nedition = "2021"\n');
  put(path.join(repo, "backend", "go_orchestrator", "go.mod"), "module example.com/orch\n\ngo 1.25\n");
  // lane-env stand-in: run what follows --, as lane-env does in the main checkout.
  put(
    path.join(repo, "scripts", "lane-env.mjs"),
    'import { spawnSync } from "node:child_process";\nconst a = process.argv.slice(2);\nconst r = spawnSync(a[1], a.slice(2), { stdio: "inherit" });\nprocess.exit(r.status ?? 2);\n',
  );
  put(path.join(repo, "README.md"), "x\n");
  git("add", "-A");
  git("commit", "-q", "-m", "base");
  git("checkout", "-q", "-b", "lane/test-x");
  const commit = (files) => {
    for (const [f, text] of Object.entries(files)) put(path.join(repo, f), text);
    git("add", "-A");
    git("commit", "-q", "-m", "change " + Object.keys(files).join(","));
  };
  const logFile = path.join(root, "calls.log");
  const baseEnv = {
    PATH: bin + ":/usr/bin:/bin",
    HOME: root,
    FAKE_LOG: logFile,
    FAKE_GOROOT: goroot,
    FAKE_SELECTOR: path.join(root, "dctestselect"),
    FAKE_PLAN: path.join(root, "plan.json"),
  };
  const setPlan = (plan) => writeFileSync(baseEnv.FAKE_PLAN, typeof plan === "string" ? plan : JSON.stringify(plan));
  const run = (args = [], env = {}) => {
    const r = spawnSync(process.execPath, [GATE, "--repo", repo, ...args], { encoding: "utf8", env: { ...baseEnv, ...env } });
    return { status: r.status, out: (r.stdout || "") + (r.stderr || ""), calls: existsSync(logFile) ? readFileSync(logFile, "utf8").trim().split("\n") : [] };
  };
  return { repo, git, commit, setPlan, run, put, logFile, cleanup: () => rmSync(root, { recursive: true, force: true }) };
}

const calls = (r, name) => r.calls.filter((l) => l.startsWith(name + " "));
const row = (r, status, label) => new RegExp("^  " + status.padEnd(4) + "  " + label + " ", "m").test(r.out);

describe("lane:gate classification and arguments", () => {
  it("sorts changed files by the check that reads them", () => {
    const c = classify([
      "rust/devmap-cli/src/main.rs",
      "rust/testdata/accuracy/fixture.rs",
      "rust/x/tests/fixtures/a.rs",
      "docs/devmap/probe.rs",
      "backend/go_orchestrator/cmd/a/a.go",
      "tools/accuracy/b.go",
      "README.md",
    ]);
    assert.deepEqual(c, { rust: ["rust/devmap-cli/src/main.rs"], go: ["backend/go_orchestrator/cmd/a/a.go"] });
  });

  it("parses flags and refuses the rest", () => {
    assert.deepEqual(parseArgs([]), { dryRun: false, fullOnWiden: false });
    assert.deepEqual(parseArgs(["--base", "abc", "--jobs=3", "--dry-run", "--full-on-widen", "--repo", "/r"]), { base: "abc", jobs: 3, dryRun: true, fullOnWiden: true, repo: "/r" });
    for (const bad of [["--jobs", "0"], ["--jobs", "x"], ["--base"], ["--base", "--evil"], ["--nope"]]) {
      assert.throws(() => parseArgs(bad), /usage:/, JSON.stringify(bad));
    }
  });

  it("derives the default job count and branch directory", () => {
    assert.equal(defaultJobs(18), 4);
    assert.equal(defaultJobs(8), 2);
    assert.equal(defaultJobs(2), 1);
    assert.equal(sanitiseBranch("feat/Build load:fixes"), "feat-Build-load-fixes");
    assert.equal(sanitiseBranch(""), "detached");
    assert.equal(sanitiseBranch("../.."), "detached");
  });

  it("keeps an already-set variable, except that --jobs wins for CARGO_BUILD_JOBS", () => {
    const o = { repo: "/r", branch: "b", cpuCount: 16 };
    assert.deepEqual(pick(laneEnvironment({}, o)), { CARGO_BUILD_JOBS: "4", CARGO_INCREMENTAL: "0", CARGO_TARGET_DIR: "/r/.gitpulse/scratch/target-lane-b" });
    const set = { CARGO_BUILD_JOBS: "7", CARGO_INCREMENTAL: "1", CARGO_TARGET_DIR: "/t" };
    assert.deepEqual(pick(laneEnvironment(set, o)), set);
    assert.equal(laneEnvironment(set, { ...o, jobs: 2 }).CARGO_BUILD_JOBS, "2");
  });

  it("keeps a linked worktree's lane target inside that worktree's own .gitpulse/scratch, as Waylode's brief does", () => {
    const root = realpathSync(mkdtempSync(path.join(tmpdir(), "lane-gate-root-")));
    try {
      const main = path.join(root, "main");
      mkdirSync(main);
      const git = (...a) => {
        const r = spawnSync("git", a, { cwd: main, encoding: "utf8" });
        assert.equal(r.status, 0, r.stderr);
      };
      git("init", "-q", "-b", "main");
      git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init");
      const lane = path.join(main, ".worktrees", "lane");
      git("worktree", "add", "-q", "-b", "lane", lane);
      const env = laneEnvironment({}, { repo: lane, branch: "lane", cpuCount: 16 });
      assert.equal(env.CARGO_TARGET_DIR, path.join(lane, ".gitpulse", "scratch", "target-lane-lane"));
      assert.ok(!env.CARGO_TARGET_DIR.startsWith(path.join(main, ".gitpulse") + path.sep));
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("reads dctestselect's plan fields and refuses a plan it cannot read", () => {
    const p = parsePlan(JSON.stringify(SELECTED));
    assert.deepEqual([p.everything, p.rustCrates, p.goPackages], [false, ["dc-a"], ["example.com/orch/pkg"]]);
    assert.deepEqual(cargoCheckArgs(p), ["check", "--locked", "--all-targets", "-p", "dc-a"]);
    assert.deepEqual(goVetPackages(p), ["example.com/orch/pkg"]);
    const w = parsePlan(JSON.stringify(WIDENED));
    assert.deepEqual(cargoCheckArgs(w), ["check", "--locked", "--all-targets", "--workspace", "--exclude", "dc-x"]);
    assert.deepEqual(goVetPackages(w), ["./..."]);
    assert.equal(cargoCheckArgs(parsePlan(JSON.stringify({ ...SELECTED, selected: [] }))), undefined);
    for (const bad of ["", "{", "null", '{"schema":2,"everything":false}', '{"schema":1}', JSON.stringify({ ...SELECTED, selected: [{ units: [{ kind: "py", pkg: "x" }] }] })]) {
      assert.throws(() => parsePlan(bad), undefined, bad);
    }
    assert.throws(() => cargoCheckArgs(parsePlan(JSON.stringify({ ...WIDENED, full: [] }))), /no cargo test command/);
  });
});

describe("lane:gate end to end (fake tools on PATH)", { skip: !posix }, () => {
  it("changedFiles takes the committed diff plus uncommitted and untracked files", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.put(path.join(l.repo, "README.md"), "edited\n");
      l.put(path.join(l.repo, "backend/go_orchestrator/new.go"), "package x\n");
      const c = changedFiles(l.repo, { ...process.env }, undefined);
      assert.equal(c.branch, "lane/test-x");
      assert.deepEqual(c.committed, ["rust/a/src/lib.rs"]);
      assert.deepEqual(c.uncommitted, ["README.md", "backend/go_orchestrator/new.go"]);
      assert.deepEqual(c.files, ["README.md", "backend/go_orchestrator/new.go", "rust/a/src/lib.rs"]);
    } finally {
      l.cleanup();
    }
  });

  it("is N/A everywhere, and runs nothing, when nothing changed", () => {
    const l = lab();
    try {
      const r = l.run();
      assert.equal(r.status, 0, r.out);
      assert.deepEqual(r.calls, []);
      for (const label of ["rustfmt", "gofmt", "test plan", "cargo check", "go vet", "selected tests"]) assert.ok(row(r, "N/A", label), label + "\n" + r.out);
      assert.match(r.out, /── DevCouncil lane:gate ─+/);
      assert.match(r.out, /^ {2}0 passed · 0 failed · 0 skipped · 7 not applicable of 7 steps$/m);
    } finally {
      l.cleanup();
    }
  });

  it("runs the selected checks with the lane's cargo environment and ends with PASS rows", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n", "backend/go_orchestrator/a.go": "package a\n", "README.md": "y\n" });
      l.setPlan(SELECTED);
      const r = l.run();
      assert.equal(r.status, 0, r.out);
      const target = path.join(l.repo, ".gitpulse", "scratch", "target-lane-lane-test-x");
      const env = " | JOBS=" + defaultJobs(cpus().length) + " INC=0 TARGET=" + target;
      assert.deepEqual(calls(r, "rustfmt"), ["rustfmt --check --edition 2021 " + path.join(l.repo, "rust/a/src/lib.rs") + env]);
      assert.deepEqual(calls(r, "gofmt"), ["gofmt -l backend/go_orchestrator/a.go" + env]);
      assert.deepEqual(calls(r, "cargo"), ["cargo check --locked --all-targets -p dc-a" + env]);
      assert.deepEqual(calls(r, "go").filter((c) => c.includes(" vet ")), ["go -C backend/go_orchestrator vet -p 2 example.com/orch/pkg" + env]);
      const run = calls(r, "dctestselect").find((c) => c.startsWith("dctestselect run "));
      assert.match(run, /--phase selected /);
      for (const label of ["rustfmt", "gofmt", "test plan", "cargo check", "go vet", "selected tests"]) assert.ok(row(r, "PASS", label), label + "\n" + r.out);
      assert.match(r.out, /^ {2}6 passed · 0 failed · 0 skipped · 1 not applicable of 7 steps$/m);
      assert.match(r.out.trimEnd().split("\n").pop(), /^0 uncommitted\/untracked file\(s\) NOT covered by the plan/);
      assert.doesNotMatch(r.out, /widened/i);
    } finally {
      l.cleanup();
    }
  });

  it("builds and runs the test plan without lane-env, which only the cgo-linked Go steps need", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.setPlan(SELECTED);
      // lane-env refuses (as it does while the sibling gusset checkout has uncommitted work).
      l.put(path.join(l.repo, "scripts", "lane-env.mjs"), 'console.error("lane-env: refused"); process.exit(1);\n');
      const r = l.run();
      assert.ok(row(r, "PASS", "test plan"), r.out);
      assert.ok(calls(r, "dctestselect").some((c) => c.startsWith("dctestselect plan ")), r.out);
      assert.notEqual(r.status, 0, "the Go steps that do need lane-env still cannot pass: " + r.out);
    } finally {
      l.cleanup();
    }
  });

  it("defers the full suite to the merge train when the plan widens: SKIP, exit 2, no full run", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n", "backend/go_orchestrator/cmd/x/x.go": "package x\n" });
      l.setPlan(WIDENED);
      const r = l.run();
      assert.equal(r.status, 2, r.out);
      assert.match(r.out, /!!! THE PLAN WIDENED TO THE FULL SUITE/);
      assert.match(r.out, /!!!\s+widened rust: Cargo.lock changed/);
      assert.ok(row(r, "SKIP", "full suite deferred to merge train \\(plan widened: rust: Cargo.lock changed\\)"), r.out);
      assert.doesNotMatch(r.out, /selected tests/);
      assert.deepEqual(calls(r, "dctestselect").filter((c) => c.startsWith("dctestselect run ")), []);
      // The cheap steps still run: check over the plan's workspace, vet only the changed package.
      assert.match(calls(r, "cargo")[0], /^cargo check --locked --all-targets --workspace --exclude dc-x \|/);
      const vet = calls(r, "go").filter((c) => c.includes(" vet "));
      assert.equal(vet.length, 1, r.calls.join("\n"));
      assert.match(vet[0], / vet -p 2 \.\/cmd\/x \|/);
      assert.doesNotMatch(vet[0], /\.\/\.\.\./);
      assert.ok(row(r, "PASS", "cargo check") && row(r, "PASS", "go vet"), r.out);
    } finally {
      l.cleanup();
    }
  });

  it("--full-on-widen runs the full suite in the lane, labelled as widened", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.setPlan(WIDENED);
      const r = l.run(["--full-on-widen"]);
      assert.equal(r.status, 0, r.out);
      assert.match(r.out, /!!! THE PLAN WIDENED TO THE FULL SUITE/);
      assert.ok(row(r, "PASS", "full suite \\(widened\\)"), r.out);
      assert.doesNotMatch(r.out, /selected tests|deferred/);
      assert.match(calls(r, "dctestselect").find((c) => c.startsWith("dctestselect run ")), /--phase full /);
      assert.ok(calls(r, "go").some((c) => c.includes(" vet -p 2 ./... ")), r.calls.join("\n"));
    } finally {
      l.cleanup();
    }
  });

  it("is a cannot-run (exit 2), never a pass, without devmap or without a usable plan", () => {
    const missing = lab({ devmap: false });
    try {
      missing.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      missing.setPlan(SELECTED);
      const r = missing.run();
      assert.equal(r.status, 2, r.out);
      assert.match(r.out, /devmap not found/);
      for (const label of ["test plan", "cargo check", "go vet", "selected tests"]) assert.ok(row(r, "SKIP", label), label + "\n" + r.out);
      assert.deepEqual(calls(r, "cargo"), []);
      assert.deepEqual(calls(r, "dctestselect"), []);
      assert.match(r.out, /1 passed · 0 failed · 4 skipped · 2 not applicable of 7 steps/);
    } finally {
      missing.cleanup();
    }
    for (const [name, env, plan] of [["a plan command that fails", { FAKE_EXIT_PLAN: "1" }, SELECTED], ["a plan that is not JSON", {}, "not json"], ["a plan of another schema", {}, { ...SELECTED, schema: 9 }]]) {
      const l = lab();
      try {
        l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
        l.setPlan(plan);
        const r = l.run([], env);
        assert.equal(r.status, 2, name + "\n" + r.out);
        assert.ok(row(r, "SKIP", "test plan") && row(r, "SKIP", "cargo check") && row(r, "SKIP", "selected tests"), name + "\n" + r.out);
        assert.deepEqual(calls(r, "cargo"), [], name);
      } finally {
        l.cleanup();
      }
    }
  });

  it("keeps variables that are already set, and lets --jobs override CARGO_BUILD_JOBS", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.setPlan(SELECTED);
      const preset = { CARGO_BUILD_JOBS: "7", CARGO_INCREMENTAL: "1", CARGO_TARGET_DIR: "/preset/target" };
      let r = l.run([], preset);
      assert.equal(r.status, 0, r.out);
      assert.match(calls(r, "cargo")[0], / \| JOBS=7 INC=1 TARGET=\/preset\/target$/);
      rmSync(l.logFile);
      r = l.run(["--jobs", "2"], preset);
      assert.match(calls(r, "cargo")[0], / \| JOBS=2 INC=1 TARGET=\/preset\/target$/);
    } finally {
      l.cleanup();
    }
  });

  it("fails a format step without stopping the others, and exits 1", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n", "backend/go_orchestrator/a.go": "package a\n" });
      l.setPlan(SELECTED);
      const r = l.run([], { FAKE_GOFMT_OUT: "backend/go_orchestrator/a.go\n" });
      assert.equal(r.status, 1, r.out);
      assert.ok(row(r, "FAIL", "gofmt"), r.out);
      assert.ok(row(r, "PASS", "rustfmt") && row(r, "PASS", "cargo check"), r.out);
      assert.match(r.out, /1 failed/);
    } finally {
      l.cleanup();
    }
  });

  it("--base overrides the merge base", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.commit({ "backend/go_orchestrator/a.go": "package a\n" });
      l.setPlan({ ...SELECTED, selected: [] });
      const r = l.run(["--base", "HEAD~1"]);
      assert.equal(r.status, 0, r.out);
      assert.deepEqual(calls(r, "rustfmt"), []);
      assert.equal(calls(r, "gofmt").length, 1);
      assert.ok(row(r, "N/A", "rustfmt") && row(r, "N/A", "cargo check"), r.out);
    } finally {
      l.cleanup();
    }
  });

  it("checks uncommitted and untracked files with the format steps and says the plan omits them", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.put(path.join(l.repo, "rust/b/src/lib.rs"), "fn b() {}\n");
      l.setPlan({ ...SELECTED, selected: [] });
      const r = l.run();
      // The uncommitted .rs file is format-checked but nothing compiles or tests it,
      // so the gate cannot call the lane verified: exit 2, never 0.
      assert.equal(r.status, 2, r.out);
      assert.ok(row(r, "SKIP", "uncommitted code"), r.out);
      assert.ok(calls(r, "rustfmt")[0].includes(path.join(l.repo, "rust/a/src/lib.rs")));
      assert.ok(calls(r, "rustfmt")[0].includes(path.join(l.repo, "rust/b/src/lib.rs")));
      assert.match(r.out, /the plan covers committed changes only; 1 uncommitted file\(s\) are not in it/);
      // A cannot-run step adds its NOT RUN line on stderr, which the harness appends after stdout,
      // so the count line is the last line of stdout rather than of the combined output.
      assert.match(r.out, /^1 uncommitted\/untracked file\(s\) NOT covered by the plan/m);
    } finally {
      l.cleanup();
    }
  });

  it("is a cannot-run (exit 2), never a pass, when the only Rust or Go changes are uncommitted", () => {
    const l = lab();
    try {
      l.put(path.join(l.repo, "rust/a/src/lib.rs"), "fn a() {}\n");
      l.put(path.join(l.repo, "backend/go_orchestrator/a.go"), "package a\n");
      l.setPlan(SELECTED);
      const r = l.run();
      assert.equal(r.status, 2, r.out);
      assert.ok(row(r, "SKIP", "uncommitted code"), r.out);
      assert.match(r.out, /2 uncommitted Rust\/Go file\(s\)/);
      assert.deepEqual(calls(r, "cargo"), []);
      // Uncommitted prose alone leaves nothing unverified.
      const docs = lab();
      try {
        docs.put(path.join(docs.repo, "README.md"), "changed\n");
        const d = docs.run();
        assert.equal(d.status, 0, d.out);
        assert.ok(row(d, "N/A", "uncommitted code"), d.out);
      } finally {
        docs.cleanup();
      }
    } finally {
      l.cleanup();
    }
  });

  it("--dry-run prints the steps and commands and executes nothing", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n", "backend/go_orchestrator/a.go": "package a\n" });
      l.setPlan(SELECTED);
      const r = l.run(["--dry-run"]);
      assert.equal(r.status, 0, r.out);
      assert.deepEqual(r.calls, []);
      assert.match(r.out, /dry run: nothing is executed/);
      assert.match(r.out, /rustfmt --check --edition 2021 rust\/a\/src\/lib\.rs/);
      assert.match(r.out, /gofmt -l backend\/go_orchestrator\/a\.go/);
      assert.match(r.out, /dctestselect plan --repo .* --base [0-9a-f]{40} --out/);
      assert.match(r.out, /cargo check --locked --all-targets -p <crates from the plan>/);
      assert.match(r.out, /go -C backend\/go_orchestrator vet -p 2 <packages from the plan>/);
      assert.match(r.out, /CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=.*target-lane-lane-test-x/);
      assert.doesNotMatch(r.out, /passed ·/);
    } finally {
      l.cleanup();
    }
  });

  it("--dry-run prints no environment value beyond the four it names", () => {
    const l = lab();
    try {
      l.commit({ "rust/a/src/lib.rs": "fn a() {}\n" });
      l.setPlan(SELECTED);
      const planted = "planted-value-that-must-not-be-logged";
      const r = l.run(["--dry-run"], { LANE_GATE_TEST_PLANTED: planted, MANVI_MAP_BINARY: "/opt/devmap-for-test" });
      assert.equal(r.status, 0, r.out);
      assert.doesNotMatch(r.out, new RegExp(planted));
      assert.match(r.out, /--devmap \/opt\/devmap-for-test /);
    } finally {
      l.cleanup();
    }
  });

  it("dryRunEnvironment keeps only the values the dry run prints", () => {
    const shown = dryRunEnvironment({ CARGO_BUILD_JOBS: "3", CARGO_INCREMENTAL: "0", CARGO_TARGET_DIR: "/t", MANVI_MAP_BINARY: "/d", GITHUB_TOKEN: "x" });
    assert.deepEqual(shown, { CARGO_BUILD_JOBS: "3", CARGO_INCREMENTAL: "0", CARGO_TARGET_DIR: "/t", MANVI_MAP_BINARY: "/d" });
  });

  it("exits 2 for a bad argument and for a base it cannot resolve", () => {
    const l = lab();
    try {
      assert.equal(l.run(["--bogus"]).status, 2);
      const r = l.run(["--base", "no-such-rev"]);
      assert.equal(r.status, 2, r.out);
      assert.match(r.out, /cannot tell what changed/);
    } finally {
      l.cleanup();
    }
  });
});
