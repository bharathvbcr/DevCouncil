#!/usr/bin/env node
/**
 * Propose reverting the push that turned main red.
 *
 * auto-revert.yml runs this when a watched workflow's run on a push to main
 * concludes `failure` (or by hand, with a run id). It never pushes to main:
 * main's ruleset requires a reviewed pull request, so the most it does is push
 * `revert/<head sha>` and open a pull request from it.
 *
 * What it reverts, and when it does nothing:
 *
 *   - Only a completed run whose conclusion is `failure`, on a push to main of
 *     this repository. Cancelled, skipped, timed-out, neutral, startup-failure
 *     and action-required runs are never reverted: they say nothing certain
 *     about the commit.
 *   - Only when a job of that run failed. GitHub also calls a run failed when a
 *     job was cancelled because no machine took it, and no test ran there.
 *   - Only when the same workflow's previous completed push run on main (the
 *     baseline) succeeded, at another commit. A red baseline means main was
 *     already red; the same commit passing earlier means the failure is flaky.
 *     A later green run of the workflow means main recovered. All three stop.
 *   - The suspects are the first-parent commits from the baseline's head to the
 *     failing head. One commit is the culprit. Several (a rebase merge, a
 *     push of several commits, or pushes a paths filter kept this workflow
 *     from running on) are reverted together and the pull request says so: it
 *     does not bisect, because bisecting means running the suspect code in a
 *     job that holds contents: write. A merge commit is reverted against its
 *     first parent.
 *   - Never a revert: any suspect, or any commit a suspect merged, whose
 *     subject starts with "Revert", or that carries an Auto-revert-of trailer,
 *     or whose pull request came from a revert/ branch, stops it. A revert that
 *     breaks main is for a person to judge.
 *   - Never twice: a pull request in any state from revert/<head sha> stops it,
 *     and an existing branch of that name is reused, not overwritten.
 *
 * With DRY_RUN=true it prints the decision, the suspects and the revert's diff,
 * and pushes and opens nothing.
 *
 * Environment: REPO (owner/name), RUN_ID, DRY_RUN ("true" or "false"),
 * GH_TOKEN for gh, and optionally BASE_BRANCH (default main).
 *
 * Exit codes: 0 decided (a revert proposed, or nothing to do and why) · 1 a
 * revert was due and could not be completed (it does not apply, the push or
 * the pull request was refused) · 2 the check could not run (bad input, an API
 * or git failure). 1 and 2 leave the workflow run red.
 */
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SHA = /^[0-9a-f]{40}$/;
const BOT_NAME = "github-actions[bot]";
const BOT_EMAIL = "41898282+github-actions[bot]@users.noreply.github.com";
/** Runs listed when looking for the baseline: one API page. */
export const RUNS_PAGE = 100;

/** @param {string} sha */
const short = (sha) => String(sha).slice(0, 7);

/**
 * Whether a workflow run is one this tool may act on at all.
 *
 * @param {any} run the run object from GET /repos/{repo}/actions/runs/{id}
 * @param {{ repo: string, branch: string }} where
 * @returns {{ ok: boolean, reason: string }}
 */
export function gate(run, { repo, branch }) {
  if (!run || typeof run !== "object") return { ok: false, reason: "no workflow run to examine" };
  if (run.status !== "completed") return { ok: false, reason: `run ${run.id} is ${run.status}, not completed` };
  if (run.conclusion !== "failure") {
    return { ok: false, reason: `run ${run.id} concluded ${run.conclusion ?? "nothing"}; only a failure is reverted` };
  }
  if (run.event !== "push") return { ok: false, reason: `run ${run.id} was triggered by ${run.event}, not a push` };
  if (run.head_branch !== branch) {
    return { ok: false, reason: `run ${run.id} ran on ${run.head_branch}, not ${branch}` };
  }
  if (run.repository?.full_name !== repo || run.head_repository?.full_name !== repo) {
    return { ok: false, reason: `run ${run.id} is not a run of ${repo} on its own branch` };
  }
  if (typeof run.head_sha !== "string" || !SHA.test(run.head_sha)) {
    return { ok: false, reason: `run ${run.id} has no commit id` };
  }
  return { ok: true, reason: "" };
}

