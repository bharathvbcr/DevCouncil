#!/usr/bin/env python3
"""What the shipped selector selects, against the prototype it came from.

No test is executed: the faults are redrawn from the pinned trees with the
study's seed, and both binaries are asked about the same locations.

  RTS_WORK=DIR compare_shipped.py --prototype OLD --devmap NEW [NAME ...]

`DIR/repos/NAME` holds each repository of corpus.json checked out at its pin,
with history. Rust repositories compare the prototype (the old binary with
DEVMAP_EXP_TEST_SELECTION=1) with the shipped default; the others compare the
old default with the new one, which the rule must not have changed.
"""
import argparse
import collections
import json
import re

import arms
import mutate
import oracle

FLAG = {"DEVMAP_EXP_TEST_SELECTION": "1"}
QUERIES = {
    "blast": lambda dm, locs, env: dm.blast(locs, env=env),
    # The prototype never applied to `affected`, so the flag would say nothing.
    "affected": lambda dm, locs, env: dm.affected(locs, "--budget", "100000"),
}


def faults(repo, root):
    files = oracle.source_files(repo, root)
    mutants, _ = mutate.sample(files, repo["language"], f"{oracle.SEED}:{repo['name']}", oracle.MUTANTS, oracle.PER_FILE)
    mutants = [dict(m, kind="mutant") for m in mutants if m["id"] not in repo.get("drop_faults", {})]
    return mutants + oracle.reverts(repo, root, oracle.REVERTS)


def target_modules(root):
    """Support modules of the root package's explicit `[[test]]` targets: files a
    runner reaches by running the target, which Cargo does not list as tests."""
    manifest = root / "Cargo.toml"
    text = manifest.read_text() if manifest.is_file() else ""
    out = set()
    # No TOML reader before Python 3.11, and these manifests need only the paths.
    for table in re.findall(r"^\[\[test\]\]\n((?:(?!\[).*\n?)*)", text, re.M):
        path = re.search(r'^path\s*=\s*"([^"]+)"', table, re.M)
        if not path:
            continue
        path = path.group(1)
        base = path.rsplit("/", 1)[0]
        names = re.findall(r"^\s*(?:pub\s+)?mod\s+(\w+);", (root / path).read_text(), re.M)
        out |= {f"{base}/{name}.rs" for name in names}
        out |= {f for f in oracle.tracked(root) if f.startswith(f"{base}/") and f.count("/") > base.count("/") + 1}
    return out


def compare(repo, old_bin, new_bin):
    root = oracle.WORK / "repos" / repo["name"]
    head = oracle.subprocess.run(["git", "rev-parse", "HEAD"], cwd=root, capture_output=True, text=True, check=True).stdout.strip()
    if head != repo["commit"]:
        raise SystemExit(f"{repo['name']}: HEAD is {head}, not the pin {repo['commit']}")
    # A store each: the two builds need not read each other's format.
    old, new = (arms.DevMap(devmap, root, arms.build_store(devmap, root, f"{repo['name']}-compare-{tag}"))
                for devmap, tag in ((old_bin, "old"), (new_bin, "new")))
    env = FLAG if repo["language"] == "rust" else None
    drawn = faults(repo, root)
    modules = target_modules(root) if env else set()
    out = {"repo": repo["name"], "language": repo["language"], "faults": collections.Counter(f["kind"] for f in drawn)}
    for query, ask in QUERIES.items():
        differing, added, removed = [], collections.Counter(), collections.Counter()
        for fault in drawn:
            locs = arms.locations(fault)
            before, after = ask(old, locs, env)[0], ask(new, locs, None)[0]
            if before != after:
                differing.append(fault["id"])
                added.update(after - before)
                removed.update(before - after)
        out[query] = {"differing": differing, "added": dict(sorted(added.items())), "removed": dict(sorted(removed.items())),
                      "removed_outside_test_modules": sorted(set(removed) - modules)}
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--prototype", required=True, help="a devmap built at 5c946751, the commit that added the flagged prototype")
    ap.add_argument("--devmap", required=True)
    ap.add_argument("names", nargs="*")
    a = ap.parse_args()
    corpus = oracle.corpus()
    for name in a.names or corpus:
        print(json.dumps(compare(corpus[name], a.prototype, a.devmap)), flush=True)


if __name__ == "__main__":
    main()
