#!/usr/bin/env python3
"""Ground truth by execution: which test files fail when a fault is injected.

  oracle.py prepare  --repo NAME                      copy, 3 clean runs, sample faults
  oracle.py run      --repo NAME --shard I/N          execute every fault, confirm every failure

Knows nothing about any selector. Every failing test must fail again on a
second run to count; tests that fail in any clean run are never counted.
"""
import argparse
import collections
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

import mutate

HERE = pathlib.Path(__file__).resolve().parent
WORK = pathlib.Path(os.environ.get("RTS_WORK", "/workspace/rts"))
SEED = 20261225
MUTANTS = 40
PER_FILE = 3
REVERTS = 15
TIMEOUT = 150


def corpus():
    return {r["name"]: r for r in json.loads((HERE / "corpus.json").read_text())["repositories"]}


def sh(argv, cwd, timeout=TIMEOUT, env=None):
    e = dict(os.environ, GOPROXY="off", GOFLAGS="-mod=mod", CARGO_NET_OFFLINE="true", CARGO_BUILD_JOBS="2",
             CARGO_TERM_COLOR="never", CI="1", GIT_TERMINAL_PROMPT="0", GOMAXPROCS="2", **(env or {}))
    p = subprocess.Popen(argv, cwd=cwd, env=e, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                         errors="replace", start_new_session=True)
    try:
        out, _ = p.communicate(timeout=timeout)
        return p.returncode, out, False
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        out, _ = p.communicate()
        return -9, out, True


def tracked(root):
    return subprocess.run(["git", "ls-files"], cwd=root, capture_output=True, text=True, check=True).stdout.split("\n")[:-1]


class Result:
    def __init__(self, status):
        self.status, self.failed, self.files, self.note = status, set(), collections.defaultdict(float), ""

    def add(self, path, test, ok, seconds=0.0):
        self.files[path] += seconds
        if not ok:
            self.failed.add(f"{path}::{test}")


def run_python(root, repo, only):
    xml = root / ".rts-junit.xml"
    xml.unlink(missing_ok=True)
    py = WORK / f"venv-{repo['name']}/bin/python"
    rc, out, late = sh([str(py), "-m", "pytest", "-q", "-p", "no:cacheprovider", "--timeout", "20", "-o",
                        "junit_family=xunit1", f"--junitxml={xml}", *(only or [])], root,
                       env={"PYTHONPATH": str(root / "src"), "PYTHONDONTWRITEBYTECODE": "1"})
    if late or not xml.exists():
        r = Result("timeout" if late else "crash")
        r.note = out[-400:]
        return r
    r = Result("ok")
    for c in ET.parse(xml).getroot().iter("testcase"):
        bad = c.find("failure") is not None or c.find("error") is not None
        path = c.get("file") or c.get("name", "").replace(".", "/") + ".py"
        r.add(path, f"{c.get('classname')}.{c.get('name')}", not bad, float(c.get("time") or 0))
    xml.unlink()
    if not r.files:
        r.status, r.note = "crash", out[-400:]
    return r


def go_index(root):
    index = {}
    for f in root.rglob("*_test.go"):
        for name in re.findall(r"^func ((?:Test|Example|Fuzz|Benchmark)\w*)\(", f.read_text(errors="replace"), re.M):
            index[(str(f.parent.relative_to(root)), name)] = str(f.relative_to(root))
    return index


def run_go(root, repo, only):
    module = re.search(r"^module (\S+)", (root / "go.mod").read_text(), re.M).group(1)
    pk = sorted({"./" + os.path.dirname(f) for f in only}) if only else ["./..."]
    rc, out, late = sh(["go", "test", "-count=1", "-vet=off", "-timeout", "120s", "-json", *pk], root)
    if late:
        return Result("timeout")
    index, r = go_index(root), Result("ok")
    pkg_failed, named = set(), set()
    for line in out.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("Action") == "build-fail" or ev.get("FailedBuild"):
            return Result("build_error")
        d = os.path.relpath(ev.get("Package", module).replace(module, ".", 1), ".")
        if ev.get("Action") in ("pass", "fail") and ev.get("Test"):
            top = ev["Test"].split("/")[0]
            path = index.get((d, top))
            if path and "/" not in ev["Test"]:
                r.add(path, top, ev["Action"] == "pass", ev.get("Elapsed", 0))
                if ev["Action"] == "fail":
                    named.add(d)
        elif ev.get("Action") == "fail":
            pkg_failed.add(d)
    for d in pkg_failed - named:
        r.note += f"package {d} failed without a named test; "
        for (pd, _), path in index.items():
            if pd == d:
                r.add(path, "<package>", False)
    if not r.files:
        r.status, r.note = "crash", out[-400:]
    return r


def rust_file(root, target, modpath):
    base = pathlib.Path(target)
    parts = modpath.split("::")[:-1]
    d = root / base.parent
    best, cur = str(base), d
    for p in parts:
        hit = next((c for c in (cur / f"{p}.rs", cur / p / "mod.rs") if c.is_file()), None)
        if hit is None:
            if not (cur / p).is_dir():
                break
        else:
            best = str(hit.relative_to(root))
        cur = cur / p
    return best


