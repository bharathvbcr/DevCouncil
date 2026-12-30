#!/usr/bin/env python3
"""Every selector under test: a changed location in, a set of test files out.

Selectors see the clean tree and the changed line ranges. They never see the
ground truth. The test-file universe (files that executed at least one test in
the clean runs) is applied afterwards, identically, to every arm.

  arms.py --repo NAME --devmap BIN     writes data/NAME/selected.jsonl
      --prototype-devmap BIN           adds the `prototype` arm: a build from before the
                                       rule shipped, which still reads DEVMAP_EXP_TEST_SELECTION
"""
import argparse
import ast
import collections
import json
import os
import pathlib
import re
import subprocess
import sys
import time

import mutate
import oracle

IDENT = re.compile(r"[A-Za-z_]\w*")


# ---- changed locations -------------------------------------------------------

def locations(fault):
    """[(path, start_line, end_line)] in the clean tree."""
    if fault["kind"] == "mutant":
        return [(fault["path"], fault["line"], fault["line"])]
    merged = []
    for p, s, e in sorted(map(tuple, fault["locations"])):
        if merged and merged[-1][0] == p and s <= merged[-1][2] + 1:
            merged[-1] = (p, merged[-1][1], max(e, merged[-1][2]))
        else:
            merged.append((p, s, e))
    return merged


# ---- definitions, shared by the name-based arms --------------------------------

DEFS = {
    "python": r"^(?P<i>[ \t]*)(?:async\s+)?(?:def|class)\s+(?P<n>\w+)|^(?P<i2>)(?P<n2>\w+)\s*(?::[^=\n]+)?=(?!=)",
    "go": r"^(?P<i>)func\s+(?:\([^)]*\)\s*)?(?P<n>\w+)|^(?P<i2>)(?:type|var|const)\s+(?P<n2>\w+)",
    "rust": r"^(?P<i>[ \t]*)(?:pub(?:\([^)]*\))?\s+)?(?:default\s+|const\s+|async\s+|unsafe\s+)*(?:fn|struct|enum|trait|union|type|static|const|macro_rules!|mod)\s+(?P<n>\w+)|^(?P<i2>[ \t]*)impl\b[^{\n]*?(?P<n2>\w+)(?:<[^{\n]*>)?\s*(?:where[^{\n]*)?\{",
    "typescript": r"^(?P<i>[ \t]*)(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\*?|class|const|let|var|interface|type|enum)\s+(?P<n>\w+)|^(?P<i2>[ \t]+)(?:(?:public|private|protected|static|readonly|override|async|get|set)\s+)*(?P<n2>#?\w+)\s*(?:=\s*(?:async\s*)?\([^)\n]*\)|(?:<[^\n(]*>)?\([^\n]*\))[^;\n]*(?:\{|=>)\s*$",
    "java": r"^(?P<i>[ \t]*)(?:(?:public|private|protected|static|final|abstract|sealed)\s+)*(?:class|interface|enum|record|@interface)\s+(?P<n>\w+)|^(?P<i2>[ \t]+)(?:(?:public|private|protected|static|final|abstract|synchronized|default)\s+)*(?:<[^\n(]*>\s*)?[\w.<>\[\], ?]+\s+(?P<n2>\w+)\s*\([^;\n]*$",
}
KEYWORDS = set("if for while switch catch return else new function constructor async await with".split())


def is_ts_method(masked, at):
    """`name(params): type {` is a definition; `name(args, () => {` is a call."""
    line_end = masked.find("\n", at)
    line_end = len(masked) if line_end < 0 else line_end
    rest = masked[at:line_end]
    if re.match(r"\w+\s*=", rest):
        return True
    i, depth = rest.index("("), 0
    for j in range(i, len(rest)):
        depth += {"(": 1, ")": -1}.get(rest[j], 0)
        if depth == 0:
            return bool(re.match(r"\s*(:.*)?\{\s*$", rest[j + 1:]))
    return False


def definitions(text, masked, language):
    """[(name, first_line, last_line)] by indentation, which gofmt, rustfmt,
    prettier and google-java-format all make reliable."""
    lines = masked.split("\n")
    out = []
    for m in re.finditer(DEFS[language], masked, re.M):
        name = (m.group("n") or m.group("n2") or "").lstrip("#")
        if not name or name in KEYWORDS:
            continue
        at = m.start("n") if m.group("n") else m.start("n2")
        start = masked.count("\n", 0, at) + 1
        indent = len(lines[start - 1]) - len(lines[start - 1].lstrip())
        if language == "typescript":
            if m.group("n") and indent and re.search(r"\b(?:const|let|var)\s+$", masked[m.start():at]):
                continue      # a local belongs to the function around it
            if m.group("n2") and not is_ts_method(masked, at):
                continue
        end = start
        for j in range(start, len(lines)):
            s = lines[j].strip()
            if not s:
                continue
            ind = len(lines[j]) - len(lines[j].lstrip())
            if ind < indent or (ind == indent and s[0] not in "})]{>" and not s.startswith("where")):
                break
            end = j + 1
            if ind == indent and s[0] == "}" and not s.endswith("{"):
                break
        out.append((name, start, end))
    return out


