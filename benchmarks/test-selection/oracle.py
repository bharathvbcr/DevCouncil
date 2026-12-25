#!/usr/bin/env python3
"""Ground truth by execution: which test files fail when a fault is injected.

  oracle.py prepare  --repo NAME                      copy, 3 clean runs, sample faults
  oracle.py run      --repo NAME --shard I/N          execute every fault, confirm every failure

Knows nothing about any selector. Every failing test must fail again on a
second run to count; tests that fail in any clean run are never counted.
"""
import argparse
import collections
import difflib
import json
import os
import pathlib
import re
import resource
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


def sh(argv, cwd, timeout=TIMEOUT, env=None, memory=None):
    """memory: data-segment limit in GiB for each process, so a fault that
    allocates without end fails its own test instead of exhausting the machine."""
    e = dict(os.environ, GOPROXY="off", GOFLAGS="-mod=mod", CARGO_NET_OFFLINE="true", CARGO_BUILD_JOBS="2",
             CARGO_TERM_COLOR="never", CI="1", GIT_TERMINAL_PROMPT="0", GOMAXPROCS="2", **(env or {}))
    p = subprocess.Popen(argv, cwd=cwd, env=e, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                         errors="replace", start_new_session=True,
                         preexec_fn=memory and (lambda: resource.setrlimit(resource.RLIMIT_DATA, (memory << 30, memory << 30))))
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
        self.tests = set()

    def add(self, path, test, ok, seconds=0.0):
        self.files[path] += seconds
        self.tests.add(f"{path}::{test}")
        if not ok:
            self.failed.add(f"{path}::{test}")


def run_python(root, repo, only):
    xml = root / ".rts-junit.xml"
    xml.unlink(missing_ok=True)
    py = WORK / f"venv-{repo['name']}/bin/python"
    rc, out, late = sh([str(py), "-m", "pytest", "-q", "-p", "no:cacheprovider", "--timeout", "20",
                        "--continue-on-collection-errors", "-o",
                        "junit_family=xunit1", f"--junitxml={xml}", *(only or [])], root,
                       env={"PYTHONPATH": str(root / "src"), "PYTHONDONTWRITEBYTECODE": "1"}, memory=4)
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
        for name in re.findall(r"^func ((?:Test|Example|Fuzz)\w*)\(", f.read_text(errors="replace"), re.M):
            index[(str(f.parent.relative_to(root)), name)] = str(f.relative_to(root))
    return index


def run_go(root, repo, only, pattern=None):
    module = re.search(r"^module (\S+)", (root / "go.mod").read_text(), re.M).group(1)
    pk = sorted({"./" + os.path.dirname(f) for f in only}) if only else ["./..."]
    rc, out, late = sh(["go", "test", "-count=1", "-vet=off", "-timeout", "120s", "-json",
                        *(["-run", pattern] if pattern else []), *pk], root, memory=4)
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
    for d in set() if pattern else pkg_failed - named:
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
    kinds = ["--workspace", "--lib", "--bins", "--tests"]
    rc, out, late = sh(["cargo", "test", *kinds, "--no-run", "--message-format=json"], root, timeout=240)
    if late:
        return Result("timeout")
    if rc:
        r = Result("build_error" if '"level":"error"' in out else "crash")
        r.note = out[-300:]
        return r
    source = {}
    for line in out.splitlines():
        if line.startswith("{"):
            m = json.loads(line)
            if m.get("executable") and m.get("profile", {}).get("test"):
                source[os.path.basename(m["executable"])] = os.path.relpath(m["target"]["src_path"], root)
    rc, out, late = sh(["cargo", "test", *kinds, "--no-fail-fast"], root, memory=1)
    if late:
        return Result("timeout")
    r, target = Result("ok"), None
    for line in out.splitlines():
        m = re.match(r"\s+Running (?:unittests )?\S+ \(\S*/deps/([^)]+)\)", line)
        if m:
            target = source[m.group(1)]
            continue
        m = re.match(r"test (\S+)(?: - should panic)? \.\.\. (ok|FAILED)", line)
        if m and target:
            r.add(rust_file(root, target, m.group(1)), m.group(1), m.group(2) == "ok")
    if not r.files:
        r.status, r.note = "crash", out[-400:]
    return r


def run_ts(root, repo, only):
    js = root / ".rts-vitest.json"
    js.unlink(missing_ok=True)
    rc, out, late = sh([*repo["runner"], "--maxWorkers=2", "--typecheck.enabled=false", "--testTimeout=10000", "--reporter=json",
                        f"--outputFile={js}", *(only or [])], root, memory=4)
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
            if not (root / path).is_file():      # a suite running library-supplied testcases
                path = "gson/src/test/java/" + x.stem[len("TEST-"):].split("$")[0].replace(".", "/") + ".java"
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
    subprocess.run(["git", "checkout", "-q", "--", "."], cwd=dst, check=True)      # an interrupted run leaves its fault behind
    return dst


