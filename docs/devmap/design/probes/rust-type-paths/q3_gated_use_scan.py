#!/usr/bin/env python3
"""Q3 scan for docs/devmap/design/rust-module-visibility.md section 13 (Q3): #[cfg]-gated `use` items at
Rust path-call sites. No build; regex over source. Usage:
    python3 -I q3_gated_use_scan.py <corpus-root> <repo> [<repo> ...]
where <corpus-root>/<repo> are source snapshots. Comments and string literals are stripped.

Same-MODULE-scope counts.

Per file: modules are tracked by brace nesting of `mod name {`. A `use` and a path call are in the same
scope iff they share the innermost inline module (file module = root). Block-level `use` inside a fn is
treated as module scope (over-approximation).

Levels reported (each nested in the previous):
  A  gated name is the receiver of a path call anywhere in the file       (file-scope upper bound)
  B  ... in the SAME module scope                                          (the Q3 literal metric)
  C  B and the name is declared in the same repo (struct/enum/union/trait/type/fn-less item `Name`)
  D  C and the name has >=2 gated `use` arms in that scope                 (the R-cfg variant-set shape)
  E  B and the scope also binds the name ungated (named use, glob present, or declared item)
"""
import os, re, sys, json
sys.path.insert(0, os.path.dirname(__file__))
ROOT = sys.argv[1]
repos = sys.argv[2:]

LINE_COMMENT = re.compile(r"//[^\n]*")
BLOCK_COMMENT = re.compile(r"/\*.*?\*/", re.S)
STRING = re.compile(r'"(?:\\.|[^"\\])*"')
USE_ITEM = re.compile(
    r"((?:[ \t]*#\[[^\]]*\][ \t]*\n)*)[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?use[ \t\n]+([^;]*);", re.S
)
CALL = re.compile(r"(?<![\w:])([A-Z][A-Za-z0-9_]*)(?:::<[^>]*>)?::([a-z_][A-Za-z0-9_]*)\s*(?:::<[^>]*>)?\(")
MOD = re.compile(r"\bmod\s+([A-Za-z_]\w*)\s*\{")
DECL = re.compile(r"\b(?:struct|enum|union|trait|type)\s+([A-Z][A-Za-z0-9_]*)")



def leaf_names(tree: str):
    """Local names bound by a use tree (the text after `use`)."""
    tree = re.sub(r"\s+", " ", tree.strip())
    out = []

    def walk(prefix_last, s):
        s = s.strip()
        # split top-level commas
        parts, depth, cur = [], 0, ""
        for ch in s:
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
            if ch == "," and depth == 0:
                parts.append(cur)
                cur = ""
            else:
                cur += ch
        if cur.strip():
            parts.append(cur)
        for p in parts:
            p = p.strip()
            m = re.match(r"^(.*?)::\{(.*)\}$", p)
            if m:
                walk(m.group(1).split("::")[-1], m.group(2))
                continue
            if p.startswith("{") and p.endswith("}"):
                walk(prefix_last, p[1:-1])
                continue
            if p.endswith("*"):
                continue
            m = re.match(r"^(.*?)\s+as\s+(\w+)$", p)
            if m:
                out.append(m.group(2))
                continue
            last = p.split("::")[-1].strip()
            if last == "self":
                last = prefix_last
            if re.match(r"^\w+$", last):
                out.append(last)

    walk("", tree)
    return out



def scopes(src):
    """list of (offset, module_id) boundaries: module id at each offset via a sorted event list."""
    events = []  # (pos, kind, name)
    for m in MOD.finditer(src):
        events.append((m.end() - 1, "open_mod", m.group(1)))
    for i, ch in enumerate(src):
        if ch == "{":
            events.append((i, "open", None))
        elif ch == "}":
            events.append((i, "close", None))
    events.sort(key=lambda e: (e[0], 0 if e[1] == "open_mod" else 1))
    stack = []  # entries: is_mod, id
    ids = {}
    out = []  # (pos, module id after event)
    cur = ()
    modcount = 0
    pending_mod = None
    for pos, kind, name in events:
        if kind == "open_mod":
            pending_mod = name
            continue
        if kind == "open":
            if pending_mod is not None:
                modcount += 1
                stack.append((True, modcount))
                pending_mod = None
            else:
                stack.append((False, 0))
        else:
            if stack:
                stack.pop()
        cur = tuple(i for is_mod, i in stack if is_mod)
        out.append((pos, cur))
    return out