/**
 * The run this failure is measured against: the same workflow's previous
 * completed push run on the same branch, cancelled and skipped runs passed
 * over. It must have succeeded, at another commit, and no later run may have
 * succeeded since.
 *
 * @param {any[]} runs GET /repos/{repo}/actions/workflows/{id}/runs, newest first
 * @param {any} run the failed run
 * @returns {{ ok: true, baseline: any } | { ok: false, reason: string }}
 */
export function pickBaseline(runs, run) {
  const same = runs.filter(
    (r) =>
      r.id !== run.id &&
      r.workflow_id === run.workflow_id &&
      r.event === "push" &&
      r.head_branch === run.head_branch &&
      r.status === "completed" &&
      r.conclusion !== "cancelled" &&
      r.conclusion !== "skipped",
  );
  const recovered = same
    .filter((r) => r.run_number > run.run_number && r.conclusion === "success")
    .sort((a, b) => a.run_number - b.run_number)[0];
  if (recovered) {
    return { ok: false, reason: `main is green again: run #${recovered.run_number} at ${short(recovered.head_sha)} succeeded` };
  }
  const earlier = same.filter((r) => r.run_number < run.run_number).sort((a, b) => b.run_number - a.run_number)[0];
  if (!earlier) {
    const scope = runs.length >= RUNS_PAGE ? ` among the ${RUNS_PAGE} most recent runs` : "";
    return { ok: false, reason: `no earlier completed run of this workflow on ${run.head_branch}${scope}, so nothing shows main was green before` };
  }
  if (earlier.conclusion !== "success") {
    return {
      ok: false,
      reason: `main was already red: run #${earlier.run_number} at ${short(earlier.head_sha)} concluded ${earlier.conclusion}`,
    };
  }
  if (earlier.head_sha === run.head_sha) {
    return { ok: false, reason: `the same commit passed in run #${earlier.run_number}; a flaky failure is not reverted` };
  }
  return { ok: true, baseline: earlier };
}

/**
 * Whether a commit message is a revert, by hand or by this tool.
 *
 * @param {string} message
 */
export function isRevertMessage(message) {
  const subject = String(message).split("\n", 1)[0].trim();
  return /^Revert\b/i.test(subject) || /^Auto-revert-of:\s/m.test(message) || /^This reverts commit [0-9a-f]{7,40}\b/m.test(message);
}

/**
 * The branch a revert of the push ending at `headSha` is proposed from.
 *
 * @param {string} headSha
 */
export function revertBranch(headSha) {
  if (!SHA.test(headSha)) throw new Error(`not a commit id: ${headSha}`);
  return `revert/${headSha}`;
}

/**
 * The commit message and pull request of a revert.
 *
 * @param {{ sha: string, subject: string, parents: string[] }[]} suspects newest first
 * @param {{ run: any, baseline: any, workflow: string, base: string }} ctx
 */
export function describe(suspects, { run, baseline, workflow, base }) {
  const head = run.head_sha;
  const title =
    suspects.length === 1
      ? `Revert "${suspects[0].subject}"`
      : `Revert ${suspects.length} commits pushed to ${base} (${short(baseline.head_sha)}..${short(head)})`;
  const lines = suspects.map((s) => `This reverts commit ${s.sha}${s.parents.length > 1 ? " (a merge, against its first parent)" : ""}: ${s.subject}`);
  const why = `${workflow} failed on ${base} at ${short(head)}: ${run.html_url}\nIts previous run, #${baseline.run_number} at ${short(baseline.head_sha)}, passed.`;
  const message = `${title}\n\n${lines.join("\n")}\n\n${why}\n\nAuto-revert-of: ${head}\n`;
  const body = [
    `**${workflow}** failed on \`${base}\` at ${head}: ${run.html_url}`,
    `Its previous run, [#${baseline.run_number}](${baseline.html_url}) at ${baseline.head_sha}, passed.`,
    "",
    suspects.length === 1
      ? "One commit separates the two runs, so it is the culprit:"
      : `${suspects.length} first-parent commits separate the two runs. They were not bisected (that would run the suspect code in a job that can push), so this reverts all of them; drop the ones that are not at fault before merging:`,
    "",
    ...suspects.map((s) => `- ${s.sha} ${s.subject}${s.parents.length > 1 ? " (merge; reverted against its first parent)" : ""}`),
    "",
    "Opened by auto-revert.yml with the workflow's GITHUB_TOKEN. Its pull_request runs start in an approval-required state: a maintainer approves them before the required checks report.",
    "Close this pull request if these commits are not at fault. auto-revert.yml will not open another for the same push: a pull request in any state from this branch stops it.",
    "",
    `Auto-revert-of: ${head}`,
  ].join("\n");
  return { title, message, body };
}

