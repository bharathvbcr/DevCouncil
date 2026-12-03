#!/usr/bin/env node
/**
 * The cheap gate for one lane: what a lane runs before it hands work to the
 * merge train, which runs the full gate once per batch (ci:local).
 *
 *   node scripts/lane-gate.mjs                 check what this branch changed
 *   node scripts/lane-gate.mjs --base <rev>    measure from <rev>, not merge-base(main, HEAD)
 *   node scripts/lane-gate.mjs --jobs <n>      CARGO_BUILD_JOBS for every child
 *   node scripts/lane-gate.mjs --dry-run       print the steps and commands; run nothing
 *
 * Changed files are the committed diff base..HEAD plus uncommitted and
 * untracked files. Steps, in order:
 *
 *   rustfmt            rustfmt --check on the changed .rs files under rust/
 *   gofmt              the go.mod toolchain's gofmt -l on the changed .go files
 *   test plan          dctestselect plan: the crates and packages the change reaches
 *   cargo check        cargo check --locked --all-targets for the plan's crates
 *   go vet             go vet for the plan's packages
 *   selected tests     dctestselect run --phase selected
 *
 * A step with nothing to do is N/A. A step that could not run (no devmap, no
 * plan, a tool that is missing) is SKIP and the run exits 2; it is never a
 * pass. The run ends with ci:local's summary block and exits 1 if any step
 * failed, else 2 if any could not run, else 0.
 *
 * When the plan widens to the whole suite (a doubt, a missing blast, a change
 * to something every crate shares), that is printed loudly. The full suite
 * belongs to the merge train, so the last step is then a SKIP row, "full suite
 * deferred to merge train (plan widened: <reasons>)", and the run exits 2:
 * the change is not verified. cargo check still runs (over the plan's
 * workspace) and go vet covers only the changed Go packages. --full-on-widen
 * runs the full suite in the lane instead (row "full suite (widened)", go vet
 * ./...). A widened plan is never reported as "selected".
 *
 * The plan measures the committed change only (dctestselect diffs base..HEAD).
 * Uncommitted and untracked files are checked by the two format steps and
 * nowhere else, so an uncommitted .rs or .go file makes the "uncommitted code"
 * step a SKIP (exit 2): such a run is never a pass; the test plan step prints how many were left out.
 *
 * Every child gets CARGO_BUILD_JOBS (--jobs, else the value already set, else
 * min(4, cpus/4)), CARGO_INCREMENTAL=0 and a CARGO_TARGET_DIR under this
 * checkout's own .gitpulse/scratch/target-lane-<branch> (a linked worktree's
 * own, as Waylode's session brief says, so the target goes with the worktree). A value already in the environment
 * is kept, except that --jobs overrides CARGO_BUILD_JOBS. Go commands go
 * through scripts/lane-env.mjs, which makes them work in a linked worktree.
 *
 * The last line says how many uncommitted and untracked files the plan did not cover.
 *
 * Exit codes: 0 every step passed or was N/A · 1 a step failed · 2 a step
 * could not run, or the arguments were wrong.
 */
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { StepStop, devmapAvailable, goModToolchain, runSteps } from "./ci-local-checks.mjs";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_REPO = path.resolve(SCRIPT_DIR, "..");
const GO_DIR = "backend/go_orchestrator";
const RUST_DIR = "rust";
const PLAN_SCHEMA = 1;
const USAGE = "usage: lane-gate.mjs [--base <rev>] [--jobs <n>] [--dry-run] [--full-on-widen] [--repo <dir>]";

/**
 * @param {string[]} argv
 * @returns {{ base?: string, jobs?: number, dryRun: boolean, fullOnWiden: boolean, repo?: string }}
 */
