#!/usr/bin/env python3
"""Score every arm against the executed ground truth and apply the pre-stated rules.

  analyze.py [--split tuning|held_out|all] [--arms-file selected.jsonl] [--out DIR]
"""
import argparse
import collections
import json
import math
import pathlib
import random
import subprocess

import arms as selectors
import oracle

ARMS = ["blast", "blast_deep", "affected", "affected_wide", "mention", "convention", "cheap", "names", "closure"]
BASELINES = ["mention", "convention", "cheap", "names", "closure", "random", "all"]
EPS = 1e-9
RESAMPLES = 10_000


def units(repo, root, tests, sources=()):
    """(test file -> the test files its runner executes with it, source file ->
    the test files of the unit that owns it, or nothing where a runner has no unit)."""
    lang = repo["language"]
    if lang == "go":
        key = {t: t.rsplit("/", 1)[0] if "/" in t else "." for t in [*tests, *sources]}
    elif lang == "rust":
        meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=root,
                                         capture_output=True, text=True, check=True).stdout)
        dirs = sorted((str(pathlib.Path(p["manifest_path"]).parent.relative_to(root)) for p in meta["packages"]), key=len, reverse=True)
        key = {t: next(d for d in dirs if d == "." or t.startswith(d + "/")) for t in [*tests, *sources]}
    else:
        return {t: {t} for t in tests}, {s: set() for s in sources}
    group = collections.defaultdict(set)
    for t in tests:
        group[key[t]].add(t)
    return {t: group[key[t]] for t in tests}, {s: group[key[s]] for s in sources}


def paths(fault):
    return [fault["path"]] if "path" in fault else fault["paths"]


def clusters(name, faults):
    """fault id -> cluster. Mutants cluster by file; reverts that share any file cluster together."""
    parent = {}

    def find(x):
        while parent.setdefault(x, x) != x:
            x = parent[x]
        return x

    for f in faults:
        if f["kind"] == "revert":
            for p in f["paths"]:
                parent[find(p)] = find(f["paths"][0])
    return {f["id"]: (name, f["kind"], find(f["paths"][0]) if f["kind"] == "revert" else f["path"]) for f in faults}


def chance(n, k, tests, bad, unit):
    """Expected figures for k test files drawn uniformly without replacement."""
    none = lambda b: math.comb(n - b, k) / math.comb(n, k)
    b, hit = len(bad), set().union(*[unit[x] for x in bad])
    return {"miss": none(b), "all": math.comb(n - b, k - b) / math.comb(n, k) if k >= b else 0.0, "share": k / n, "recall": k / n,
            "wide_miss": none(len(hit)), "wide_share": sum(1 - none(len(unit[t])) for t in tests) / n, "empty": k == 0}


def load(name, repo, arms_file, subject="blast"):
    d = oracle.WORK / "data" / name
    tests = selectors.files_with_tests(repo, d)
    faults = {f["id"]: f for f in json.loads((d / "faults.json").read_text())}
    truth = {}
    for p in sorted(d.glob("truth-*.jsonl")):
        for line in p.read_text().splitlines():
            r = json.loads(line)
            if r["id"] in faults:
                r["failing_files"] = sorted(set(r["failing_files"]) & tests)
                truth[r["id"]] = r
    sel = {r["id"]: r["arms"] for r in map(json.loads, (d / arms_file).read_text().splitlines())}
    unit, owner = units(repo, oracle.WORK / "repos" / name, tests, {p for f in faults.values() for p in paths(f)})
    cluster = clusters(name, faults.values())
    rows = []
    for i, t in truth.items():
        if t["kind"] == "placebo" or t["status"] != "ok" or not t["failing_files"]:
            continue
        bad = set(t["failing_files"])
        f = faults[i]
        row = {"id": i, "repo": name, "kind": t["kind"], "cluster": cluster[i], "failing": len(bad),
               "n": len(tests), "arms": {}}
        picked = dict(sel[i], all={"files": tests},
                      blast_or_unit={"files": set(sel[i]["blast"]["files"]).union(*[owner[p] for p in paths(f)])})
        for arm, a in picked.items():
            s = set(a["files"]) & tests
            wide = set().union(*[unit[x] for x in s]) if s else set()
            row["arms"][arm] = {"miss": not (s & bad), "all": bad <= s, "share": len(s) / len(tests), "recall": len(s & bad) / len(bad),
                                "wide_miss": not (wide & bad), "wide_share": len(wide) / len(tests), "empty": not s,
                                "complete": a.get("complete"), "ms": a.get("ms")}
        row["arms"]["random"] = chance(len(tests), len(set(sel[i][subject]["files"]) & tests), tests, bad, unit)
        rows.append(row)
    return rows, truth, tests, faults