class Refusal extends Error {}

/**
 * @typedef {{ gh: (args: string[]) => string, git: (args: string[]) => string, log: (line: string) => void }} Deps
 */

/**
 * The whole decision and, unless a dry run, the revert.
 *
 * @param {{ repo: string, runId: string, dryRun: boolean, base?: string }} opts
 * @param {Deps} deps
 * @returns {number} the exit code
 */
export function autoRevert(opts, { gh, git, log }) {
  const base = opts.base ?? "main";
  const notice = (/** @type {string} */ m) => log(`::notice::${m.replace(/\r?\n/g, " ")}`);
  const error = (/** @type {string} */ m) => log(`::error::${m.replace(/\r?\n/g, "%0A")}`);
  const json = (/** @type {string[]} */ args) => JSON.parse(gh(args));
  if (!/^[^/\s]+\/[^/\s]+$/.test(opts.repo ?? "")) {
    error(`REPO must be owner/name, got ${JSON.stringify(opts.repo)}`);
    return 2;
  }
  if (!/^\d+$/.test(String(opts.runId ?? ""))) {
    error(`RUN_ID must be a workflow run id, got ${JSON.stringify(opts.runId)}`);
    return 2;
  }
  const mode = opts.dryRun ? "dry run: " : "";
  try {
    const run = json(["api", `repos/${opts.repo}/actions/runs/${opts.runId}`]);
    const gated = gate(run, { repo: opts.repo, branch: base });
    if (!gated.ok) throw new Refusal(gated.reason);
    const workflow = String(run.name ?? run.path ?? `workflow ${run.workflow_id}`);
    const listed = json([
      "api",
      `repos/${opts.repo}/actions/workflows/${run.workflow_id}/runs?branch=${encodeURIComponent(base)}&event=push&per_page=${RUNS_PAGE}`,
    ]).workflow_runs;
    if (!Array.isArray(listed)) throw new Error("the workflow's runs did not list");
    const picked = pickBaseline(listed, run);
    if (!picked.ok) throw new Refusal(picked.reason);
    const baseline = picked.baseline;
    const ran = json(["api", `repos/${opts.repo}/actions/runs/${run.id}/jobs?per_page=100`]);
    if (!Array.isArray(ran.jobs)) throw new Error("the run's jobs did not list");
    if (!ran.jobs.some((/** @type {any} */ j) => j.conclusion === "failure")) {
      if (ran.total_count !== ran.jobs.length) {
        throw new Error(`listed ${ran.jobs.length} of ${ran.total_count} jobs of run ${run.id}, and none of them failed`);
      }
      const ended = ran.jobs.filter((/** @type {any} */ j) => j.conclusion !== "success" && j.conclusion !== "skipped");
      throw new Refusal(`no job of run ${run.id} failed (${ended.map((/** @type {any} */ j) => `${j.name}: ${j.conclusion}`).join(", ")})`);
    }
    if (!SHA.test(baseline.head_sha)) throw new Error(`baseline run ${baseline.id} has no commit id`);

    git(["fetch", "--no-tags", "--quiet", "origin", `+refs/heads/${base}:refs/remotes/origin/${base}`]);
    const tip = `refs/remotes/origin/${base}`;
    for (const sha of [baseline.head_sha, run.head_sha]) {
      if (!ancestor(git, sha, tip)) throw new Refusal(`${short(sha)} is not on ${base} any more (a force push?)`);
    }
    if (!ancestor(git, baseline.head_sha, run.head_sha)) {
      throw new Refusal(`the baseline ${short(baseline.head_sha)} is not an ancestor of ${short(run.head_sha)}`);
    }
    const range = `${baseline.head_sha}..${run.head_sha}`;
    const suspects = lines(git(["rev-list", "--first-parent", range])).map((sha) => {
      const [, ...parents] = git(["rev-list", "--parents", "-n", "1", sha]).split(/\s+/);
      return { sha, parents, subject: git(["log", "-1", "--format=%s", sha]) };
    });
    if (suspects.length === 0) throw new Refusal(`no commit between ${short(baseline.head_sha)} and ${short(run.head_sha)}`);

    // Loop guard: every commit in the range, merged ones included, and the
    // pull request each first-parent commit came from.
    for (const sha of lines(git(["rev-list", range]))) {
      if (isRevertMessage(git(["log", "-1", "--format=%B", sha]))) {
        throw new Refusal(`${short(sha)} is a revert; a revert that breaks ${base} is not reverted automatically`);
      }
    }
    for (const s of suspects) {
      const pulls = json(["api", `repos/${opts.repo}/commits/${s.sha}/pulls`]);
      if (!Array.isArray(pulls)) throw new Error(`the pull requests of ${short(s.sha)} did not list`);
      const fromRevert = pulls.find((p) => String(p?.head?.ref ?? "").startsWith("revert/"));
      if (fromRevert) {
        throw new Refusal(`${short(s.sha)} came from pull request #${fromRevert.number} on ${fromRevert.head.ref}; a revert is not reverted automatically`);
      }
    }

    const branch = revertBranch(run.head_sha);
    const prs = json(["pr", "list", "--repo", opts.repo, "--head", branch, "--state", "all", "--json", "number,state,url"]);
    if (!Array.isArray(prs)) throw new Error("the pull requests of the revert branch did not list");
    if (prs.length > 0) throw new Refusal(`already proposed: ${prs.map((p) => `#${p.number} (${p.state}) ${p.url}`).join(", ")}`);
    const branchExists = git(["ls-remote", "--heads", "origin", `refs/heads/${branch}`]) !== "";

    const text = describe(suspects, { run, baseline, workflow, base });
    log(`${mode}${workflow} run ${run.id} failed at ${run.head_sha}; baseline run ${baseline.id} passed at ${baseline.head_sha}`);
    // Commit subjects and the diff are repository content: the runner must not
    // read a line of them as a workflow command in a job that can push.
    const quiet = randomUUID();
    log(`::stop-commands::${quiet}`);
    log(`${mode}${suspects.length === 1 ? "culprit" : `${suspects.length} suspects, reverted together (not bisected)`}:`);
    for (const s of suspects) log(`  ${s.sha} ${s.subject}${s.parents.length > 1 ? " (merge)" : ""}`);

    // A dry run always builds the revert, locally, so it can print the diff.
    if (!branchExists || opts.dryRun) {
      git(["checkout", "--quiet", "--detach", tip]);
      try {
        for (const s of suspects) {
          git(["revert", "--no-commit", ...(s.parents.length > 1 ? ["-m", "1"] : []), s.sha]);
        }
      } catch (e) {
        git(["reset", "--quiet", "--hard", tip]);
        log(`::${quiet}::`);
        error(`the revert of ${range} does not apply to the tip of ${base}; revert by hand.\n${message(e)}`);
        return 1;
      }
      if (git(["diff", "--cached", "--name-only", tip]) === "") {
        log(`::${quiet}::`);
        throw new Refusal(`reverting ${range} changes nothing on the tip of ${base}: it is already undone`);
      }
      git(["commit", "--quiet", "--no-verify", "-m", text.message]);
      log(git(["show", "--stat", "--patch", "--format=fuller", "HEAD"]));
    }
    log(`::${quiet}::`);
    if (branchExists) log(`${branch} already exists on origin; it is reused, not rebuilt`);
    if (opts.dryRun) {
      notice(`dry run: would ${branchExists ? "open a pull request from the existing" : "push and open a pull request from"} ${branch}; nothing was pushed or opened`);
      return 0;
    }
    if (!branchExists) {
      try {
        git(["push", "--quiet", "origin", `HEAD:refs/heads/${branch}`]);
      } catch (e) {
        if (git(["ls-remote", "--heads", "origin", `refs/heads/${branch}`]) !== "") {
          notice(`${branch} was pushed by a concurrent run; leaving the pull request to it`);
          return 0;
        }
        const workflowFiles = git(["diff", "--name-only", tip, "HEAD", "--", ".github/workflows"]);
        error(
          `pushing ${branch} was refused.${workflowFiles ? ` The revert changes ${workflowFiles.split("\n").join(", ")}, and GITHUB_TOKEN cannot push a change to a workflow file; revert by hand.` : ""}\n${message(e)}`,
        );
        return 1;
      }
    }
    try {
      const url = gh(["pr", "create", "--repo", opts.repo, "--base", base, "--head", branch, "--title", text.title, "--body", text.body]);
      notice(`opened ${url}; its checks wait for a maintainer to approve the workflow runs`);
      return 0;
    } catch (e) {
      // Two watched workflows failing on one push can both get here; the
      // second create is refused because the first succeeded.
      const opened = json(["pr", "list", "--repo", opts.repo, "--head", branch, "--state", "all", "--json", "number,state,url"]);
      if (Array.isArray(opened) && opened.length > 0) {
        notice(`a concurrent run opened ${opened.map((p) => p.url).join(", ")}`);
        return 0;
      }
      error(
        `${branch} is pushed but the pull request was refused. If the repository's "Allow GitHub Actions to create and approve pull requests" setting is off, GITHUB_TOKEN cannot open one; open it by hand: https://github.com/${opts.repo}/compare/${base}...${branch}?expand=1\n${message(e)}`,
      );
      return 1;
    }
  } catch (e) {
    if (e instanceof Refusal) {
      notice(`${mode}not reverting: ${e.message}`);
      return 0;
    }
    error(`auto-revert could not run: ${message(e)}`);
    return 2;
  }
}

/** @param {(args: string[]) => string} git @param {string} a @param {string} b */
function ancestor(git, a, b) {
  try {
    git(["merge-base", "--is-ancestor", a, b]);
    return true;
  } catch {
    return false;
  }
}

/** @param {string} text */
function lines(text) {
  return text.split("\n").map((l) => l.trim()).filter(Boolean);
}

/** @param {unknown} e */
function message(e) {
  if (e && typeof e === "object") {
    const err = /** @type {{ stderr?: unknown, message?: unknown }} */ (e);
    const stderr = err.stderr ? String(err.stderr).trim() : "";
    return stderr || String(err.message ?? e);
  }
  return String(e);
}

/**
 * Runs a command with no shell; stdout trimmed. A non-zero exit throws with
 * the command's stderr attached.
 *
 * @param {string} cmd
 * @param {string} cwd
 * @param {NodeJS.ProcessEnv} env
 * @returns {(args: string[]) => string}
 */
export function runner(cmd, cwd, env) {
  return (args) =>
    execFileSync(cmd, args, { cwd, env, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], maxBuffer: 64 * 1024 * 1024, timeout: 120_000 }).trim();
}

export function main() {
  const cwd = process.cwd();
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: BOT_NAME,
    GIT_AUTHOR_EMAIL: BOT_EMAIL,
    GIT_COMMITTER_NAME: BOT_NAME,
    GIT_COMMITTER_EMAIL: BOT_EMAIL,
    GH_PROMPT_DISABLED: "1",
  };
  const dry = process.env.DRY_RUN;
  if (dry !== "true" && dry !== "false") {
    console.log(`::error::DRY_RUN must be "true" or "false", got ${JSON.stringify(dry)}`);
    return 2;
  }
  return autoRevert(
    { repo: process.env.REPO ?? "", runId: process.env.RUN_ID ?? "", dryRun: dry === "true", base: process.env.BASE_BRANCH || "main" },
    { gh: runner("gh", cwd, env), git: runner("git", cwd, env), log: (line) => console.log(line) },
  );
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = main();
}
