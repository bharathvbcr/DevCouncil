#!/usr/bin/env node
/**
 * The weekly mutation run, in rotating slices, and the shards of a pull request's
 * changed lines (.github/workflows/mutants.yml).
 *
 *   plan    [--crate C --slice N]             the matrix of this week's shards
 *   select  --crate C --slice N --list F --out F
 *                                             `--re` arguments naming the slice's mutants
 *   compare --crate C --slice N --list F --results DIR
 *                                             judge a finished slice against its baseline
 *   record  (as compare)                      write the slice into the baseline
 *   changed --list F --diff F                 the matrix of a pull request's shards;
 *                                             run it where the diff's paths start
 *
 * A mutant's slice comes from a hash of its name without line and column, so an
 * edit elsewhere in the file moves neither the mutant to another slice nor its
 * baseline entry. cargo-mutants' own --shard counts positions and would do both.
 * Mutants of one function that differ only in position share a name; the n-th
 * group of GROUP of them gets the suffix ` ~n`, or one function could fill a slice.
 * "delete field" mutants are in every slice: cargo-mutants 27.1.0 adds them without
 * asking its name filters (src/visit.rs), so they run whatever is selected.
 * Within a group only the number of missed mutants is compared, so one newly
 * missed is hidden if another of the same group is newly caught.
 */
import { createHash } from "node:crypto";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const BASELINES = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../rust/mutants-baseline");
const GROUP = 8;
/** Mutants in one pull-request shard, and the most shards one crate gets. */
const SHARD = 25;
const MAX_SHARDS = 4;
const WEEK_MS = 7 * 24 * 60 * 60 * 1000;

const lines = (text) => text.split("\n").filter((l) => l.trim() !== "");
const read = (file) => (existsSync(file) ? lines(readFileSync(file, "utf8")) : []);

/** Check the rotation table, whose mistakes would otherwise skip mutants quietly. */
export function checkConfig(config) {
  for (const [crate, c] of Object.entries(config)) {
    for (const field of ["slices", "per_week", "timeout"]) {
      if (!Number.isInteger(c[field]) || c[field] < 1) throw new Error(`${crate}: ${field} must be a positive integer`);
    }
    if (c.per_week > c.slices) throw new Error(`${crate}: per_week exceeds slices`);
    if (!Array.isArray(c.recorded) || c.recorded.some((s) => !Number.isInteger(s) || s < 0 || s >= c.slices)) {
      throw new Error(`${crate}: recorded must list slices from 0 to ${c.slices - 1}`);
    }
  }
  return config;
}

/** This week's shards: per_week slices of each crate, going on where last week stopped. */
export function plan(config, now) {
  const week = Math.floor(now / WEEK_MS);
  return Object.entries(config).flatMap(([crate, c]) =>
    Array.from({ length: c.per_week }, (_, i) => ({
      crate,
      slice: (week * c.per_week + i) % c.slices,
      slices: c.slices,
      timeout: c.timeout,
    })),
  );
}

export function sliceOf(key, slices) {
  return createHash("sha256").update(key).digest().readUInt32BE(0) % slices;
}

/** Whether a slice tests the mutants of a key. */
export function inSlice(key, slice, slices) {
  return /^[^:]+: delete field \S+ from struct /.test(key) || sliceOf(key, slices) === slice;
}

/** Map each name of a complete `cargo mutants --list` to its position-free key. */
export function keysOf(names) {
  const seen = new Map();
  return new Map(
    names.map((name) => {
      const m = /^([^:]+):\d+:\d+: (.+)$/.exec(name);
      if (!m) throw new Error(`not a cargo-mutants name: ${name}`);
      const id = `${m[1]}: ${m[2]}`;
      const n = seen.get(id) ?? 0;
      seen.set(id, n + 1);
      const group = Math.floor(n / GROUP);
      return [name, group === 0 ? id : `${id} ~${group}`];
    }),
  );
}

export function select(names, slice, slices) {
  const picked = [...keysOf(names)].filter(([, key]) => inSlice(key, slice, slices)).map(([name]) => name);
  // No --re at all would run every mutant of the crate.
  if (picked.length === 0) throw new Error(`slice ${slice} of ${slices} is empty; use fewer slices`);
  return picked;
}

export const exactRegex = (name) => `^${name.replace(/[\\^$.*+?()[\]{}|]/g, "\\$&")}$`;

/**
 * The shards for the mutants in a pull request's changed lines. cargo-mutants
 * deals them out round-robin, so the shards that fit are an even sample of a
 * change too large to test whole; `untested` is what they leave out.
 */
export function changed(names, config) {
  const include = [];
  let untested = 0;
  for (const name of names) {
    if (!Object.keys(config).some((crate) => name.startsWith(`${crate}/`))) throw new Error(`no crate in slices.json for ${name}`);
  }
  for (const [crate, c] of Object.entries(config)) {
    const total = names.filter((name) => name.startsWith(`${crate}/`)).length;
    const shards = Math.ceil(total / SHARD);
    for (let shard = 0; shard < shards; shard++) {
      if (shard < MAX_SHARDS) include.push({ crate, shard, shards, timeout: c.timeout });
      else untested += Math.ceil((total - shard) / shards);
    }
  }
  return { include, untested };
}

/**
 * The Rust files a diff names that `exists` does not find. cargo-mutants matches a
 * diff to its mutants by path and calls it success when none match, so a diff with
 * paths from another directory would select nothing and pass.
 */
export function unknownPaths(diff, exists) {
  return [...diff.matchAll(/^\+\+\+ b\/(.+\.rs)$/gm)].map((m) => m[1]).filter((file) => !exists(file));
}