export function parseArgs(argv) {
  /** @type {{ base?: string, jobs?: number, dryRun: boolean, fullOnWiden: boolean, repo?: string }} */
  const opts = { dryRun: false, fullOnWiden: false };
  const value = (/** @type {string} */ flag, /** @type {number} */ i, /** @type {string} */ a) => {
    const v = a.includes("=") ? a.slice(a.indexOf("=") + 1) : argv[i + 1];
    if (v === undefined || v === "") throw new Error(flag + " needs a value\n" + USAGE);
    return v;
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const flag = a.split("=")[0];
    if (a === "--dry-run") opts.dryRun = true;
    else if (a === "--full-on-widen") opts.fullOnWiden = true;
    else if (flag === "--base" || flag === "--jobs" || flag === "--repo") {
      const v = value(flag, i, a);
      if (!a.includes("=")) i++;
      if (flag === "--base") {
        if (v.startsWith("-")) throw new Error("--base needs a revision, got " + JSON.stringify(v) + "\n" + USAGE);
        opts.base = v;
      } else if (flag === "--repo") opts.repo = v;
      else {
        if (!/^[1-9]\d{0,3}$/.test(v)) throw new Error("--jobs needs a positive integer, got " + JSON.stringify(v) + "\n" + USAGE);
        opts.jobs = Number(v);
      }
    } else throw new Error("unknown argument " + JSON.stringify(a) + "\n" + USAGE);
  }
  return opts;
}

/** min(4, floor(cpus / 4)), never below 1. @param {number} cpuCount */
export function defaultJobs(cpuCount) {
  return Math.max(1, Math.min(4, Math.floor(cpuCount / 4)));
}

/** A branch name as one path segment. @param {string} branch */
export function sanitiseBranch(branch) {
  const s = branch.replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^[-.]+|[-.]+$/g, "");
  return s === "" ? "detached" : s;
}

/**
 * The environment every child gets. A variable already set is kept, except
 * that an explicit --jobs wins for CARGO_BUILD_JOBS.
 *
 * @param {NodeJS.ProcessEnv} base
 * @param {{ repo: string, branch: string, jobs?: number, cpuCount?: number }} opts
 * @returns {NodeJS.ProcessEnv}
 */
export function laneEnvironment(base, opts) {
  const env = { ...base };
  if (opts.jobs !== undefined) env.CARGO_BUILD_JOBS = String(opts.jobs);
  else if (!env.CARGO_BUILD_JOBS) env.CARGO_BUILD_JOBS = String(defaultJobs(opts.cpuCount ?? cpus().length));
  if (!env.CARGO_INCREMENTAL) env.CARGO_INCREMENTAL = "0";
  env.CARGO_TARGET_DIR = env.CARGO_TARGET_DIR
    ? path.resolve(env.CARGO_TARGET_DIR)
    : path.join(opts.repo, ".gitpulse", "scratch", "target-lane-" + sanitiseBranch(opts.branch));
  return env;
}

/** Directory segments no workspace member's sources sit in: fixtures CI never formats. */
const FIXTURE_SEGMENT = /(^|\/)(testdata|fixtures?)\//;

/**
 * Changed files by what checks them. Rust is the .rs files under rust/ that
 * are not fixtures (CI's cargo fmt --all reads workspace members only).
 *
 * @param {string[]} files repository-relative, slash-separated
 * @returns {{ rust: string[], go: string[] }}
 */
export function classify(files) {
  const rust = files.filter((f) => f.endsWith(".rs") && f.startsWith(RUST_DIR + "/") && !FIXTURE_SEGMENT.test(f));
  const go = files.filter((f) => f.endsWith(".go") && f.startsWith(GO_DIR + "/"));
  return { rust, go };
}

/**
 * dctestselect's plan (cmd/dctestselect/plan.go, schema 1), reduced to what this
 * gate reads. Anything that is not that shape is refused: a plan that cannot
 * be read is not an empty one.
 *
 * @param {string} text
 * @returns {{ everything: boolean, rustCrates: string[], goPackages: string[], widened: string[], notices: string[], full: string[][] }}
 */