def source_files(repo, root):
    ext = mutate.EXT[repo["language"]]
    out = {}
    for f in tracked(root):
        if not f.endswith(ext) or mutate.is_test_path(f) or any(f.startswith(x) for x in repo.get("exclude", [])):
            continue
        if any(f.startswith(s) for s in repo["source_roots"]):
            out[f] = (root / f).read_text()
    if repo["language"] == "rust":
        for f in mutate.rust_test_files(out):
            out.pop(f, None)
    return out


def source_edits(clean, reverted, language):
    """Line edits turning clean into reverted, leaving test-only Rust items as
    they are. Returns (new text, [(first, last) changed clean-tree lines])."""
    a, b = clean.splitlines(keepends=True), reverted.splitlines(keepends=True)

    def lines_of_tests(text):
        if language != "rust":
            return set()
        return {l for s, e in mutate.rust_test_spans(mutate.mask(text, "rust"))
                for l in range(text.count("\n", 0, s), text.count("\n", 0, e) + 1)}

    ta, tb = lines_of_tests(clean), lines_of_tests(reverted)
    out, spots = [], []
    for op, i1, i2, j1, j2 in difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes():
        old, new = range(i1, i2), range(j1, j2)
        if op == "equal" or any(x in ta for x in old) or any(x in tb for x in new):
            out += a[i1:i2]
            continue
        out += b[j1:j2]
        if "".join(a[i1:i2]).strip() or "".join(b[j1:j2]).strip():
            spots.append((i1 + 1, i2) if i2 > i1 else (max(1, i1), max(1, i1)))
    return "".join(out), spots


def reverts(repo, root, limit):
    """Real changes: recent commits touching source and tests, whose source
    half still reverse-applies to the pinned tree."""
    ext = mutate.EXT[repo["language"]]
    allowed = set(source_files(repo, root))
    git = lambda *a, **k: subprocess.run(["git", *a], cwd=root, capture_output=True, text=True, **k)
    found = []
    for c in git("log", "--no-merges", "--format=%H", "-n", "600").stdout.split():
        if len(found) == limit:
            break
        names = git("diff", "--name-only", "--diff-filter=M", f"{c}^", c)
        if names.returncode:
            continue
        files = names.stdout.split()
        src = [f for f in files if f.endswith(ext) and not mutate.is_test_path(f)
               and any(f.startswith(s) for s in repo["source_roots"]) and not any(f.startswith(x) for x in repo.get("exclude", []))]
        if not src or len(src) > 5 or not (repo["language"] == "rust" or any(mutate.is_test_path(f) for f in files)):
            continue
        n = sum(1 for l in git("diff", "-U0", c, f"{c}^", "--", *src).stdout.splitlines() if l[:1] in "+-" and l[:3] not in ("+++", "---"))
        patch = git("diff", c, f"{c}^", "--", *src).stdout
        if n > 120 or git("apply", "--check", "-", input=patch).returncode:
            continue
        clean = {f: (root / f).read_text() for f in src}
        git("apply", "-", input=patch, check=True)
        after = {f: (root / f).read_text() for f in src}
        git("checkout", "-q", "--", ".", check=True)
        texts, spots = {}, []
        for f in src:
            if f not in allowed:
                continue
            text, lines = source_edits(clean[f], after[f], repo["language"])
            if lines:
                texts[f] = text
                spots += [[f, x, y] for x, y in lines]
        if spots:
            found.append({"id": c[:12], "kind": "revert", "commit": c, "texts": texts, "locations": spots, "paths": sorted(texts), "changed_lines": n})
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
        clean.append({"wall_s": time.time() - t, "failed": sorted(r.failed), "files": dict(r.files), "tests": sorted(r.tests)})
        print(repo["name"], "clean", i, f"{clean[-1]['wall_s']:.1f}s", len(r.files), "files", len(r.failed), "failing", flush=True)
    ghosts = [f for f in clean[0]["files"] if not (root / f).is_file()]
    if ghosts:
        sys.exit(f"{repo['name']}: test files that do not exist: {ghosts[:5]}")
    ever = sorted(set().union(*[c["failed"] for c in clean]))
    always = sorted(set(clean[0]["failed"]).intersection(*[c["failed"] for c in clean]))
    (out / "clean.json").write_text(json.dumps({"runs": clean, "ever_failing": ever, "always_failing": always}, indent=1))
    files = source_files(repo, root)
    muts, total = mutate.sample(files, repo["language"], f"{SEED}:{repo['name']}", MUTANTS, PER_FILE)
    old = out / "faults.json"
    if old.exists():      # a re-preparation keeps the mutants first drawn
        muts = [f for f in json.loads(old.read_text()) if f["kind"] == "mutant" and f["id"] not in repo.get("drop_faults", {})]
    for m in muts:
        m["kind"] = "mutant"
    placebo = [{"id": f"placebo{i}", "kind": "placebo", "path": f} for i, f in enumerate(sorted({m["path"] for m in muts})[:3])]
    rev = reverts(repo, root, REVERTS)
    (out / "faults.json").write_text(json.dumps(placebo + muts + rev, indent=1))
    print(repo["name"], f"{total} sites, {len(muts)} mutants, {len(rev)} reverts, {len(placebo)} placebos")


