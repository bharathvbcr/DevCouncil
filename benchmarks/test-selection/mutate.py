"""Deterministic single-line fault injection, blind to every selector.

Operators are textual and act only on code (comments and string literals are
masked first). A mutant that does not compile is discarded by the oracle.
"""
import hashlib
import random
import re

EXT = {"python": (".py",), "go": (".go",), "typescript": (".ts", ".tsx"), "rust": (".rs",), "java": (".java",)}

TEST_PATH = re.compile(
    r"(^|/)(tests?|testdata|__tests__|testing|benches|benchmarks|examples?|_examples)(/|$)"
    r"|_test\.go$|\.test\.tsx?$|\.spec\.tsx?$|(^|/)test_[^/]*\.py$|_test\.py$|Test\.java$|\.d\.ts$")


def is_test_path(path):
    return bool(TEST_PATH.search(path))


def mask(text, language):
    """Blank comments and string literals, keeping every offset and newline."""
    if language == "python":
        pat = r'"""[\s\S]*?"""|\'\'\'[\s\S]*?\'\'\'|"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\'|#[^\n]*'
    elif language == "rust":
        pat = r'//[^\n]*|/\*[\s\S]*?\*/|r#+"[\s\S]*?"#+|"(?:\\[\s\S]|[^"\\])*"|\'(?:\\.[^\']*|[^\'\\\n])\''
    elif language == "go":
        pat = r'//[^\n]*|/\*[\s\S]*?\*/|`[^`]*`|"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\''
    elif language == "java":
        pat = r'//[^\n]*|/\*[\s\S]*?\*/|"""[\s\S]*?"""|"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\''
    else:
        pat = r'//[^\n]*|/\*[\s\S]*?\*/|`(?:\\[\s\S]|[^`\\])*`|"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\''
    return re.sub(pat, lambda m: re.sub(r"[^\n]", " ", m.group()), text)


def operators(language):
    ops = [
        ("eq_to_ne", r" == ", " != "), ("ne_to_eq", r" != ", " == "),
        ("lt_to_ge", r" < ", " >= "), ("gt_to_le", r" > ", " <= "),
        ("le_to_gt", r" <= ", " > "), ("ge_to_lt", r" >= ", " < "),
        ("add_to_sub", r"(?<=[\w\)]) \+ (?=1\b)", " - "), ("sub_to_add", r"(?<=[\w\)]) - (?=1\b)", " + "),
    ]
    if language == "python":
        ops += [("and_to_or", r" and ", " or "), ("or_to_and", r" or ", " and "),
                ("isnone_flip", r" is None", " is not None"), ("isnotnone_flip", r" is not None", " is None"),
                ("drop_not", r"\bif not ", "if "), ("add_not", r"\bif (?!not )", "if not "),
                ("true_to_false", r"\bTrue\b", "False"), ("false_to_true", r"\bFalse\b", "True")]
    else:
        ops += [("and_to_or", r" && ", " || "), ("or_to_and", r" \|\| ", " && "),
                ("true_to_false", r"\btrue\b", "false"), ("false_to_true", r"\bfalse\b", "true")]
    if language == "typescript":
        ops += [("seq_to_sne", r" === ", " !== "), ("sne_to_seq", r" !== ", " === ")]
    return ops


def rust_test_region(masked):
    """Offset at which a file's trailing `#[cfg(test)] mod` begins, or len."""
    m = re.search(r"#\[cfg\((?:all\()?test\b[^\]]*\]\s*(?:pub\s+)?mod\s", masked)
    return m.start() if m else len(masked)


def sites(path, text, language):
    masked = mask(text, language)
    limit = rust_test_region(masked) if language == "rust" else len(masked)
    lines = masked.split("\n")
    starts, pos = [], 0
    for line in lines:
        starts.append(pos)
        pos += len(line) + 1
    out = []
    for op, pattern, repl in operators(language):
        for m in re.finditer(pattern, masked):
            if m.start() >= limit:
                continue
            line = masked.count("\n", 0, m.start()) + 1
            src = lines[line - 1]
            stripped = src.strip()
            # Type-level and declaration-only lines cannot fail at run time.
            if language == "typescript" and re.match(r"(export )?(type|interface|import)\b|declare\b", stripped):
                continue
            if language == "typescript" and op in ("gt_to_le", "lt_to_ge") and " extends " in stripped:
                continue
            if stripped.startswith(("import ", "from ", "use ", "@", "#[", "assert", "debug_assert")):
                continue
            out.append({"path": path, "line": line, "start": m.start(), "end": m.end(),
                        "operator": op, "before": text[m.start():m.end()], "after": repl})
    return out


def sample(files, language, seed, count, per_file):
    """Shuffle every site under one seed, then take at most per_file per file."""
    every = [s for path, text in sorted(files.items()) for s in sites(path, text, language)]
    rng = random.Random(seed)
    rng.shuffle(every)
    taken, used, lines = [], {}, set()
    for s in every:
        if used.get(s["path"], 0) >= per_file or (s["path"], s["line"]) in lines:
            continue
        used[s["path"]] = used.get(s["path"], 0) + 1
        lines.add((s["path"], s["line"]))
        s["id"] = hashlib.sha256(f"{s['path']}:{s['start']}:{s['operator']}".encode()).hexdigest()[:12]
        taken.append(s)
        if len(taken) == count:
            break
    return taken, len(every)


def apply(text, site):
    assert text[site["start"]:site["end"]] == site["before"]
    return text[:site["start"]] + site["after"] + text[site["end"]:]