def run_rust(root, repo, only):
    rc, out, late = sh(["cargo", "test", "--workspace", "--no-fail-fast", "--lib", "--bins", "--tests"], root, timeout=240)
    if late:
        return Result("timeout")
    if re.search(r"^error(\[E\d+\])?: ", out, re.M) and "could not compile" in out:
        return Result("build_error")
    r, target, crate_of = Result("ok"), None, {}
    if not crate_of:
        meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=root,
                                         capture_output=True, text=True, check=True).stdout)
        for p in meta["packages"]:
            for t in p["targets"]:
                src = os.path.relpath(t["src_path"], root)
                rel = os.path.relpath(t["src_path"], os.path.dirname(p["manifest_path"]))
                crate_of.setdefault((t["name"].replace("-", "_"), rel), src)
                crate_of.setdefault((t["name"].replace("-", "_"), src), src)
    for line in out.splitlines():
        m = re.match(r"\s+Running (?:unittests )?(\S+) \(\S*/deps/(\w+)-[0-9a-f]+\)", line)
        if m:
            target = crate_of.get((m.group(2), m.group(1)))
            continue
        m = re.match(r"test (\S+)(?: - should panic)? \.\.\. (ok|FAILED)", line)
        if m and target:
            r.add(rust_file(root, target, m.group(1)), m.group(1), m.group(2) == "ok")
    aborted = re.findall(r"process didn't exit successfully: .*signal", out)
    if aborted:
        r.note = "a test binary was killed by a signal"
        r.status = "crash" if not r.failed else "ok"
    if not r.files:
        r.status, r.note = "crash", out[-400:]
    return r


def run_ts(root, repo, only):
    js = root / ".rts-vitest.json"
    js.unlink(missing_ok=True)
    rc, out, late = sh([*repo["runner"], "--maxWorkers=2", "--typecheck.enabled=false", "--testTimeout=10000", "--reporter=json",
                        f"--outputFile={js}", *(only or [])], root)
    if late or not js.exists():
        r = Result("timeout" if late else "crash")
        r.note = out[-400:]
        return r
    r = Result("ok")
    for f in json.loads(js.read_text())["testResults"]:
        path = os.path.relpath(f["name"], root)
        r.files[path] += 0.0
        for a in f["assertionResults"]:
            if a["status"] in ("passed", "failed"):
                r.add(path, a["fullName"], a["status"] == "passed", (a.get("duration") or 0) / 1000)
        if f["status"] == "failed" and not any(a["status"] == "failed" for a in f["assertionResults"]):
            r.add(path, "<file>", False)
    js.unlink()
    return r


def run_java(root, repo, only):
    reports = root / "gson/target/surefire-reports"
    shutil.rmtree(reports, ignore_errors=True)
    argv = ["mvn", "-o", "-q", "-pl", "gson", "test", "-Dmaven.test.failure.ignore=true", "-Dsurefire.failIfNoSpecifiedTests=false"]
    if only:
        argv.append("-Dtest=" + ",".join(pathlib.Path(f).stem for f in only))
    rc, out, late = sh(argv, root)
    if late:
        return Result("timeout")
    if "COMPILATION ERROR" in out:
        return Result("build_error")
    r = Result("ok")
    for x in reports.glob("TEST-*.xml"):
        for c in ET.parse(x).getroot().iter("testcase"):
            path = "gson/src/test/java/" + c.get("classname").split("$")[0].replace(".", "/") + ".java"
            bad = c.find("failure") is not None or c.find("error") is not None
            r.add(path, c.get("name"), not bad, float((c.get("time") or "0").replace(",", "")))
    if not r.files:
        r.status, r.note = "crash", out[-400:]
    return r


RUN = {"python": run_python, "go": run_go, "rust": run_rust, "typescript": run_ts, "java": run_java}


def workcopy(repo, tag):
    dst = WORK / "copies" / f"{repo['name']}-{tag}"
    if not dst.exists():
        dst.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["cp", "-a", str(WORK / "repos" / repo["name"]), str(dst)], check=True)
        subprocess.run(["git", "checkout", "-q", "--", "."], cwd=dst, check=True)
    return dst


def source_files(repo, root):
    ext = mutate.EXT[repo["language"]]
    out = {}
    for f in tracked(root):
        if not f.endswith(ext) or mutate.is_test_path(f) or any(f.startswith(x) for x in repo.get("exclude", [])):
            continue
        if any(f.startswith(s) for s in repo["source_roots"]):
            out[f] = (root / f).read_text()
    return out