def redraw(repo):
    """Recompute only the reverts of a prepared repository."""
    root = workcopy(repo, "0")
    p = WORK / "data" / repo["name"] / "faults.json"
    faults = json.loads(p.read_text())
    new = {r["id"]: r for r in reverts(repo, root, REVERTS)}
    keep = [f for f in faults if f["kind"] != "revert" and f["id"] not in repo.get("drop_faults", {})]
    for f in faults:
        if f["kind"] == "revert":
            if f["id"] not in new:
                print(repo["name"], "dropped", f["id"])
            elif "patch" in f:
                subprocess.run(["git", "apply", "-"], input=f["patch"], text=True, cwd=root, check=True)
                same = {q for q in f["paths"] if q not in new[f["id"]]["texts"] or (root / q).read_text() != new[f["id"]]["texts"][q]}
                subprocess.run(["git", "checkout", "-q", "--", "."], cwd=root, check=True)
                if same:
                    print(repo["name"], f["id"], "changed:", sorted(same))
    print(repo["name"], "added", sorted(set(new) - {f["id"] for f in faults}))
    p.write_text(json.dumps(keep + list(new.values()), indent=1))


def finish_go(root, repo, first, clean_tests):
    """A panic ends a Go test binary, so ask each unreported file on its own."""
    index = go_index(root)
    left = collections.defaultdict(set)
    for t in clean_tests - first.tests:
        path, name = t.split("::", 1)
        if not any(x.startswith(path + "::") for x in first.failed):
            left[path].add(name)
    for path, names in sorted(left.items()):
        r = run_go(root, repo, [path], "^(" + "|".join(sorted(names)) + ")$")
        first.failed |= {x for x in r.failed if x.split("::")[0] == path}
        first.tests |= r.tests
        for f in r.files:
            first.files[f] += 0.0


def run(repo, shard, shards):
    root = workcopy(repo, str(shard))
    subprocess.run(["git", "checkout", "-q", "--", "."], cwd=root, check=True)
    data = WORK / "data" / repo["name"]
    faults = json.loads((data / "faults.json").read_text())
    clean = json.loads((data / "clean.json").read_text())
    ever, clean_files = set(clean["ever_failing"]), set(clean["runs"][0]["files"])
    clean_tests = set(clean["runs"][0].get("tests", []))
    path = data / f"truth-{shard}.jsonl"
    done = {json.loads(l)["id"] for l in path.read_text().splitlines()} if path.exists() else set()
    go = RUN[repo["language"]]
    for i, f in enumerate(faults):
        if i % shards != shard or f["id"] in done:
            continue
        t = time.time()
        if f["kind"] == "revert":
            for p, text in f["texts"].items():
                (root / p).write_text(text)
        else:
            p = root / f["path"]
            text = p.read_text()
            p.write_text(mutate.apply(text, f) if f["kind"] == "mutant" else text + "\n")
        try:
            first = go(root, repo, None)
            if first.status == "ok" and repo["language"] == "go":
                finish_go(root, repo, first, clean_tests)
            failed, second = first.failed - ever, None
            for _ in range(2):
                if failed and (second is None or second.status != "ok"):
                    second = go(root, repo, sorted({x.split("::")[0] for x in failed}))
        finally:
            subprocess.run(["git", "checkout", "-q", "--", "."], cwd=root, check=True)
        status = first.status
        if second and second.status != "ok":
            status, failed = "unconfirmable:" + second.status, set()
        seen = second.failed if second else set()
        if repo["language"] == "go" and second:      # a panic hides the names after it: confirm by file
            bad = {x.split("::")[0] for x in seen}
            seen = seen | {x for x in failed if x.split("::")[0] in bad}
        missing = set()
        if status == "ok":      # a file whose tests did not all report, and did not fail, is unknown rather than passing
            missing = clean_files - set(first.files)
            if repo["language"] in ("go", "rust"):
                missing |= {t.split("::")[0] for t in clean_tests - first.tests}
            missing -= {x.split("::")[0] for x in first.failed}
        if missing:
            status = "partial"
        confirmed = failed & seen
        row = {"id": f["id"], "kind": f["kind"], "status": status, "note": first.note[-200:],
               "failing_files": sorted({x.split("::")[0] for x in confirmed} & clean_files), "failing_tests": len(confirmed),
               "unconfirmed_tests": len(failed - confirmed), "unconfirmed": sorted(failed - confirmed)[:20],
               "missing_files": len(missing), "wall_s": round(time.time() - t, 1)}
        with path.open("a") as h:
            h.write(json.dumps(row) + "\n")
        print(repo["name"], f["id"], f["kind"], status, len(row["failing_files"]), "files", f"{row['wall_s']}s", flush=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["prepare", "reverts", "run"])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--shard", default="0/1")
    a = ap.parse_args()
    repo = corpus()[a.repo]
    if a.cmd == "prepare":
        prepare(repo)
    elif a.cmd == "reverts":
        redraw(repo)
    else:
        i, n = a.shard.split("/")
        run(repo, int(i), int(n))
