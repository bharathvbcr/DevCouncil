import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import { changed, checkConfig, compare, exactRegex, inSlice, keysOf, plan, select, sliceOf, unknownPaths } from "./mutation-slices.mjs";

const WEEK = 7 * 24 * 60 * 60 * 1000;
const baselines = new URL("../rust/mutants-baseline/", import.meta.url);
const committed = JSON.parse(readFileSync(new URL("slices.json", baselines), "utf8"));
const names = (n, line = 1) => Array.from({ length: n }, (_, i) => `a/src/lib.rs:${line + i}:5: replace f${i} -> bool with true`);
const none = { caught: [], missed: [], timeout: [], unviable: [] };

describe("mutation slices", () => {
  it("visits every slice of every crate in one turn", () => {
    checkConfig(committed);
    for (const [crate, c] of Object.entries(committed)) {
      const seen = new Set();
      for (let w = 0; w < Math.ceil(c.slices / c.per_week); w++) {
        for (const s of plan(committed, (3000 + w) * WEEK)) if (s.crate === crate) seen.add(s.slice);
      }
      assert.equal(seen.size, c.slices, crate);
    }
  });

  it("puts every mutant in exactly one slice", () => {
    const all = names(200);
    const slices = Array.from({ length: 4 }, (_, s) => select(all, s, 4));
    assert.deepEqual(slices.flat().sort(), [...all].sort());
  });

  it("keeps a mutant's slice and key when lines move", () => {
    assert.deepEqual([...keysOf(names(50)).values()], [...keysOf(names(50, 900)).values()]);
  });

  it("splits same-named mutants into groups, so one function cannot fill a slice", () => {
    const same = Array.from({ length: 20 }, (_, i) => `a/src/lib.rs:${i + 1}:5: replace < with <= in f`);
    const keys = [...keysOf(same).values()];
    assert.equal(new Set(keys).size, 3);
    assert.equal(keys.filter((k) => k.endsWith("~2")).length, 4);
  });

  it("refuses an empty slice, which would select the whole crate", () => {
    assert.throws(() => select(names(1), 1 - sliceOf([...keysOf(names(1)).values()][0], 2), 2), /empty/);
  });

  it("expects the field deletions, which cargo-mutants never filters, in every slice", () => {
    const field = "a/src/lib.rs:9:5: delete field repo from struct S expression in f";
    for (let s = 0; s < 4; s++) assert.ok(select([...names(100), field], s, 4).includes(field));
  });

  it("names a mutant exactly", () => {
    const name = "a/src/lib.rs:4:30: replace + with * in <impl A for B>::f -> Vec<(u8, [u8; 2])>";
    assert.ok(new RegExp(exactRegex(name)).test(name));
    assert.ok(!new RegExp(exactRegex(name)).test(`${name}x`));
  });

  it("fails a newly missed mutant or timeout, and only that", () => {
    const all = names(3);
    const [k0, k1] = keysOf(all).values();
    const run = { names: all, slice: 0, slices: 1 };
    const results = { ...none, missed: [all[0]], timeout: [all[1]], caught: [all[2]] };
    assert.deepEqual(compare({ ...run, results, baseline: [k0] }).regressed, [k1]);
    assert.deepEqual(compare({ ...run, results, baseline: [k0, k1] }).regressed, []);
    assert.deepEqual(compare({ ...run, results: { ...none, caught: all }, baseline: [k0] }).gone, [k0]);
  });

  it("counts same-named misses", () => {
    const all = [1, 2].map((l) => `a/src/lib.rs:${l}:5: replace < with <= in f`);
    const [key] = keysOf(all).values();
    const run = { names: all, slice: 0, slices: 1, results: { ...none, missed: all } };
    assert.deepEqual(compare({ ...run, baseline: [key] }).regressed, [key]);
    assert.deepEqual(compare({ ...run, baseline: [key, key] }).regressed, []);
  });

  it("does not judge a run that skipped a mutant", () => {
    const all = names(3);
    const run = { names: all, slice: 0, slices: 1, baseline: [] };
    assert.throws(() => compare({ ...run, results: { ...none, caught: all.slice(1) } }), /did not complete/);
  });

  it("has a baseline entry only for recorded slices", () => {
    for (const [crate, c] of Object.entries(committed)) {
      if (c.recorded.length === 0) continue;
      const entries = readFileSync(new URL(`${crate}.txt`, baselines), "utf8").split("\n").filter(Boolean);
      for (const e of entries) {
        assert.doesNotMatch(e, /^[^:]+:\d+:\d+:/, "positions are left out");
        assert.ok(c.recorded.some((s) => inSlice(e, s, c.slices)), e);
      }
    }
  });

  it("shards a pull request by crate, and counts what a large one leaves out", () => {
    const config = { a: { timeout: 5 }, b: { timeout: 9 } };
    const of = (crate, n) => names(n).map((x) => x.replace(/^a/, crate));
    assert.deepEqual(changed([], config), { include: [], untested: 0 });
    assert.deepEqual(changed(of("b", 1), config).include, [{ crate: "b", shard: 0, shards: 1, timeout: 9 }]);
    const { include, untested } = changed([...of("a", 1000), ...of("b", 1)], config);
    const a = include.filter((s) => s.crate === "a");
    // What cargo-mutants' round-robin sharding gives the shards that run.
    const tested = of("a", 1000).filter((_, i) => i % a[0].shards < a.length).length;
    assert.ok(untested > 0);
    assert.equal(tested + untested, 1000);
    assert.throws(() => changed(names(1), { b: config.b }), /no crate/);
  });

  it("notices a diff whose paths start somewhere else", () => {
    const diff = "--- a/x.rs\n+++ b/rust/x.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/y.rs\n+++ /dev/null\n+++ b/n.md\n";
    assert.deepEqual(unknownPaths(diff, (f) => f === "x.rs"), ["rust/x.rs"]);
    assert.deepEqual(unknownPaths(diff, (f) => f === "rust/x.rs"), []);
  });
});