const count = (keys) => keys.reduce((m, k) => m.set(k, (m.get(k) ?? 0) + 1), new Map());

/** Keys of `a` as often as they occur more in it than in `b`. */
const surplus = (a, b) => {
  const other = count(b);
  return [...count(a)].flatMap(([k, n]) => Array(Math.max(0, n - (other.get(k) ?? 0))).fill(k)).sort();
};

/**
 * What a finished slice missed, against the baseline.
 * @param {{names: string[], results: Record<string, string[]>, baseline: string[], slice: number, slices: number}} run
 */
export function compare({ names, results, baseline, slice, slices }) {
  const keys = keysOf(names);
  const wanted = select(names, slice, slices).sort();
  const tested = ["caught", "missed", "timeout", "unviable"].flatMap((k) => results[k]).sort();
  if (wanted.length !== tested.length || wanted.some((n, i) => n !== tested[i])) {
    throw new Error(`the run tested ${tested.length} mutants, not the ${wanted.length} of slice ${slice}; it did not complete`);
  }
  const missed = [...results.missed, ...results.timeout].map((n) => keys.get(n)).sort();
  const known = baseline.filter((k) => inSlice(k, slice, slices));
  return { tested: tested.length, missed, regressed: surplus(missed, known), gone: surplus(known, missed) };
}

function main() {
  const { positionals, values } = parseArgs({
    allowPositionals: true,
    options: Object.fromEntries(["crate", "slice", "list", "out", "results", "diff"].map((o) => [o, { type: "string" }])),
  });
  const [command] = positionals;
  const configFile = path.join(BASELINES, "slices.json");
  const config = checkConfig(JSON.parse(readFileSync(configFile, "utf8")));

  const emit = (name, value) => {
    console.log(`${name}=${value}`);
    if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `${name}=${value}\n`);
  };

  if (command === "changed") {
    const unknown = unknownPaths(readFileSync(values.diff, "utf8"), existsSync);
    if (unknown.length) throw new Error(`the diff names files that are not here, so it would select nothing: ${unknown.join(", ")}`);
    const names = lines(readFileSync(values.list, "utf8"));
    const { include, untested } = changed(names, config);
    emit("mutants", names.length);
    emit("matrix", JSON.stringify({ include }));
    if (untested) console.log(`::warning::NOT TESTED: ${untested} of the ${names.length} mutants in the changed lines. The change is too large to test whole; an even sample of it runs.`);
    return;
  }

  const one = values.crate || values.slice;
  const crate = config[values.crate];
  const slice = Number(values.slice);
  if (one || command !== "plan") {
    if (!crate) throw new Error(`--crate must be one of ${Object.keys(config).join(", ")}`);
    if (!/^\d+$/.test(values.slice ?? "") || slice >= crate.slices) throw new Error(`--slice must be 0 to ${crate.slices - 1}`);
  }

  if (command === "plan") {
    const include = one
      ? [{ crate: values.crate, slice, slices: crate.slices, timeout: crate.timeout }]
      : plan(config, Date.now());
    emit("matrix", JSON.stringify({ include }));
    return;
  }

  const names = read(values.list);
  if (command === "select") {
    const picked = select(names, slice, crate.slices);
    writeFileSync(values.out, picked.flatMap((n) => ["--re", exactRegex(n)]).join("\n") + "\n");
    console.log(`${values.crate}: slice ${slice} of ${crate.slices} holds ${picked.length} of ${names.length} mutants`);
    return;
  }
  if (command !== "compare" && command !== "record") throw new Error("usage: plan | select | compare | record | changed");

  const results = Object.fromEntries(
    ["caught", "missed", "timeout", "unviable"].map((k) => [k, read(path.join(values.results, `${k}.txt`))]),
  );
  const baselineFile = path.join(BASELINES, `${values.crate}.txt`);
  const baseline = read(baselineFile);
  const r = compare({ names, results, baseline, slice, slices: crate.slices });
  const label = `${values.crate} slice ${slice} of ${crate.slices}`;

  if (command === "record") {
    const others = baseline.filter((k) => !inSlice(k, slice, crate.slices));
    writeFileSync(baselineFile, [...others, ...r.missed].sort().map((l) => `${l}\n`).join(""));
    crate.recorded = [...new Set([...crate.recorded, slice])].sort((a, b) => a - b);
    // Arrays on one line, or a year's list of slices fills the diff.
    const rows = Object.entries(config).map(([k, v]) => `  ${JSON.stringify(k)}: ${JSON.stringify(v)}`);
    writeFileSync(configFile, `{\n${rows.join(",\n")}\n}\n`);
    console.log(`${label}: recorded ${r.missed.length} missed of ${r.tested}`);
    return;
  }

  if (!crate.recorded.includes(slice)) {
    console.log(`::warning::NOT JUDGED: ${label} has no baseline yet. All ${r.tested} mutants ran and ${r.missed.length} were missed. Record it as mutants.yml describes, so that its next turn is judged.`);
    for (const k of r.missed) console.log(k);
    return;
  }
  if (r.gone.length) {
    console.log("::notice::baseline entries that are now caught or no longer exist (record the slice again to drop them):");
    for (const k of r.gone) console.log(k);
  }
  if (r.regressed.length) {
    console.log("::error::missed mutants not in the baseline:");
    for (const k of r.regressed) console.log(k);
    process.exitCode = 1;
    return;
  }
  console.log(`${label}: ${r.tested} mutants, ${r.missed.length} missed, all in the baseline`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (e) {
    console.error(`::error::mutation-slices: ${e.message}`);
    process.exitCode = 1;
  }
}
