import { describe, it, before, after } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { autoRevert, gate, isRevertMessage, pickBaseline, revertBranch, runner } from "./auto-revert.mjs";

const REPO = "o/r";
const WORKFLOWS = fileURLToPath(new URL("../.github/workflows", import.meta.url));
const GIT_ENV = {
  ...process.env,
  GIT_AUTHOR_NAME: "t",
  GIT_AUTHOR_EMAIL: "t@example.invalid",
  GIT_COMMITTER_NAME: "t",
  GIT_COMMITTER_EMAIL: "t@example.invalid",
  GIT_CONFIG_GLOBAL: "/dev/null",
  GIT_CONFIG_NOSYSTEM: "1",
};

/** A workflow run as the API returns it. */
function mkRun({ id, n, sha, conclusion = "success", status = "completed", event = "push", branch = "main", workflow = 7, repo = REPO }) {
  return {
    id,
    run_number: n,
    workflow_id: workflow,
    name: "CI",
    head_sha: sha,
    head_branch: branch,
    event,
    status,
    conclusion,
    html_url: `https://github.com/${REPO}/actions/runs/${id}`,
    repository: { full_name: REPO },
    head_repository: { full_name: repo },
  };
}

/** A gh stand-in: canned answers, every call recorded. */
function fakeGh({ run, runs, jobs = [{ name: "test", conclusion: "failure" }], jobCount = jobs.length, pulls = {}, prs = [], create = () => "https://github.com/o/r/pull/9" }) {
  /** @type {string[][]} */
  const calls = [];
  const gh = (/** @type {string[]} */ args) => {
    calls.push(args);
    const [a, b] = args;
    if (a === "api" && b === `repos/${REPO}/actions/runs/${run.id}`) return JSON.stringify(run);
    if (a === "api" && b === `repos/${REPO}/actions/runs/${run.id}/jobs?per_page=100`) return JSON.stringify({ total_count: jobCount, jobs });
    if (a === "api" && b.startsWith(`repos/${REPO}/actions/workflows/${run.workflow_id}/runs?`)) return JSON.stringify({ workflow_runs: runs });
    const commit = /^repos\/o\/r\/commits\/([0-9a-f]{40})\/pulls$/.exec(b ?? "");
    if (a === "api" && commit) return JSON.stringify(pulls[commit[1]] ?? []);
    if (a === "pr" && b === "list") return JSON.stringify(typeof prs === "function" ? prs(calls) : prs);
    if (a === "pr" && b === "create") return create(args);
    throw new Error(`unexpected gh ${args.join(" ")}`);
  };
  return { gh, calls, created: () => calls.filter((c) => c[0] === "pr" && c[1] === "create") };
}

describe("gate", () => {
  const ok = mkRun({ id: 2, n: 2, sha: "b".repeat(40), conclusion: "failure" });
  it("accepts only a completed failure of a push to main of this repository", () => {
    assert.equal(gate(ok, { repo: REPO, branch: "main" }).ok, true);
  });
  for (const conclusion of ["cancelled", "skipped", "success", "timed_out", "neutral", "action_required", "startup_failure", "stale", null]) {
    it(`never reverts a run that concluded ${conclusion}`, () => {
      assert.equal(gate({ ...ok, conclusion }, { repo: REPO, branch: "main" }).ok, false);
    });
  }
  it("never reverts a run still in progress, on another branch, from another event or a fork", () => {
    for (const bad of [
      { ...ok, status: "in_progress" },
      { ...ok, head_branch: "feature" },
      { ...ok, head_branch: "train/x" },
      { ...ok, event: "pull_request" },
      { ...ok, event: "schedule" },
      { ...ok, event: "workflow_dispatch" },
      { ...ok, head_repository: { full_name: "fork/r" } },
      { ...ok, head_sha: "abc" },
      null,
    ]) {
      assert.equal(gate(bad, { repo: REPO, branch: "main" }).ok, false, JSON.stringify(bad));
    }
  });
});