def reverts(repo, root, limit):
    """Real changes: recent commits touching source and tests, whose source
    half still reverse-applies to the pinned tree."""
    ext = mutate.EXT[repo["language"]]
    log = subprocess.run(["git", "log", "--no-merges", "--format=%H", "-n", "600"], cwd=root, capture_output=True, text=True).stdout.split()
    found = []
    for c in log:
        if len(found) == limit:
            break
        names = subprocess.run(["git", "diff", "--name-only", "--diff-filter=M", f"{c}^", c], cwd=root, capture_output=True, text=True)
        if names.returncode:
            continue
        files = names.stdout.split()
        src = [f for f in files if f.endswith(ext) and not mutate.is_test_path(f)
               and any(f.startswith(s) for s in repo["source_roots"]) and not any(f.startswith(x) for x in repo.get("exclude", []))]
        inline = repo["language"] == "rust"
        if not src or len(src) > 5 or not (inline or any(mutate.is_test_path(f) for f in files)):
            continue
        patch = subprocess.run(["git", "diff", "-U0", c, f"{c}^", "--", *src], cwd=root, capture_output=True, text=True).stdout
        n = sum(1 for l in patch.splitlines() if l[:1] in "+-" and l[:3] not in ("+++", "---"))
        ctx = subprocess.run(["git", "diff", c, f"{c}^", "--", *src], cwd=root, capture_output=True, text=True).stdout
        if n > 120 or subprocess.run(["git", "apply", "--check", "-"], cwd=root, input=ctx, text=True, capture_output=True).returncode:
            continue
        found.append({"id": c[:12], "kind": "revert", "commit": c, "patch": ctx, "paths": src, "changed_lines": n})
    return found


def prepare(repo):
    root = workcopy(repo, "0")
    out = WORK / "data" / repo["name"]
    out.mkdir(parents=True, exist_ok=True)
    clean = []
    for i in range(3):
        t = time.time()
        r = RUN[repo["language"]](root, repo, None)
        if r.status != "ok":
            sys.exit(f"{repo['name']}: clean run {i} is {r.status}: {r.note}")
        clean.append({"wall_s": time.time() - t, "failed": sorted(r.failed), "files": dict(r.files)})
        print(repo["name"], "clean", i, f"{clean[-1]['wall_s']:.1f}s", len(r.files), "files", len(r.failed), "failing", flush=True)
    ever = sorted(set().union(*[c["failed"] for c in clean]))
    always = sorted(set(clean[0]["failed"]).intersection(*[c["failed"] for c in clean]))
    (out / "clean.json").write_text(json.dumps({"runs": clean, "ever_failing": ever, "always_failing": always}, indent=1))
    files = source_files(repo, root)
    muts, total = mutate.sample(files, repo["language"], f"{SEED}:{repo['name']}", MUTANTS, PER_FILE)
    for m in muts:
        m["kind"] = "mutant"
    placebo = [{"id": f"placebo{i}", "kind": "placebo", "path": f} for i, f in enumerate(sorted({m["path"] for m in muts})[:3])]
    rev = reverts(repo, root, REVERTS)
    (out / "faults.json").write_text(json.dumps(placebo + muts + rev, indent=1))
    print(repo["name"], f"{total} sites, {len(muts)} mutants, {len(rev)} reverts, {len(placebo)} placebos")


def run(repo, shard, shards):
    root = workcopy(repo, str(shard))
    data = WORK / "data" / repo["name"]
    faults = json.loads((data / "faults.json").read_text())
    ever = set(json.loads((data / "clean.json").read_text())["ever_failing"])
    path = data / f"truth-{shard}.jsonl"
    done = {json.loads(l)["id"] for l in path.read_text().splitlines()} if path.exists() else set()
    go = RUN[repo["language"]]
    for i, f in enumerate(faults):
        if i % shards != shard or f["id"] in done:
            continue
        t = time.time()
        if f["kind"] == "revert":
            subprocess.run(["git", "apply", "-"], cwd=root, input=f["patch"], text=True, check=True)
        else:
            p = root / f["path"]
            text = p.read_text()
            p.write_text(mutate.apply(text, f) if f["kind"] == "mutant" else text + "\n")
        try:
            first = go(root, repo, None)
            failed = first.failed - ever
            second = go(root, repo, sorted({x.split("::")[0] for x in failed})) if failed else None
        finally:
            subprocess.run(["git", "checkout", "-q", "--", "."], cwd=root, check=True)
        confirmed = failed & second.failed if second else set()
        row = {"id": f["id"], "kind": f["kind"], "status": first.status, "note": first.note[-200:],
               "failing_files": sorted({x.split("::")[0] for x in confirmed}), "failing_tests": len(confirmed),
               "unconfirmed_tests": len(failed - confirmed), "missing_files": 0, "wall_s": round(time.time() - t, 1)}
        with path.open("a") as h:
            h.write(json.dumps(row) + "\n")
        print(repo["name"], f["id"], f["kind"], first.status, len(row["failing_files"]), "files", f"{row['wall_s']}s", flush=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["prepare", "run"])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--shard", default="0/1")
    a = ap.parse_args()
    repo = corpus()[a.repo]
    if a.cmd == "prepare":
        prepare(repo)
    else:
        i, n = a.shard.split("/")
        run(repo, int(i), int(n))