def mean(v):
    v = list(v)
    return sum(v) / len(v) if v else float("nan")


def boot(rows, fn, seed=oracle.SEED, n=RESAMPLES):
    """95% interval of mean fn(row), resampling clusters within each repository."""
    by = collections.defaultdict(lambda: collections.defaultdict(list))
    for r in rows:
        by[r["repo"]][r["cluster"]].append(float(fn(r)))
    strata = [[(sum(v), len(v)) for v in c.values()] for c in by.values()]
    rng, out = random.Random(seed), []
    for _ in range(n):
        s = k = 0
        for c in strata:
            for a, b in rng.choices(c, k=len(c)):
                s += a
                k += b
        out.append(s / k)
    out.sort()
    return out[int(0.025 * n)], out[int(0.975 * n) - 1]


def pct(x):
    return "n/a" if x != x else f"{100 * x:.1f}%"


def table(rows, arms):
    print("| Arm | False-green | 95% CI | Files selected | All failing files selected | False-green, runner-widened | Selected, runner-widened | Empty |")
    print("|---|---:|---|---:|---:|---:|---:|---:|")
    for a in arms:
        g = lambda k: mean(r["arms"][a][k] for r in rows)
        lo, hi = boot(rows, lambda r: r["arms"][a]["miss"])
        print(f"| `{a}` | {pct(g('miss'))} | [{pct(lo)}, {pct(hi)}] | {pct(g('share'))} | {pct(g('all'))} | {pct(g('wide_miss'))} | {pct(g('wide_share'))} | {pct(g('empty'))} |")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--split", default="all", choices=["tuning", "held_out", "all"])
    ap.add_argument("--arms-file", default="selected.jsonl")
    ap.add_argument("--subject", default="blast")
    ap.add_argument("--json")
    a = ap.parse_args()
    rows, noise, repos = [], collections.Counter(), []
    counts = {}
    for name, repo in oracle.corpus().items():
        if a.split not in ("all", repo["split"]):
            continue
        r, truth, tests, faults = load(name, repo, a.arms_file, a.subject)
        repos.append(name)
        rows += r
        c = counts[name] = collections.Counter()
        for t in truth.values():
            c[(t["kind"], "usable" if t["status"] == "ok" and t["failing_files"] else "survived" if t["status"] == "ok" else t["status"])] += 1
            noise["confirmed"] += t["failing_tests"]
            noise["unconfirmed"] += t["unconfirmed_tests"]
            if t["kind"] == "placebo":
                noise["placebo"] += 1
                noise["placebo_failing"] += bool(t["failing_files"]) or t["status"] != "ok"
                noise["placebo_first_run"] += t["unconfirmed_tests"]
        missing = set(faults) - set(truth)
        noise["missing"] += len(missing)
        if missing:
            print(f"INCOMPLETE {name}: {len(missing)} fault(s) not executed")
        c["test files"] = len(tests)
    extra = [x for x in (rows[0]["arms"] if rows else []) if x not in ARMS + ["random", "all", "blast_or_unit"]]
    arms = extra + ARMS + ["random", "all", "blast_or_unit"]
    print("### Faults\n\n| Repository | Test files | Mutants usable / survived / did not build / other | Reverts usable / survived / did not build / other |\n|---|---:|---|---|")
    for n, c in counts.items():
        def cell(k):
            other = sum(v for q, v in c.items() if isinstance(q, tuple) and q[0] == k and q[1] not in ("usable", "survived", "build_error"))
            return f"{c[(k, 'usable')]} / {c[(k, 'survived')]} / {c[(k, 'build_error')]} / {other}"
        print(f"| {n} | {c['test files']} | {cell('mutant')} | {cell('revert')} |")
    rate = noise["unconfirmed"] / max(1, noise["confirmed"] + noise["unconfirmed"])
    void = noise["placebo_failing"] > 0 or rate > 0.02
    print(f"\nNoise: {noise['placebo_failing']} of {noise['placebo']} placebo faults had a failing file or did not finish; {noise['unconfirmed']} of "
          f"{noise['confirmed'] + noise['unconfirmed']} first-run failures did not repeat ({pct(rate)}). Study void: {void}")
    for kind in ("mutant", "revert"):
        k = [r for r in rows if r["kind"] == kind]
        if not k:
            continue
        print(f"\n### {kind}s, pooled (n = {len(k)})\n")
        table(k, arms)
        print(f"\nFalse-green by repository ({kind}s):\n\n| Arm | " + " | ".join(f"{n} ({sum(r['repo'] == n for r in k)})" for n in repos) + " |\n|---|" + "---:|" * len(repos))
        for arm in arms:
            print(f"| `{arm}` | " + " | ".join(pct(mean(r["arms"][arm]["miss"] for r in k if r["repo"] == n)) + " @ " +
                                               pct(mean(r["arms"][arm]["share"] for r in k if r["repo"] == n)) for n in repos) + " |")
        print(f"\nPaired difference in false-green, `{a.subject}` minus baseline ({kind}s):\n")
        for b in [x for x in arms if x != a.subject]:
            lo, hi = boot(k, lambda r: r["arms"][a.subject]["miss"] - r["arms"][b]["miss"])
            print(f"- `{b}`: {100 * mean(r['arms'][a.subject]['miss'] - r['arms'][b]['miss'] for r in k):+.1f} pp [{100 * lo:+.1f}, {100 * hi:+.1f}]")
    m = [r for r in rows if r["kind"] == "mutant"]
    s = a.subject
    fg, share = mean(r["arms"][s]["miss"] for r in m), mean(r["arms"][s]["share"] for r in m)
    hi = boot(m, lambda r: r["arms"][s]["miss"])[1]
    worst = {n: mean(r["arms"][s]["miss"] for r in m if r["repo"] == n) for n in repos if sum(r["repo"] == n for r in m) >= 10}
    print(f"\n### Pre-stated rules for `{s}`\n")
    full = len(repos) == len(oracle.corpus()) and not noise["missing"]
    if void or not full:
        print(f"Not decidable yet (void: {void}, faults not executed: {noise['missing']}, repositories: {len(repos)}). The lines below are provisional.\n")
    bad = [n for n, v in worst.items() if v > 0.10]
    h1 = "refuted" if fg > 0.05 or bad or share > 0.5 else "supported" if hi <= 0.05 else "unresolved"
    print(f"- H1 {h1}: false-green {pct(fg)} (limit 5%), selected {pct(share)} (limit 50%), repositories over 10%: {bad or 'none'}")
    dom = [b for b in BASELINES if mean(r["arms"][b]["miss"] for r in m) <= fg + EPS and mean(r["arms"][b]["share"] for r in m) <= share + EPS]
    print(f"- H2 {'refuted' if dom else 'supported'}: baselines at or below on both figures: {dom or 'none'}")
    empty = [r for r in m if r["arms"][s]["empty"]]
    print(f"- False-greens that selected no test at all: {len(empty)} of {sum(r['arms'][s]['miss'] for r in m)}")
    if s != "blast":
        diff = lambda r: r["arms"][s]["miss"] - r["arms"]["blast"]["miss"]
        v = [r for r in rows if r["kind"] == "revert"]
        d, dhi = mean(map(diff, m)), boot(m, diff)[1]
        rules = {"false-green at most 5%": fg <= 0.05, "difference from blast excludes 0": dhi < 0, "selected at most 60%": share <= 0.60,
                 "no baseline at or below on both": not dom, "reverts order it the same way": mean(map(diff, v)) < 0}
        print(f"- Adoption, valid on held_out only: {'adopt' if all(rules.values()) and a.split == 'held_out' and not void and not noise['missing'] else 'do not adopt'}: "
              f"difference {100 * d:+.1f} pp; {rules}")
    comp = [r for r in m if r["arms"][s].get("complete")]
    cr, cf = len(comp) / len(m), mean(r["arms"][s]["miss"] for r in comp)
    print(f"- H3 {'supported' if cr >= 0.25 and cf <= 0.01 else 'refuted'}: complete on {pct(cr)} of faults ({len(comp)}/{len(m)}), false-green among those {pct(cf)}")
    ms = sorted(r["arms"][s]["ms"] for r in m if r["arms"][s].get("ms") is not None)
    if ms:
        print(f"- Query time: median {ms[len(ms) // 2]:.0f} ms, p95 {ms[int(len(ms) * 0.95)]:.0f} ms")
    if a.json:
        pathlib.Path(a.json).write_text("\n".join(json.dumps(r, default=list) for r in rows) + "\n")


if __name__ == "__main__":
    main()