describe("pickBaseline", () => {
  const failed = mkRun({ id: 10, n: 10, sha: "c".repeat(40), conclusion: "failure" });
  it("measures from the previous completed run, passing over cancelled and skipped ones", () => {
    const green = mkRun({ id: 8, n: 8, sha: "a".repeat(40) });
    const runs = [failed, mkRun({ id: 9, n: 9, sha: "b".repeat(40), conclusion: "cancelled" }), mkRun({ id: 85, n: 8.5, sha: "b".repeat(40), conclusion: "skipped" }), green];
    const got = pickBaseline(runs, failed);
    assert.equal(got.ok, true);
    assert.equal(got.ok && got.baseline.id, 8);
  });
  it("refuses when main was already red", () => {
    const got = pickBaseline([failed, mkRun({ id: 9, n: 9, sha: "b".repeat(40), conclusion: "failure" })], failed);
    assert.equal(got.ok, false);
    assert.match(!got.ok ? got.reason : "", /already red/);
  });
  it("refuses when nothing earlier ran, the same commit passed before, or main is green again", () => {
    assert.match(String(pickBaseline([failed], failed).ok === false && pickBaseline([failed], failed).reason), /no earlier completed run/);
    const same = pickBaseline([failed, mkRun({ id: 9, n: 9, sha: failed.head_sha })], failed);
    assert.equal(same.ok, false);
    assert.match(!same.ok ? same.reason : "", /flaky/);
    const recovered = pickBaseline([mkRun({ id: 11, n: 11, sha: "d".repeat(40) }), failed, mkRun({ id: 9, n: 9, sha: "b".repeat(40) })], failed);
    assert.equal(recovered.ok, false);
    assert.match(!recovered.ok ? recovered.reason : "", /green again/);
  });
  it("ignores other workflows, other branches and other events", () => {
    const others = [
      mkRun({ id: 9, n: 9, sha: "b".repeat(40), workflow: 8 }),
      mkRun({ id: 8, n: 8, sha: "b".repeat(40), branch: "dev" }),
      mkRun({ id: 7, n: 7, sha: "b".repeat(40), event: "workflow_dispatch" }),
    ];
    assert.equal(pickBaseline([failed, ...others], failed).ok, false);
  });
});

describe("isRevertMessage and revertBranch", () => {
  it("knows a revert by subject, by git's body line and by the trailer", () => {
    assert.equal(isRevertMessage('Revert "x"\n\nThis reverts commit abcdef1.'), true);
    assert.equal(isRevertMessage("revert: undo x"), true);
    assert.equal(isRevertMessage("fix: y\n\nThis reverts commit 0123456789abcdef0123456789abcdef01234567."), true);
    assert.equal(isRevertMessage("fix: y\n\nAuto-revert-of: " + "a".repeat(40)), true);
    assert.equal(isRevertMessage("fix: reverting the cache is a non-goal"), false);
    assert.equal(isRevertMessage("Reverted-by-hand is not a word here"), false);
  });
  it("names the branch after the failed head and refuses anything else", () => {
    assert.equal(revertBranch("a".repeat(40)), "revert/" + "a".repeat(40));
    assert.throws(() => revertBranch("main"));
  });
});