def module_at(bounds, pos, keys=None):
    # binary search last boundary <= pos
    lo, hi = 0, len(bounds)
    while lo < hi:
        mid = (lo + hi) // 2
        if bounds[mid][0] <= pos:
            lo = mid + 1
        else:
            hi = mid
    return bounds[lo - 1][1] if lo else ()


levels = ["A", "B", "C", "D", "E"]
tot = {k: 0 for k in levels}
tot_sites = {k: 0 for k in levels}
tot["path_calls"] = 0
examples = {k: [] for k in levels}
per = {}
for repo in repos:
    base = os.path.join(ROOT, repo)
    files = []
    declared = set()
    for d, dirs, fs in os.walk(base):
        dirs[:] = [x for x in dirs if x not in (".git", "target", "node_modules", ".devcouncil")]
        for fn in fs:
            if fn.endswith(".rs"):
                files.append(os.path.join(d, fn))
    texts = {}
    for path in files:
        try:
            src = open(path, encoding="utf-8", errors="replace").read()
        except OSError:
            continue
        src = BLOCK_COMMENT.sub(lambda m: "\n" * m.group(0).count("\n"), src)
        src = LINE_COMMENT.sub("", src)
        texts[path] = src
        declared.update(DECL.findall(src))
    r = {k: 0 for k in levels}
    rs = {k: 0 for k in levels}
    npc = 0
    for path, src in texts.items():
        nostr = STRING.sub(lambda m: '"' + " " * (len(m.group(0)) - 2) + '"' if len(m.group(0)) >= 2 else m.group(0), src)
        bounds = scopes(nostr)
        calls = {}
        for m in CALL.finditer(nostr):
            key = (m.group(1), module_at(bounds, m.start()))
            calls[key] = calls.get(key, 0) + 1
        npc += sum(calls.values())
        file_calls = {}
        for (name, _), n in calls.items():
            file_calls[name] = file_calls.get(name, 0) + n
        # per (name, scope): count gated arms, ungated arms
        arms = {}
        for m in USE_ITEM.finditer(src):
            attrs = m.group(1) or ""
            scope = module_at(bounds, m.start())
            gated = bool(re.search(r"#\[cfg\(", attrs))
            is_glob = m.group(2).strip().endswith("*")
            names = leaf_names(m.group(2))
            if is_glob:
                arms.setdefault(("*", scope), [0, 0])[1 if not gated else 0] += 1
            for name in names:
                arms.setdefault((name, scope), [0, 0])[0 if gated else 1] += 1
        for (name, scope), (g, u) in arms.items():
            if name == "*" or g == 0:
                continue
            a_calls = file_calls.get(name, 0)
            b_calls = calls.get((name, scope), 0)
            if a_calls:
                r["A"] += 1
                rs["A"] += a_calls
            if b_calls:
                r["B"] += 1
                rs["B"] += b_calls
                if len(examples["B"]) < 12:
                    examples["B"].append((repo, os.path.relpath(path, base), name, b_calls, g, u))
                if name in declared:
                    r["C"] += 1
                    rs["C"] += b_calls
                    if len(examples["C"]) < 25:
                        examples["C"].append((repo, os.path.relpath(path, base), name, b_calls, g, u))
                    if g >= 2:
                        r["D"] += 1
                        rs["D"] += b_calls
                        examples["D"].append((repo, os.path.relpath(path, base), name, b_calls, g, u))
                if u > 0 or arms.get(("*", scope), [0, 0])[1] > 0:
                    r["E"] += 1
                    rs["E"] += b_calls
    per[repo] = (r, rs, npc)
    for k in levels:
        tot[k] += r[k]
        tot_sites[k] += rs[k]
    tot["path_calls"] += npc
for repo, (r, rs, npc) in per.items():
    if npc:
        print(repo, "names", r, "sites", rs, "path_calls", npc)
print("TOTAL names", {k: tot[k] for k in levels}, "sites", tot_sites, "path_calls", tot["path_calls"])
for k in levels:
    print("%s: names=%d sites=%d  sites/path_calls=%.4f%%" % (k, tot[k], tot_sites[k], 100.0 * tot_sites[k] / max(1, tot["path_calls"])))
for k in ("B", "C", "D"):
    for e in examples[k]:
        print("EX", k, *e)