class Tree:
    def __init__(self, root, repo):
        self.root, self.repo, self.lang = root, repo, repo["language"]
        ext = mutate.EXT[self.lang]
        self.text = {}
        for f in oracle.tracked(root):
            if f.endswith(ext) and not any(f.startswith(x) for x in repo.get("exclude", [])) and (root / f).is_file():
                self.text[f] = (root / f).read_text(errors="replace")
        self.masked = {f: mutate.mask(t, self.lang) for f, t in self.text.items()}
        self.defs = {f: definitions(self.text[f], self.masked[f], self.lang) for f in self.text}

    def enclosing(self, path, start, end):
        """Every definition overlapping the changed lines, innermost per line."""
        names = set()
        for line in range(start, end + 1):
            hit = [d for d in self.defs.get(path, []) if d[1] <= line <= d[2]]
            if hit:
                names.add(max(hit, key=lambda d: (d[1], -d[2]))[0])
        return names


# ---- baselines -----------------------------------------------------------------

def arm_mention(tree, locs, tests):
    """One hop: test files that mention an edited definition's name."""
    names = set().union(*[tree.enclosing(*l) for l in locs])
    return {t for t in tests if names & set(IDENT.findall(tree.masked.get(t, "")))}


def arm_convention(tree, locs, tests):
    """The test files a developer would guess from the path alone."""
    out = set()
    for path, _, _ in locs:
        p = pathlib.PurePosixPath(path)
        stem = p.stem.strip("_").lower()
        if stem in ("index", "mod", "lib", "main", "init", "__init__"):
            stem = p.parent.name.lower()
        for t in tests:
            q = pathlib.PurePosixPath(t)
            s = re.sub(r"(\.test|\.spec|_test)$", "", q.name.rsplit(".", 1)[0])
            s = re.sub(r"^test_|Test$|Tests$", "", s).lower()
            if t == path or s == stem or (tree.lang == "go" and q.parent == p.parent):
                out.add(t)
    return out


class Names:
    """Transitive name reachability after NameRTS (arXiv:2605.25356), without its
    execution-based pruning: any mention of a name may reach every definition of
    that name."""

    def __init__(self, tree):
        self.tree = tree
        self.mentions = collections.defaultdict(set)   # name -> elements that mention it
        self.names = {}                                # element -> names it defines
        for f, masked in tree.masked.items():
            owner = [None] * (masked.count("\n") + 2)
            for name, s, e in sorted(tree.defs[f], key=lambda d: (d[1], -d[2])):
                for l in range(s, e + 1):
                    owner[l] = (f, name, s)
            for i, line in enumerate(masked.split("\n"), 1):
                el = owner[i] or (f, None, 0)
                self.names[el] = el[1]
                for w in IDENT.findall(line):
                    self.mentions[w].add(el)

    def select(self, locs, tests):
        start = set()
        for path, s, e in locs:
            for line in range(s, e + 1):
                hit = [d for d in self.tree.defs.get(path, []) if d[1] <= line <= d[2]]
                start |= {(path, d[0], d[1]) for d in hit} or {(path, None, 0)}
        seen, todo, files = set(start), list(start), set()
        while todo:
            el = todo.pop()
            files.add(el[0])
            if el[1] is None:
                # Module-level code: everything the file defines may see it.
                nxt = {(el[0], d[0], d[1]) for d in self.tree.defs[el[0]]}
            else:
                nxt = self.mentions[el[1]]
            for n in nxt - seen:
                seen.add(n)
                todo.append(n)
        return files & tests