describe("autoRevert against a real repository", () => {
  /** @type {string} */ let tmp;
  before(() => {
    tmp = mkdtempSync(path.join(tmpdir(), "auto-revert-"));
  });
  after(() => rmSync(tmp, { recursive: true, force: true }));

  /** A bare origin, a work tree that pushes to it, and a fresh CI clone. */
  function fixture(name) {
    const root = path.join(tmp, name);
    const origin = path.join(root, "origin.git");
    const work = path.join(root, "work");
    runner("git", tmp, GIT_ENV)(["init", "--quiet", "--bare", "-b", "main", origin]);
    runner("git", tmp, GIT_ENV)(["init", "--quiet", "-b", "main", work]);
    const git = runner("git", work, GIT_ENV);
    git(["remote", "add", "origin", origin]);
    const commit = (/** @type {Record<string, string>} */ files, /** @type {string} */ msg) => {
      for (const [f, body] of Object.entries(files)) writeFileSync(path.join(work, f), body);
      git(["add", "-A"]);
      git(["commit", "--quiet", "-m", msg]);
      return git(["rev-parse", "HEAD"]);
    };
    const push = () => git(["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
    const ci = () => {
      const dir = path.join(root, `ci-${Math.random().toString(36).slice(2)}`);
      runner("git", tmp, GIT_ENV)(["clone", "--quiet", origin, dir]);
      return runner("git", dir, GIT_ENV);
    };
    const remote = runner("git", origin, GIT_ENV);
    return { git, commit, push, ci, remote };
  }

  function lines() {
    /** @type {string[]} */
    const out = [];
    return { out, log: (/** @type {string} */ l) => out.push(l), text: () => out.join("\n") };
  }

  it("reverts the one commit of the push, on revert/<sha>, and opens a pull request", () => {
    const f = fixture("single");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: break it");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 0, log.text());
    const branch = `revert/${b}`;
    assert.equal(f.remote(["rev-parse", `${branch}^{tree}`]), f.remote(["rev-parse", `${a}^{tree}`]), "the revert must restore the baseline's tree");
    assert.equal(f.remote(["rev-parse", `${branch}^`]), b, "the revert must sit on the tip of main");
    const msg = f.remote(["log", "-1", "--format=%B", branch]);
    assert.match(msg, /^Revert "feat: break it"/);
    assert.match(msg, new RegExp(`Auto-revert-of: ${b}`));
    assert.equal(f.remote(["rev-parse", "main"]), b, "main must not move");
    const [create] = gh.created();
    assert.ok(create, log.text());
    assert.deepEqual(create.slice(0, 8), ["pr", "create", "--repo", REPO, "--base", "main", "--head", branch]);
    assert.match(create[create.indexOf("--body") + 1], /approval-required/);

    // Idempotent: the same failure again, with the pull request now listed,
    // neither pushes nor opens anything.
    const before_ = f.remote(["rev-parse", branch]);
    const again = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })], prs: [{ number: 9, state: "CLOSED", url: "https://github.com/o/r/pull/9" }] });
    const log2 = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: again.gh, git: f.ci(), log: log2.log }), 0);
    assert.match(log2.text(), /already proposed: #9 \(CLOSED\)/);
    assert.equal(again.created().length, 0);
    assert.equal(f.remote(["rev-parse", branch]), before_);

    // A pushed branch with no pull request (an earlier refusal) is reused,
    // not rebuilt, and the pull request is opened from it.
    const retry = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log3 = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: retry.gh, git: f.ci(), log: log3.log }), 0, log3.text());
    assert.equal(f.remote(["rev-parse", branch]), before_);
    assert.equal(retry.created().length, 1);
  });

  it("does not revert when no job failed: a job that got no machine says nothing about the commit", () => {
    const f = fixture("no-runner");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: fine");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const runs = [run, mkRun({ id: 1, n: 1, sha: a })];
    const jobs = [{ name: "linux", conclusion: "success" }, { name: "macos", conclusion: "cancelled" }, { name: "publish", conclusion: "skipped" }];
    const go = (/** @type {any} */ more) => {
      const gh = fakeGh({ run, runs, jobs, ...more });
      const log = lines();
      const code = autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log });
      return { code, text: log.text(), created: gh.created().length };
    };
    const got = go({});
    assert.equal(got.code, 0, got.text);
    assert.match(got.text, /not reverting: no job of run 2 failed \(macos: cancelled\)/);
    assert.equal(got.created, 0);
    // A list that is not complete can hide the failed job: that is no answer.
    const cut = go({ jobCount: 101 });
    assert.equal(cut.code, 2, cut.text);
    assert.match(cut.text, /listed 3 of 101 jobs/);
    assert.equal(f.remote(["ls-remote", "--heads", ".", "refs/heads/revert/*"]), "");
  });

  it("dry run prints the culprit and the diff and pushes and opens nothing", () => {
    const f = fixture("dry");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: break it");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: true }, { gh: gh.gh, git: f.ci(), log: log.log }), 0, log.text());
    assert.match(log.text(), new RegExp(`culprit:\\n  ${b} feat: break it`));
    assert.match(log.text(), /^-two$/m);
    assert.match(log.text(), /^\+one$/m);
    assert.match(log.text(), /dry run: would push and open/);
    // Repository content is printed with workflow commands stopped.
    const stop = /^::stop-commands::([0-9a-f-]{36})$/m.exec(log.text());
    assert.ok(stop, log.text());
    const quiet = log.text().slice(stop.index, log.text().indexOf(`::${stop[1]}::`));
    assert.ok(quiet.length > 0 && log.text().includes(`::${stop[1]}::`), "stop-commands is never resumed");
    assert.match(quiet, /^-two$/m);
    assert.match(quiet, /feat: break it/);
    assert.equal(f.remote(["ls-remote", "--heads", ".", "refs/heads/revert/*"]), "");
    assert.equal(gh.created().length, 0);
  });

  it("reverts a push of several commits whole, a merge against its first parent, and says it did not bisect", () => {
    const f = fixture("multi");
    const a = f.commit({ "f.txt": "one\n", "g.txt": "g\n" }, "base");
    f.push();
    f.git(["checkout", "--quiet", "-b", "topic"]);
    f.commit({ "g.txt": "g2\n" }, "topic 1");
    f.commit({ "h.txt": "h\n" }, "topic 2");
    f.git(["checkout", "--quiet", "main"]);
    f.git(["merge", "--quiet", "--no-ff", "-m", "Merge topic", "topic"]);
    const c = f.commit({ "f.txt": "two\n" }, "direct");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: c, conclusion: "failure" });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 0, log.text());
    assert.equal(f.remote(["rev-parse", `revert/${c}^{tree}`]), f.remote(["rev-parse", `${a}^{tree}`]));
    assert.match(log.text(), /2 suspects, reverted together \(not bisected\)/);
    const [create] = gh.created();
    assert.match(create[create.indexOf("--title") + 1], /^Revert 2 commits pushed to main/);
    assert.match(create[create.indexOf("--body") + 1], /were not bisected/);
    assert.match(create[create.indexOf("--body") + 1], /merge; reverted against its first parent/);
  });

  it("never reverts a revert: by message anywhere in the range, or by the pull request's revert/ branch", () => {
    const f = fixture("loop");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    f.git(["checkout", "--quiet", "-b", "topic"]);
    f.commit({ "f.txt": "two\n" }, 'Revert "something"');
    f.git(["checkout", "--quiet", "main"]);
    f.git(["merge", "--quiet", "--no-ff", "-m", "Merge pull request #3 from o/topic", "topic"]);
    const m = f.git(["rev-parse", "HEAD"]);
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: m, conclusion: "failure" });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 0);
    assert.match(log.text(), /not reverting: .* is a revert/);
    assert.equal(gh.created().length, 0);
    assert.equal(f.remote(["ls-remote", "--heads", ".", "refs/heads/revert/*"]), "");

    // A squash merge rewrites the message; the pull request's head ref still tells.
    const g = fixture("loop-squash");
    const a2 = g.commit({ "f.txt": "one\n" }, "base");
    g.push();
    const s = g.commit({ "f.txt": "two\n" }, "Undo the cache change (#12)");
    g.push();
    const run2 = mkRun({ id: 2, n: 2, sha: s, conclusion: "failure" });
    const gh2 = fakeGh({ run: run2, runs: [run2, mkRun({ id: 1, n: 1, sha: a2 })], pulls: { [s]: [{ number: 12, head: { ref: `revert/${a2}` } }] } });
    const log2 = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh2.gh, git: g.ci(), log: log2.log }), 0);
    assert.match(log2.text(), /came from pull request #12 on revert\//);
    assert.equal(gh2.created().length, 0);
  });

  it("does nothing for a cancelled run or an already-red main, and never touches git for them", () => {
    const sha = "b".repeat(40);
    const git = () => {
      throw new Error("git must not run");
    };
    for (const [run, runs, why] of [
      [mkRun({ id: 2, n: 2, sha, conclusion: "cancelled" }), [], /concluded cancelled/],
      [mkRun({ id: 2, n: 2, sha, conclusion: "skipped" }), [], /concluded skipped/],
      [mkRun({ id: 2, n: 2, sha, conclusion: "failure", branch: "feature" }), [], /not main/],
      [mkRun({ id: 2, n: 2, sha, conclusion: "failure" }), [mkRun({ id: 1, n: 1, sha: "a".repeat(40), conclusion: "failure" })], /already red/],
    ]) {
      const gh = fakeGh({ run, runs });
      const log = lines();
      assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git, log: log.log }), 0);
      assert.match(log.text(), why);
      assert.equal(gh.created().length, 0);
    }
  });

  it("fails loudly, pushing nothing, when the revert does not apply to the tip of main", () => {
    const f = fixture("conflict");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: break it");
    f.push();
    f.commit({ "f.txt": "three\n" }, "later change to the same line");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })] });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 1);
    assert.match(log.text(), /::error::the revert of .* does not apply/);
    assert.equal(f.remote(["ls-remote", "--heads", ".", "refs/heads/revert/*"]), "");
    assert.equal(gh.created().length, 0);
  });

  it("keeps the pushed branch and names the repository setting when GITHUB_TOKEN may not open the pull request", () => {
    const f = fixture("refused");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: break it");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const refused = Object.assign(new Error("exit 1"), { stderr: "GitHub Actions is not permitted to create or approve pull requests." });
    const gh = fakeGh({ run, runs: [run, mkRun({ id: 1, n: 1, sha: a })], create: () => { throw refused; } });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 1);
    assert.match(log.text(), /Allow GitHub Actions to create and approve pull requests/);
    assert.match(log.text(), new RegExp(`compare/main\\.\\.\\.revert/${b}`));
    assert.notEqual(f.remote(["ls-remote", "--heads", ".", `refs/heads/revert/${b}`]), "");
  });

  it("leaves the pull request to a concurrent run that opened it first", () => {
    const f = fixture("race");
    const a = f.commit({ "f.txt": "one\n" }, "base");
    f.push();
    const b = f.commit({ "f.txt": "two\n" }, "feat: break it");
    f.push();
    const run = mkRun({ id: 2, n: 2, sha: b, conclusion: "failure" });
    const opened = [{ number: 9, state: "OPEN", url: "https://github.com/o/r/pull/9" }];
    const gh = fakeGh({
      run,
      runs: [run, mkRun({ id: 1, n: 1, sha: a })],
      // Empty before the create; the other run's pull request after it.
      prs: (calls) => (calls.some((c) => c[0] === "pr" && c[1] === "create") ? opened : []),
      create: () => {
        throw Object.assign(new Error("exit 1"), { stderr: "a pull request for branch already exists" });
      },
    });
    const log = lines();
    assert.equal(autoRevert({ repo: REPO, runId: "2", dryRun: false }, { gh: gh.gh, git: f.ci(), log: log.log }), 0, log.text());
    assert.match(log.text(), /a concurrent run opened https:\/\/github.com\/o\/r\/pull\/9/);
    assert.doesNotMatch(log.text(), /::error::/);
  });

  it("exits 2 on bad input or an API that cannot answer", () => {
    const log = lines();
    const none = { gh: () => "{}", git: () => "", log: log.log };
    assert.equal(autoRevert({ repo: "not a repo", runId: "1", dryRun: true }, none), 2);
    assert.equal(autoRevert({ repo: REPO, runId: "1; rm -rf /", dryRun: true }, none), 2);
    const down = { gh: () => { throw new Error("HTTP 502"); }, git: () => "", log: log.log };
    assert.equal(autoRevert({ repo: REPO, runId: "1", dryRun: true }, down), 2);
    assert.match(log.text(), /could not run: HTTP 502/);
  });
});