export function parsePlan(text) {
  /** @type {any} */
  let p;
  try {
    p = JSON.parse(text);
  } catch (e) {
    throw new Error("plan is not JSON: " + (e instanceof Error ? e.message : String(e)));
  }
  if (p === null || typeof p !== "object" || p.schema !== PLAN_SCHEMA) {
    throw new Error("plan schema is " + JSON.stringify(p?.schema) + ", this gate reads " + PLAN_SCHEMA);
  }
  if (typeof p.everything !== "boolean") throw new Error("plan has no boolean 'everything'");
  const list = (/** @type {unknown} */ v, /** @type {string} */ name) => {
    if (v === null || v === undefined) return [];
    if (!Array.isArray(v)) throw new Error("plan field '" + name + "' is not a list");
    return v;
  };
  const rustCrates = new Set();
  const goPackages = new Set();
  for (const s of list(p.selected, "selected")) {
    for (const u of list(s?.units, "selected[].units")) {
      if (typeof u?.pkg !== "string" || u.pkg === "") throw new Error("plan unit has no pkg");
      if (u.kind === "rust") rustCrates.add(u.pkg);
      else if (u.kind === "go") goPackages.add(u.pkg);
      else throw new Error("plan unit kind " + JSON.stringify(u.kind) + " is neither rust nor go");
    }
  }
  const widened = list(p.widened, "widened").map((w) => String(w?.scope) + ": " + String(w?.reason));
  const notices = list(p.notices, "notices").map(String);
  const full = list(p.full, "full").map((c) => list(c?.argv, "full[].argv").map(String));
  return { everything: p.everything, rustCrates: [...rustCrates].sort(), goPackages: [...goPackages].sort(), widened, notices, full };
}

/**
 * The cargo check that stands for the plan's crates: -p for each, or, for a
 * widened plan, the full suite's own workspace and excludes with check
 * in place of test.
 *
 * @param {ReturnType<typeof parsePlan>} plan
 * @returns {string[] | undefined} argv after "cargo", undefined when there is nothing to check
 */
export function cargoCheckArgs(plan) {
  const base = ["check", "--locked", "--all-targets"];
  if (plan.everything) {
    const test = plan.full.find((a) => a[0] === "cargo" && a[1] === "test");
    if (!test) throw new Error("the widened plan lists no cargo test command to take the workspace from");
    return [...base, ...test.slice(2).filter((a) => a !== "--locked" && a !== "--no-fail-fast")];
  }
  if (plan.rustCrates.length === 0) return undefined;
  return [...base, ...plan.rustCrates.flatMap((c) => ["-p", c])];
}

/**
 * @param {ReturnType<typeof parsePlan>} plan
 * @returns {string[] | undefined} the packages for go vet, undefined when there is nothing to vet
 */
export function goVetPackages(plan) {
  if (plan.everything) return ["./..."];
  return plan.goPackages.length === 0 ? undefined : plan.goPackages;
}

/** @param {string} repo @param {string[]} args @param {NodeJS.ProcessEnv} [env] */
function git(repo, args, env = process.env) {
  const r = spawnSync("git", ["-C", repo, ...args], { encoding: "utf8", env, maxBuffer: 64 << 20 });
  if (r.error || r.status !== 0) {
    throw new Error("git " + args.join(" ") + ": " + (r.error?.message ?? (r.stderr.trim() || "exit " + r.status)));
  }
  return r.stdout;
}

/** @param {string} out NUL-separated @returns {string[]} */
const nulList = (out) => out.split("\0").filter(Boolean);

/**
 * The base, the branch and every changed path.
 *
 * @param {string} repo
 * @param {NodeJS.ProcessEnv} env
 * @param {string} [baseFlag]
 * @returns {{ base: string, branch: string, committed: string[], uncommitted: string[], files: string[] }}
 */
export function changedFiles(repo, env, baseFlag) {
  let base = baseFlag;
  if (base === undefined) {
    for (const main of ["main", "origin/main"]) {
      try {
        base = git(repo, ["merge-base", main, "HEAD"], env).trim();
        break;
      } catch {
        // try the next name
      }
    }
    if (!base) throw new Error("no merge base with main or origin/main; pass --base <rev>");
  }
  const sha = git(repo, ["rev-parse", "--verify", "--end-of-options", base + "^{commit}"], env).trim();
  let branch = "";
  try {
    branch = git(repo, ["symbolic-ref", "--short", "-q", "HEAD"], env).trim();
  } catch {
    // detached HEAD
  }
  const committed = nulList(git(repo, ["diff", "--name-only", "-z", "--no-renames", sha, "HEAD"], env));
  const uncommitted = [
    ...nulList(git(repo, ["diff", "--name-only", "-z", "--no-renames", "HEAD"], env)),
    ...nulList(git(repo, ["ls-files", "-z", "--others", "--exclude-standard"], env)),
  ];
  const files = [...new Set([...committed, ...uncommitted])].sort();
  return { base: sha, branch, committed, uncommitted: [...new Set(uncommitted)].sort(), files };
}