class Closure:
    """Reverse import closure at the granularity the language compiles or loads."""

    def __init__(self, tree):
        self.tree, self.users = tree, collections.defaultdict(set)
        getattr(self, "build_" + tree.lang)()

    def edge(self, user, used):
        if user != used:
            self.users[used].add(user)

    def build_python(self):
        files = self.tree.text
        mod = {}
        for f in files:
            for r in ("src/", ""):
                if f.startswith(r):
                    name = f[len(r):-3].replace("/", ".")
                    mod.setdefault(name[:-9] if name.endswith(".__init__") else name, f)
                    break
        for f, text in files.items():
            try:
                nodes = ast.walk(ast.parse(text))
            except SyntaxError:
                continue
            here = f[4:] if f.startswith("src/") else f
            pkg = here[:-3].split("/")[:-1]
            for n in nodes:
                wanted = []
                if isinstance(n, ast.Import):
                    wanted = [a.name for a in n.names]
                elif isinstance(n, ast.ImportFrom):
                    base = pkg[:len(pkg) - n.level + 1] if n.level else []
                    stem = ".".join(base + (n.module.split(".") if n.module else []))
                    wanted = [stem] + [f"{stem}.{a.name}" for a in n.names]
                for w in wanted:
                    parts = w.split(".")
                    for i in range(1, len(parts) + 1):   # parent packages load too
                        hit = mod.get(".".join(parts[:i]))
                        if hit:
                            self.edge(f, hit)
        for f in files:                                   # pytest loads conftest for its subtree
            if f.endswith("conftest.py"):
                d = os.path.dirname(f)
                for t in files:
                    if t.startswith(d + "/"):
                        self.edge(t, f)

    def build_typescript(self):
        files = set(self.tree.text)
        own = json.loads((self.tree.root / "package.json").read_text())["name"]
        for f, text in self.tree.text.items():
            for spec in re.findall(r"""(?:from|import|require|mock|importActual)\s*\(?\s*['"]([^'"\n]+)['"]""", text):
                if spec == own or spec.startswith(own + "/"):   # the package importing itself by name
                    base = os.path.normpath("src/" + (spec[len(own) + 1:] or "index"))
                elif spec.startswith("."):
                    base = os.path.normpath(os.path.join(os.path.dirname(f), spec))
                else:
                    continue
                stem = re.sub(r"\.(m?js|jsx|ts|tsx)$", "", base)
                for c in (base, stem + ".ts", stem + ".tsx", base + "/index.ts", base + "/index.tsx", stem + ".d.ts"):
                    if c in files:
                        self.edge(f, c)
                        break

    def build_go(self):
        root = self.tree.root
        env = dict(os.environ, GOPROXY="off", GOFLAGS="-mod=mod")
        out = subprocess.run(["go", "list", "-json=ImportPath,Dir,Imports,TestImports,XTestImports", "./..."], cwd=root,
                             capture_output=True, text=True, check=True, env=env).stdout
        dec, pos, pk = json.JSONDecoder(), 0, []
        while pos < len(out.rstrip()):
            o, pos = dec.raw_decode(out, pos)
            pk.append(o)
            while pos < len(out) and out[pos].isspace():
                pos += 1
        d = {p["ImportPath"]: os.path.relpath(p["Dir"], root) for p in pk}
        by = collections.defaultdict(lambda: ([], []))
        for f in self.tree.text:
            by[os.path.dirname(f) or "."][f.endswith("_test.go")].append(f)
        for p in pk:
            src, tst = by[d[p["ImportPath"]]]
            for a in src:
                for b in src + tst:
                    self.edge(b, a)
            for a in tst:                                  # helpers shared inside a test package
                for b in tst:
                    self.edge(b, a)
            for users, imports in ((src, p.get("Imports")), (tst, (p.get("TestImports") or []) + (p.get("XTestImports") or []))):
                for i in imports or []:
                    if i in d:
                        for used in by[d[i]][0]:
                            for u in users:
                                self.edge(u, used)

    def build_rust(self):
        """Crate granularity: a crate is one compilation unit."""
        root = self.tree.root
        meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=root,
                                         capture_output=True, text=True, check=True).stdout)
        dirs = {p["name"]: os.path.relpath(os.path.dirname(p["manifest_path"]), root) for p in meta["packages"]}
        owner = {}
        for f in self.tree.text:
            own = [n for n, d in dirs.items() if d == "." or f.startswith(d + "/")]
            if own:
                owner[f] = max(own, key=lambda n: len(dirs[n]) if dirs[n] != "." else 0)
        group = collections.defaultdict(list)
        for f, n in owner.items():
            group[n].append(f)
        for p in meta["packages"]:
            for a in group[p["name"]]:
                for b in group[p["name"]]:
                    self.edge(b, a)
            for dep in p["dependencies"]:
                for used in group.get(dep["name"], []):
                    for u in group[p["name"]]:
                        self.edge(u, used)

    def build_java(self):
        """Class granularity after STARTS: a file uses a type it mentions."""
        types = collections.defaultdict(list)
        for f in self.tree.text:
            types[pathlib.PurePosixPath(f).stem].append(f)
        for f, masked in self.tree.masked.items():
            for w in set(IDENT.findall(masked)):
                for used in types.get(w, []):
                    self.edge(f, used)

    def select(self, locs, tests):
        seen = {l[0] for l in locs}
        todo = list(seen)
        while todo:
            for u in self.users[todo.pop()] - seen:
                seen.add(u)
                todo.append(u)
        return seen & tests


# ---- DevMap --------------------------------------------------------------------