describe("auto-revert.yml", () => {
  const yaml = readFileSync(path.join(WORKFLOWS, "auto-revert.yml"), "utf8");
  const code = yaml.split("\n").filter((l) => !l.trimStart().startsWith("#")).join("\n");
  const head = code.slice(0, code.search(/^jobs\s*:/m));

  it("watches workflows by names that exist, including every required check's and every main-only full run's", () => {
    const block = /^ {4}workflows:\n((?: {6}- .*\n)+)/m.exec(head);
    assert.ok(block, "no workflows: list under workflow_run");
    const watched = [...block[1].matchAll(/- "([^"]+)"/g)].map((m) => m[1]);
    const names = new Map();
    for (const file of readdirSync(WORKFLOWS).filter((n) => /\.ya?ml$/.test(n))) {
      const m = /^name:\s*"?([^"\n]+?)"?\s*$/m.exec(readFileSync(path.join(WORKFLOWS, file), "utf8"));
      if (m) names.set(m[1], file);
    }
    for (const w of watched) assert.ok(names.has(w), `auto-revert watches "${w}", which no workflow is named: workflow_run would never fire for it`);
    // ci.yml (test), codeql.yml (Analyze), npm-publish.yml (Verify package) hold
    // the ruleset's required checks; the others run more on main than on a PR.
    for (const file of ["ci.yml", "codeql.yml", "npm-publish.yml", "selected-tests.yml", "rust.yml", "analysis-plane.yml"]) {
      assert.ok(watched.some((w) => names.get(w) === file), `auto-revert does not watch ${file}`);
    }
  });

  it("fires only on a completed run on main, and can be run by hand", () => {
    assert.match(head, /^ {4}types: \[completed\]$/m);
    assert.match(head, /^ {4}branches: \[main\]$/m);
    assert.doesNotMatch(head, /^ {2}(pull_request|pull_request_target|push)\s*:/m);
    assert.match(head, /^ {2}workflow_dispatch:\n {4}inputs:\n/m);
    assert.match(head, /^ {6}dry_run:\n(?: {8}.*\n)*? {8}default: true$/m, "a dispatch must default to a dry run");
    assert.match(head, /^permissions: \{\}$/m);
    assert.match(head, /^ {2}cancel-in-progress: false$/m);
  });

  it("gates the job on the event, holds only the grants it needs, and dry-runs off main", () => {
    const cond = /^ {4}if: (.*)$/m.exec(code)?.[1] ?? "";
    for (const want of ["github.event.workflow_run.event == 'push'", "github.event.workflow_run.head_branch == 'main'", "github.event.workflow_run.conclusion == 'failure'"]) {
      assert.ok(cond.includes(want), `the job condition lacks ${want}: ${cond}`);
    }
    const perms = /^ {4}permissions:\n((?: {6}.*\n)+)/m.exec(code)?.[1] ?? "";
    assert.deepEqual(perms.trim().split("\n").map((l) => l.trim()).sort(), ["actions: read", "contents: write", "pull-requests: write"]);
    assert.match(code, /DRY_RUN: \$\{\{ github\.event_name == 'workflow_dispatch' && \(inputs\.dry_run \|\| github\.ref != 'refs\/heads\/main'\) && 'true' \|\| 'false' \}\}/);
    assert.match(code, /run: node scripts\/auto-revert\.mjs$/m);
    assert.doesNotMatch(code, /secrets\./, "only GITHUB_TOKEN: no PAT or other secret");
  });
});