/** @param {string} repo @param {string[]} files */
const existing = (repo, files) => files.filter((f) => existsSync(path.join(repo, f)));

/**
 * @param {number} code @param {string} label @param {string} message @param {{ cannotRun?: boolean, note?: string }} [opts]
 */
function stop(code, label, message, opts) {
  console.error((opts?.cannotRun ? "NOT RUN: " : "FAIL: ") + label + ": " + message);
  return new StepStop(code, label + ": " + message, opts);
}

/** @param {string[]} argv */
const shown = (argv) => argv.map((a) => (/^[A-Za-z0-9_./:=@%+,-]+$/.test(a) ? a : JSON.stringify(a))).join(" ");

/**
 * Run a command as a step's work. Output streams to this terminal. A command
 * that cannot start is a step that could not run (exit 2); one that exits
 * non-zero is a failure.
 *
 * @param {import("./ci-local-checks.mjs").StepContext} ctx
 * @param {string[]} argv
 * @param {string} cwd
 */
function exec(ctx, argv, cwd) {
  ctx.header();
  console.log("$ " + shown(argv) + "   (in " + cwd + ")");
  const r = spawnSync(argv[0], argv.slice(1), { cwd, env: ctx.env, stdio: "inherit", shell: false });
  if (r.error) throw stop(2, ctx.label, "could not run " + argv[0] + ": " + r.error.message, { cannotRun: true });
  if (r.status !== 0) {
    const note = r.signal ? "signal " + r.signal : "exit " + r.status;
    throw stop(r.status ?? 1, ctx.label, "(" + note + ")", { note });
  }
}

/** The toolchain go.mod declares, resolved to its gofmt, as ci:local does. */
function resolveGofmt(repo, env) {
  const goMod = path.join(repo, GO_DIR, "go.mod");
  const toolchain = existsSync(goMod) ? goModToolchain(readFileSync(goMod, "utf8")) : undefined;
  if (!toolchain) return { error: "no go or toolchain line in " + GO_DIR + "/go.mod" };
  const r = spawnSync("go", ["env", "GOROOT"], { cwd: path.join(repo, GO_DIR), env: { ...env, GOTOOLCHAIN: toolchain }, encoding: "utf8" });
  const goroot = !r.error && r.status === 0 ? r.stdout.trim() : "";
  if (!goroot) return { error: "could not resolve " + toolchain + " (" + (r.error?.message ?? (r.stderr || "").trim()) + ")" };
  return { gofmt: path.join(goroot, "bin", process.platform === "win32" ? "gofmt.exe" : "gofmt"), toolchain };
}

/** The workspace edition rustfmt must be told, from rust/Cargo.toml. */
function rustEdition(repo) {
  try {
    return /^edition\s*=\s*"(\d{4})"/m.exec(readFileSync(path.join(repo, RUST_DIR, "Cargo.toml"), "utf8"))?.[1];
  } catch {
    return undefined;
  }
}

/**
 * Every step, in order. The plan is made once by the "test plan" step and read
 * by the steps after it.
 *
 * @param {{ repo: string, changes: ReturnType<typeof changedFiles>, env: NodeJS.ProcessEnv, workDir: string, fullOnWiden?: boolean }} ctx
 * @returns {import("./ci-local-checks.mjs").RunnableStep[]}
 */