class DevMap:
    def __init__(self, binary, root, db):
        self.base = [binary, "--root", str(root), "--db", str(db), "--no-daemon", "--json"]
        self.root = root

    def call(self, *args, env=None):
        t = time.time()
        p = subprocess.run([*self.base, *args], cwd=self.root, capture_output=True, text=True, env=dict(os.environ, **(env or {})))
        ms = (time.time() - t) * 1000
        try:
            v = json.loads(p.stdout)
        except ValueError:
            raise SystemExit(f"devmap {args}: {p.returncode} {p.stdout[:300]} {p.stderr[:600]}")
        if p.returncode:
            raise SystemExit(f"devmap {args}: exit {p.returncode}: {p.stdout[:300]} {p.stderr[:300]}")
        return v, ms

    def blast(self, locs, *extra, env=None):
        files, complete, ms, kinds = set(), True, 0.0, set()
        for path, s, e in locs:
            v, t = self.call("blast", "--at", f"{path}:{s}-{e}", *extra, env=env)
            files |= {x["path"] for x in v["tests"]}
            complete &= v["complete"]
            kinds |= {u["kind"] for u in v["unavailable"]} | {"unattributed:" + str(u.get("reason")) for u in v["unattributed"]}
            ms += t
        return files, complete, ms, sorted(kinds)

    def affected(self, locs, *extra, env=None):
        v, ms = self.call("affected", *sorted({l[0] for l in locs}), *extra, env=env)
        complete = not v["tests"].get("hidden") and not v.get("walk_incomplete") and not v["tests"].get("walk_incomplete")
        return {x["path"] for x in v["tests"]["items"]}, bool(complete), ms, [f"hidden:{v['tests'].get('hidden')}"]


def files_with_tests(repo, data):
    """Files that ran a test in the clean runs, less any the runner should not have picked up."""
    files = json.loads((data / "clean.json").read_text())["runs"][0]["files"]
    return {f for f in files if not f.startswith(tuple(repo.get("not_tests", ())))}


def build(devmap, root, db):
    """A cold index of `root` at `db`; the seconds it took."""
    db.parent.mkdir(exist_ok=True)
    for old in db.parent.glob(db.name + "*"):
        old.unlink()
    t = time.time()
    subprocess.run([devmap, "--root", str(root), "--db", str(db), "--no-daemon", "--progress", "never", "build"], check=True,
                   capture_output=True)
    return time.time() - t


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--devmap", required=True)
    ap.add_argument("--prototype-devmap")
    a = ap.parse_args()
    repo = oracle.corpus()[a.repo]
    root = oracle.WORK / "repos" / repo["name"]
    data = oracle.WORK / "data" / repo["name"]
    dirty = subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], cwd=root, capture_output=True, text=True).stdout
    if dirty:
        sys.exit(f"{repo['name']}: the tree is not clean:\n{dirty}")
    db = oracle.WORK / "db" / f"{repo['name']}.sqlite"
    build_s = build(a.devmap, root, db)
    tests = files_with_tests(repo, data)
    tree = Tree(root, repo)
    names, closure, dm = Names(tree), Closure(tree), DevMap(a.devmap, root, db)
    prototype = None
    if a.prototype_devmap:
        old_db = oracle.WORK / "db" / f"{repo['name']}.prototype.sqlite"
        build(a.prototype_devmap, root, old_db)
        prototype = DevMap(a.prototype_devmap, root, old_db)
    with (data / "selected.jsonl").open("w") as h:
        for f in json.loads((data / "faults.json").read_text()):
            if f["kind"] == "placebo":
                continue
            locs = locations(f)
            row = {"id": f["id"], "arms": {}}
            prototyped = {"prototype": prototype.blast(locs, env={"DEVMAP_EXP_TEST_SELECTION": "1"})} if prototype else {}
            for arm, (files, complete, ms, why) in {
                "blast": dm.blast(locs),
                **prototyped,
                "blast_deep": dm.blast(locs, "--depth", "16"),
                "affected": dm.affected(locs),
                "affected_wide": dm.affected(locs, "--budget", "100000", "--depth", "16"),
            }.items():
                row["arms"][arm] = {"files": sorted(files & tests), "outside": len(files - tests), "complete": complete, "ms": round(ms, 1), "why": why}
            for arm, files in {
                "mention": arm_mention(tree, locs, tests), "convention": arm_convention(tree, locs, tests),
                "names": names.select(locs, tests), "closure": closure.select(locs, tests),
            }.items():
                row["arms"][arm] = {"files": sorted(files)}
            row["arms"]["cheap"] = {"files": sorted(set(row["arms"]["mention"]["files"]) | set(row["arms"]["convention"]["files"]))}
            h.write(json.dumps(row) + "\n")
    print(repo["name"], f"build {build_s:.1f}s,", len(tests), "test files")


if __name__ == "__main__":
    main()