export function buildSteps({ repo, changes, env, workDir, fullOnWiden = false }) {
  const { rust, go } = classify(existing(repo, changes.files));
  const lane = path.join(repo, "scripts", "lane-env.mjs");
  const viaLaneEnv = (/** @type {string[]} */ argv) => [process.execPath, lane, "--", ...argv];
  const selector = path.join(workDir, "dctestselect" + (process.platform === "win32" ? ".exe" : ""));
  const planFile = path.join(workDir, "plan.json");
  /** @type {{ plan?: ReturnType<typeof parsePlan>, failure?: StepStop }} */
  const state = {};
  const planOrStop = (/** @type {string} */ label) => {
    if (state.plan) return state.plan;
    throw state.failure ?? stop(2, label, "the test plan was not produced, so this step cannot say what to run", { cannotRun: true });
  };

  const rustfmt = {
    label: "rustfmt",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (rust.length === 0) return { na: "no changed .rs files under rust/" };
      const edition = rustEdition(repo);
      if (!edition) throw stop(2, c.label, "no edition in " + RUST_DIR + "/Cargo.toml", { cannotRun: true });
      exec(c, ["rustfmt", "--check", "--edition", edition, ...rust.map((f) => path.join(repo, f))], repo);
    },
  };

  const gofmt = {
    label: "gofmt",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (go.length === 0) return { na: "no changed .go files under " + GO_DIR };
      c.header();
      const tool = resolveGofmt(repo, c.env);
      if ("error" in tool) throw stop(2, c.label, tool.error + "; gofmt was not run", { cannotRun: true });
      console.log("$ " + shown([tool.gofmt, "-l", ...go]) + "   (gofmt from " + tool.toolchain + ")");
      const r = spawnSync(tool.gofmt, ["-l", ...go], { cwd: repo, env: c.env, encoding: "utf8" });
      if (r.error) throw stop(2, c.label, "could not run gofmt: " + r.error.message, { cannotRun: true });
      const unformatted = (r.stdout || "").trim();
      if (r.status !== 0 || unformatted) {
        if (unformatted) console.error(unformatted);
        if (r.stderr) console.error(r.stderr.trim());
        throw stop(1, c.label, "gofmt would rewrite " + (unformatted ? unformatted.split("\n").length : "some") + " file(s)", { note: "unformatted" });
      }
    },
  };

  const testPlan = {
    label: "test plan",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (changes.committed.length === 0) {
        return {
          na:
            "no committed change since " + changes.base.slice(0, 12) +
            (changes.uncommitted.length > 0 ? "; " + changes.uncommitted.length + " uncommitted file(s) are checked by the format steps only" : ""),
        };
      }
      const fail = (/** @type {string} */ m) => {
        state.failure = stop(2, c.label, m, { cannotRun: true });
        return state.failure;
      };
      if (!devmapAvailable(c.env)) throw fail("devmap not found: not on PATH and MANVI_MAP_BINARY is unset, so there is no blast to select from");
      c.header();
      mkdirSync(workDir, { recursive: true });
      try {
        // dctestselect is plain Go: building and planning need no cgo, so they do not
        // go through lane-env, which refuses while the sibling gusset checkout is dirty.
        exec(c, ["go", "-C", GO_DIR, "build", "-o", selector, "./cmd/dctestselect"], repo);
        exec(c, [selector, "plan", "--repo", repo, "--devmap", c.env.MANVI_MAP_BINARY || "devmap", "--base", changes.base, "--trigger", "lane-gate", "--out", planFile], repo);
      } catch (e) {
        if (e instanceof StepStop) {
          state.failure = new StepStop(2, e.message, { cannotRun: true });
          throw state.failure;
        }
        throw e;
      }
      try {
        state.plan = parsePlan(readFileSync(planFile, "utf8"));
      } catch (e) {
        throw fail("dctestselect wrote no usable plan: " + (e instanceof Error ? e.message : String(e)));
      }
      const p = state.plan;
      if (p.everything) {
        console.log("\n!!! THE PLAN WIDENED TO THE FULL SUITE: nothing here is a selection.");
        for (const w of p.widened) console.log("!!!   widened " + w);
        for (const n of p.notices) console.log("!!!   " + n);
      } else {
        console.log("plan: " + p.rustCrates.length + " crate(s), " + p.goPackages.length + " Go package(s)");
      }
      if (changes.uncommitted.length > 0) {
        console.log("note: the plan covers committed changes only; " + changes.uncommitted.length + " uncommitted file(s) are not in it");
      }
    },
  };

  const cargoCheck = {
    label: "cargo check",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (changes.committed.length === 0) return { na: "no committed change" };
      const plan = planOrStop(c.label);
      let args;
      try {
        args = cargoCheckArgs(plan);
      } catch (e) {
        throw stop(2, c.label, e instanceof Error ? e.message : String(e), { cannotRun: true });
      }
      if (!args) return { na: "the plan selects no Rust crate" };
      exec(c, ["cargo", ...args], path.join(repo, RUST_DIR));
    },
  };

  const goVet = {
    label: "go vet",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (changes.committed.length === 0) return { na: "no committed change" };
      const plan = planOrStop(c.label);
      // A widened plan names no packages; vetting ./... is the full suite's cost,
      // so unless the lane runs the full suite, vet what this change touched.
      const pkgs = plan.everything && !fullOnWiden ? changedGoPackages(go) : goVetPackages(plan);
      if (!pkgs || pkgs.length === 0) return { na: "the plan selects no Go package" };
      exec(c, viaLaneEnv(["go", "-C", GO_DIR, "vet", "-p", "2", ...pkgs]), repo);
    },
  };

  // The label follows the plan: a widened plan is the full suite, and a row
  // that said "selected" for it would be false. runSteps reads it when it
  // reaches the step, after the plan step has run.
  const tests = {
    get label() {
      if (!state.plan?.everything) return "selected tests";
      return fullOnWiden ? "full suite (widened)" : "full suite deferred to merge train (plan widened: " + widenedReasons(state.plan) + ")";
    },
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (changes.committed.length === 0) return { na: "no committed change" };
      const plan = planOrStop(c.label);
      if (!plan.everything && plan.rustCrates.length === 0 && plan.goPackages.length === 0) {
        return { na: "the plan selects no test" };
      }
      if (plan.everything && !fullOnWiden) {
        console.log("\n!!! FULL SUITE DEFERRED TO THE MERGE TRAIN: the plan widened, so this change is NOT verified by the lane gate.");
        throw new StepStop(2, "the plan widened to the full suite, which the merge train runs", { cannotRun: true });
      }
      if (plan.everything) console.log("\n!!! FULL SUITE (WIDENED): this is not the selected phase.");
      exec(c, viaLaneEnv([selector, "run", "--repo", repo, "--plan", planFile, "--phase", plan.everything ? "full" : "selected", "--log-dir", path.join(workDir, "logs"), "--timeout", "30m"]), repo);
    },
  };

  // The plan measures committed changes only. An uncommitted .rs or .go file is
  // format-checked and nothing else, so its presence makes the run unverified
  // (exit 2), never a pass.
  const pending = classify(existing(repo, changes.uncommitted));
  const pendingCode = [...pending.rust, ...pending.go];
  const uncommittedCode = {
    label: "uncommitted code",
    needs: [],
    run: (/** @type {import("./ci-local-checks.mjs").StepContext} */ c) => {
      if (pendingCode.length === 0) return { na: "no uncommitted Rust or Go file" };
      throw stop(
        2,
        c.label,
        pendingCode.length + " uncommitted Rust/Go file(s) are format-checked only; nothing compiles or tests them. Commit them and rerun",
        { cannotRun: true },
      );
    },
  };
  return [rustfmt, gofmt, testPlan, cargoCheck, goVet, tests, uncommittedCode];
}

/** Why a plan widened, for a row label. @param {ReturnType<typeof parsePlan>} plan */
export function widenedReasons(plan) {
  const reasons = plan.widened.length > 0 ? plan.widened : plan.notices;
  return reasons.length > 0 ? reasons.join("; ") : "no reason recorded";
}

/** The Go packages (./dir, relative to the module) holding changed .go files. @param {string[]} goFiles */
export function changedGoPackages(goFiles) {
  const dirs = new Set(goFiles.map((f) => path.posix.dirname(path.posix.relative(GO_DIR, f))));
  return [...dirs].sort().map((d) => (d === "." ? "." : "./" + d));
}

/**
 * The environment values --dry-run prints, and only those.
 *
 * @param {NodeJS.ProcessEnv} env
 * @returns {{ CARGO_BUILD_JOBS: string | undefined, CARGO_INCREMENTAL: string | undefined, CARGO_TARGET_DIR: string | undefined, MANVI_MAP_BINARY: string | undefined }}
 */
export function dryRunEnvironment(env) {
  return {
    CARGO_BUILD_JOBS: env.CARGO_BUILD_JOBS,
    CARGO_INCREMENTAL: env.CARGO_INCREMENTAL,
    CARGO_TARGET_DIR: env.CARGO_TARGET_DIR,
    MANVI_MAP_BINARY: env.MANVI_MAP_BINARY,
  };
}

/**
 * What --dry-run prints: the steps and the commands they would run, without
 * running the plan (the plan-dependent ones are written in terms of it).
 *
 * It takes the four environment values it prints, not the child environment:
 * that is a copy of process.env, and nothing else in it belongs in a log.
 *
 * @param {{ repo: string, changes: ReturnType<typeof changedFiles>, shown: ReturnType<typeof dryRunEnvironment> }} ctx
 * @returns {string[]}
 */
export function dryRunLines({ repo, changes, shown }) {
  const { rust, go } = classify(existing(repo, changes.files));
  const lane = "node " + path.join(repo, "scripts", "lane-env.mjs") + " --";
  const lines = [
    "lane:gate dry run: nothing is executed",
    "base " + changes.base + " (" + (changes.branch || "detached HEAD") + "); " + changes.committed.length + " committed, " + changes.uncommitted.length + " uncommitted/untracked path(s)",
    "child environment: CARGO_BUILD_JOBS=" + shown.CARGO_BUILD_JOBS + " CARGO_INCREMENTAL=" + shown.CARGO_INCREMENTAL + " CARGO_TARGET_DIR=" + shown.CARGO_TARGET_DIR,
    "",
  ];
  const edition = rustEdition(repo) ?? "<edition>";
  lines.push(
    "rustfmt          " + (rust.length ? "rustfmt --check --edition " + edition + " " + rust.join(" ") : "N/A (no changed .rs files under rust/)"),
    "gofmt            " + (go.length ? "<go.mod toolchain>/bin/gofmt -l " + go.join(" ") : "N/A (no changed .go files under " + GO_DIR + ")"),
  );
  if (changes.committed.length === 0) {
    lines.push("test plan        N/A (no committed change)", "cargo check      N/A", "go vet           N/A", "selected tests   N/A");
    return lines;
  }
  lines.push(
    "test plan        go -C " + GO_DIR + " build -o <tmp>/dctestselect ./cmd/dctestselect",
    "                 <tmp>/dctestselect plan --repo " + repo + " --devmap " + (shown.MANVI_MAP_BINARY || "devmap") + " --base " + changes.base + " --out <tmp>/plan.json",
    "cargo check      (in " + RUST_DIR + ") cargo check --locked --all-targets -p <crates from the plan>   [widened plan: the full suite's workspace]",
    "go vet           " + lane + " go -C " + GO_DIR + " vet -p 2 <packages from the plan>   [widened plan: the changed packages only; ./... with --full-on-widen]",
    "selected tests   " + lane + " <tmp>/dctestselect run --repo " + repo + " --plan <tmp>/plan.json --phase selected --log-dir <tmp>/logs   [widened plan: SKIP \"full suite deferred to merge train\", exit 2; --full-on-widen: --phase full]",
  );
  return lines;
}

/** @param {string[]} argv @returns {number} */
export function main(argv) {
  /** @type {ReturnType<typeof parseArgs>} */
  let opts;
  try {
    opts = parseArgs(argv);
  } catch (e) {
    console.error("lane:gate: " + (e instanceof Error ? e.message : String(e)));
    return 2;
  }
  const repo = realpathSync(opts.repo ? path.resolve(opts.repo) : DEFAULT_REPO);
  /** @type {ReturnType<typeof changedFiles>} */
  let changes;
  try {
    changes = changedFiles(repo, process.env, opts.base);
  } catch (e) {
    console.error("lane:gate: cannot tell what changed: " + (e instanceof Error ? e.message : String(e)));
    return 2;
  }
  const env = laneEnvironment(process.env, { repo, branch: changes.branch, jobs: opts.jobs });
  if (opts.dryRun) {
    for (const l of dryRunLines({ repo, changes, shown: dryRunEnvironment(env) })) console.log(l);
    return 0;
  }
  const workDir = mkdtempSync(path.join(tmpdir(), "lane-gate-"));
  try {
    const steps = buildSteps({ repo, changes, env, workDir, fullOnWiden: opts.fullOnWiden });
    const code = runSteps(steps, { mode: "continue", gate: "DevCouncil lane:gate", baseEnv: env }).code;
    console.log(changes.uncommitted.length + " uncommitted/untracked file(s) NOT covered by the plan (it measures committed changes only)");
    return code;
  } finally {
    rmSync(workDir, { recursive: true, force: true });
  }
}

const entry = process.argv[1];
if (entry !== undefined && realpathSync(path.resolve(entry)) === realpathSync(fileURLToPath(import.meta.url))) {
  process.exitCode = main(process.argv.slice(2));
}
