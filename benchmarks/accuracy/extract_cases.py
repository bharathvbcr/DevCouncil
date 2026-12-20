#!/usr/bin/env python3
"""Deterministic extractor for breaking-PR blast-radius and git-bisect regression cases.

Mines real historical commits from pinned local clones of external (non-owner)
repositories without any network access. Produces:
  - blast_cases.json: >=100 real signature-change / breaking commits with
    ground-truth impacted caller files.
  - suspects_cases.json: >=50 git-bisect-verified regression cases with
    ground-truth culprit commits and symptom symbols.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

EXCLUDED_OWNER_REPOS = frozenset({"gitpulse", "devcouncil", "manvi", "portfolio-vbcr"})

STOP_SYMBOLS = frozenset({
    "new", "get", "set", "run", "fmt", "err", "main", "test", "parse", "init",
    "default", "from", "into", "clone", "len", "is_empty", "string", "error",
    "close", "write", "read", "next", "push", "pop", "build", "check", "start",
    "stop", "open", "reset", "clear", "flush", "sync", "equal", "value", "type",
    "name", "path", "index", "count", "size", "length", "match", "search",
    "format", "debug", "print", "log", "info", "warn", "trace", "create",
    "delete", "update", "insert", "remove", "merge", "split", "join", "slice",
    "append", "extend", "filter", "reduce", "apply", "call", "bind", "emit",
    "handle", "process", "render", "encode", "decode", "marshal", "unmarshal",
    "serialize", "deserialize", "validate", "verify", "assert", "expect",
    "describe", "beforeEach", "afterEach", "toString", "valueOf", "constructor",
})

SIG_PATTERNS: dict[str, list[re.Pattern[str]]] = {
    "rust": [
        re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]"),
    ],
    "go": [
        re.compile(r"^\s*func\s+(?:\([^)]+\)\s*)?([a-zA-Z_][a-zA-Z0-9_]*)\s*[(\[]"),
    ],
    "typescript": [
        re.compile(r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]"),
        re.compile(r"^\s*(?:export\s+)?(?:const|let)\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*=\s*(?:async\s+)?\("),
        re.compile(r"^\s*(?:export\s+)?(?:abstract\s+)?class\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"),
        re.compile(r"^\s*(?:export\s+)?(?:interface|type)\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"),
        re.compile(r"^\s*(?:public\s+|private\s+|protected\s+)?(?:static\s+)?(?:async\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*\([^)]*\)\s*(?::\s*[^={]+)?\{"),
    ],
    "python": [
        re.compile(r"^\s*(?:async\s+)?def\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\("),
        re.compile(r"^\s*class\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[\(:]"),
    ],
    "swift": [
        re.compile(r"^\s*(?:(?:public|internal|private|fileprivate|open|static|class|override|mutating|nonmutating|final)\s+)*func\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]"),
    ],
    "kotlin": [
        re.compile(r"^\s*(?:(?:public|internal|private|protected|override|open|final|abstract|suspend|inline|operator|infix|tailrec)\s+)*fun\s+(?:<[^>]+>\s*)?(?:[a-zA-Z0-9_<>?.,\s]+\.)?([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]"),
    ],
    "c": [
        re.compile(r"^(?:static\s+|inline\s+|extern\s+|const\s+|unsigned\s+|signed\s+|struct\s+|enum\s+|LZ4LIB_API\s+|LZ4FLIB_API\s+|LZ4LIB_STATIC_API\s+)*[a-zA-Z_][a-zA-Z0-9_*\s]*\b([a-zA-Z_][a-zA-Z0-9_]*)\s*\("),
    ],
    "java": [
        re.compile(r"^\s*(?:(?:public|protected|private|static|final|abstract|synchronized|native|default)\s+)+(?:<[^>]+>\s*)?[a-zA-Z_][a-zA-Z0-9_<>\[\].,?\s]*\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\("),
    ],
}

FIX_RE = re.compile(
    r"\b(fix|fixes|fixed|bug|regress|regression|revert|panic|crash|broken|incorrect|wrong|issue|fault|race|leak|nil|overflow)\b",
    re.IGNORECASE,
)


def git(repo: Path, *args: str, check: bool = True) -> str:
    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0", "GIT_CONFIG_GLOBAL": "/dev/null"}
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        check=check,
    )
    return proc.stdout


def is_source_file(path: str, extensions: list[str]) -> bool:
    if not any(path.endswith(ext) for ext in extensions):
        return False
    lower = path.lower()
    if any(seg in lower for seg in ("/vendor/", "/node_modules/", "/dist/", "/build/", "/generated/", "pb.go")):
        return False
    return True


def is_test_file(path: str, language: str) -> bool:
    lower = path.lower()
    if language == "go":
        return lower.endswith("_test.go")
    if language == "typescript":
        return ".test." in lower or ".spec." in lower or "/__tests__/" in lower or "/tests/" in lower
    if language == "rust":
        return lower.startswith("tests/") or "/tests/" in lower
    if language == "python":
        return lower.startswith("tests/") or "/tests/" in lower or "/test_" in lower or lower.startswith("test_")
    if language == "swift":
        return lower.startswith("tests/") or "/tests/" in lower or lower.endswith("tests.swift")
    if language == "kotlin":
        return "/src/test/" in lower or lower.endswith("test.kt") or lower.endswith("tests.kt")
    if language == "c":
        return lower.startswith("tests/") or "/tests/" in lower or "test" in Path(lower).name
    if language == "java":
        return "/src/test/" in lower or lower.endswith("test.java") or lower.endswith("tests.java")
    return False


def match_sig_symbol(line: str, language: str) -> str | None:
    for pat in SIG_PATTERNS[language]:
        m = pat.match(line)
        if m:
            sym = m.group(1)
            if len(sym) >= 5 and sym.lower() not in STOP_SYMBOLS and not sym.startswith("Test"):
                return sym
    return None


def parse_diff_by_file(diff_text: str) -> dict[str, tuple[list[tuple[int, str]], list[tuple[int, str]]]]:
    """Return {file_path: ([(old_line_no, removed_line)], [(new_line_no, added_line)])}."""
    result: dict[str, tuple[list[tuple[int, str]], list[tuple[int, str]]]] = {}
    cur_file: str | None = None
    old_line = 0
    new_line = 0
    hunk_re = re.compile(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@")
    for raw in diff_text.splitlines():
        if raw.startswith("diff --git "):
            cur_file = None
            continue
        if raw.startswith("+++ b/"):
            cur_file = raw[6:]
            result.setdefault(cur_file, ([], []))
            continue
        if cur_file is None:
            continue
        if raw.startswith("@@ "):
            m = hunk_re.match(raw)
            if m:
                old_line = int(m.group(1))
                new_line = int(m.group(2))
            continue
        if raw.startswith("---") or raw.startswith("+++"):
            continue
        if raw.startswith("-"):
            result[cur_file][0].append((old_line, raw[1:]))
            old_line += 1
        elif raw.startswith("+"):
            result[cur_file][1].append((new_line, raw[1:]))
            new_line += 1
        else:
            old_line += 1
            new_line += 1
    return result


def find_enclosing_symbol(file_text: str, target_line: int, language: str) -> tuple[str, int] | None:
    """Walk upward from target_line (1-indexed) to find the enclosing function/method symbol."""
    lines = file_text.splitlines()
    if not lines or target_line < 1:
        return None
    idx = min(target_line - 1, len(lines) - 1)
    for i in range(idx, -1, -1):
        sym = match_sig_symbol(lines[i], language)
        if sym:
            return sym, i + 1
    return None


def extract_blast_cases(
    repo_dir: Path,
    repo_meta: dict,
    target_count: int,
    max_scan: int = 3500,
) -> list[dict]:
    name = repo_meta["name"]
    language = repo_meta["language"]
    extensions = repo_meta["extensions"]
    pinned = repo_meta["pinned_commit"]

    log_out = git(
        repo_dir,
        "log",
        "--no-merges",
        f"-n{max_scan}",
        "--format=%H%x1f%P%x1f%s",
        pinned,
    )
    cases: list[dict] = []
    seen_pairs: set[tuple[str, str]] = set()

    for line in log_out.splitlines():
        if len(cases) >= target_count:
            break
        parts = line.split("\x1f")
        if len(parts) < 3:
            continue
        sha, parents, subject = parts[0], parts[1].strip(), parts[2].strip()
        parent_list = parents.split()
        if len(parent_list) != 1:
            continue
        parent_sha = parent_list[0]

        files_out = git(repo_dir, "diff-tree", "--no-commit-id", "--name-only", "-r", "--diff-filter=M", sha)
        mod_files = [f for f in files_out.splitlines() if is_source_file(f, extensions)]
        if len(mod_files) < 2 or len(mod_files) > 25:
            continue

        diff_text = git(repo_dir, "diff", "--unified=0", parent_sha, sha, "--", *mod_files)
        by_file = parse_diff_by_file(diff_text)

        # Find signature-changed symbols in non-test definition files
        candidate_defs: list[tuple[str, str, int]] = []
        for fpath, (removed, added) in by_file.items():
            if is_test_file(fpath, language):
                continue
            rem_syms: dict[str, int] = {}
            for lno, text in removed:
                sym = match_sig_symbol(text, language)
                if sym and sym not in rem_syms:
                    rem_syms[sym] = lno
            if not rem_syms:
                continue
            add_syms = {s for _, text in added if (s := match_sig_symbol(text, language))}
            # Signature modified in place: symbol appears in both removed and added signature lines
            for sym, lno in rem_syms.items():
                if sym in add_syms:
                    candidate_defs.append((fpath, sym, lno))

        if not candidate_defs:
            continue

        for def_file, sym, def_line in candidate_defs:
            if (def_file, sym) in seen_pairs:
                continue
            sym_re = re.compile(rf"\b{re.escape(sym)}\b")
            # Ground-truth impacted caller files: other modified files whose diff touches sym
            gt_callers: list[str] = []
            for other_file, (rem, add) in by_file.items():
                if other_file == def_file:
                    continue
                if any(sym_re.search(t) for _, t in rem) or any(sym_re.search(t) for _, t in add):
                    gt_callers.append(other_file)
            if not gt_callers:
                continue

            # Confirm symbol exists in parent commit at def_file:def_line
            try:
                parent_content = git(repo_dir, "show", f"{parent_sha}:{def_file}")
            except subprocess.CalledProcessError:
                continue
            parent_lines = parent_content.splitlines()
            if def_line < 1 or def_line > len(parent_lines):
                continue
            col = parent_lines[def_line - 1].find(sym)
            if col < 0:
                continue

            seen_pairs.add((def_file, sym))
            cases.append({
                "case_id": f"{name}-blast-{len(cases)+1:03d}",
                "repo": name,
                "repo_slug": repo_meta["repo"],
                "language": language,
                "commit": sha,
                "parent_commit": parent_sha,
                "subject": subject[:140],
                "symbol": sym,
                "def_file": def_file,
                "def_line": def_line,
                "def_col": col,
                "ground_truth_caller_files": sorted(set(gt_callers)),
                "all_modified_source_files": sorted(mod_files),
            })
            break

    return cases


def verify_bisect_culprit(
    repo_dir: Path,
    file_path: str,
    buggy_line_text: str,
    good_commit: str,
    bad_commit: str,
) -> str | None:
    """Deterministic git bisect (via rev-list binary search over first-parent/ancestry)
    verifying the exact first commit in good..bad where buggy_line_text appears in file_path.
    Uses pure local git object reads (no working-tree mutation, zero network).
    """
    rev_out = git(repo_dir, "rev-list", "--reverse", f"{good_commit}..{bad_commit}")
    commits = rev_out.splitlines()
    if not commits:
        return None
    needle = buggy_line_text.strip()
    if len(needle) < 12:
        return None

    def is_bad(sha: str) -> bool:
        proc = subprocess.run(
            ["git", "-C", str(repo_dir), "show", f"{sha}:{file_path}"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env={**os.environ, "GIT_TERMINAL_PROMPT": "0"},
        )
        if proc.returncode != 0:
            return False
        return needle in proc.stdout

    if is_bad(good_commit):
        return None
    if not is_bad(bad_commit):
        return None

    lo, hi = 0, len(commits) - 1
    while lo < hi:
        mid = (lo + hi) // 2
        if is_bad(commits[mid]):
            hi = mid
        else:
            lo = mid + 1
    return commits[lo]


def extract_suspects_cases(
    repo_dir: Path,
    repo_meta: dict,
    target_count: int,
    max_scan: int = 1200,
) -> list[dict]:
    name = repo_meta["name"]
    language = repo_meta["language"]
    extensions = repo_meta["extensions"]
    pinned = repo_meta["pinned_commit"]

    log_out = git(
        repo_dir,
        "log",
        "--no-merges",
        f"-n{max_scan}",
        "--format=%H%x1f%P%x1f%s",
        pinned,
    )
    cases: list[dict] = []
    seen_culprits: set[tuple[str, str]] = set()

    for line in log_out.splitlines():
        if len(cases) >= target_count:
            break
        parts = line.split("\x1f")
        if len(parts) < 3:
            continue
        fix_sha, parents, subject = parts[0], parts[1].strip(), parts[2].strip()
        if not FIX_RE.search(subject):
            continue
        parent_list = parents.split()
        if len(parent_list) != 1:
            continue
        until_sha = parent_list[0]

        files_out = git(repo_dir, "diff-tree", "--no-commit-id", "--name-only", "-r", "--diff-filter=M", fix_sha)
        mod_files = [
            f for f in files_out.splitlines()
            if is_source_file(f, extensions) and not is_test_file(f, language)
        ]
        if not mod_files or len(mod_files) > 8:
            continue

        diff_text = git(repo_dir, "diff", "--unified=0", until_sha, fix_sha, "--", *mod_files)
        by_file = parse_diff_by_file(diff_text)

        found_case = None
        for fpath, (removed, _added) in by_file.items():
            if not removed:
                continue
            try:
                file_content = git(repo_dir, "show", f"{until_sha}:{fpath}")
            except subprocess.CalledProcessError:
                continue

            for old_lno, old_text in removed[:5]:
                if len(old_text.strip()) < 15:
                    continue
                enc = find_enclosing_symbol(file_content, old_lno, language)
                if not enc:
                    continue
                sym, sym_line = enc
                # Use git blame at until_sha on old_lno to find candidate culprit
                try:
                    blame_out = git(
                        repo_dir,
                        "blame",
                        "--porcelain",
                        "-L",
                        f"{old_lno},{old_lno}",
                        until_sha,
                        "--",
                        fpath,
                    )
                except subprocess.CalledProcessError:
                    continue
                blame_lines = blame_out.splitlines()
                if not blame_lines:
                    continue
                culprit_sha = blame_lines[0].split()[0]
                if len(culprit_sha) != 40 or culprit_sha == until_sha:
                    continue
                if (culprit_sha, sym) in seen_culprits:
                    continue

                # Compute distance from culprit to until_sha; keep bounded window (2..80 commits)
                try:
                    dist_str = git(repo_dir, "rev-list", "--count", f"{culprit_sha}..{until_sha}").strip()
                    dist = int(dist_str)
                except (subprocess.CalledProcessError, ValueError):
                    continue
                if dist < 2 or dist > 80:
                    continue

                # Window start: 10 commits before culprit_sha (or culprit_sha^ if shallow)
                try:
                    since_sha = git(repo_dir, "rev-parse", f"{culprit_sha}~10").strip()
                except subprocess.CalledProcessError:
                    try:
                        since_sha = git(repo_dir, "rev-parse", f"{culprit_sha}^").strip()
                    except subprocess.CalledProcessError:
                        continue

                # Verify culprit via deterministic bisect over since_sha..until_sha
                bisected = verify_bisect_culprit(repo_dir, fpath, old_text, since_sha, until_sha)
                if bisected != culprit_sha:
                    continue

                window_commits = int(git(repo_dir, "rev-list", "--count", f"{since_sha}..{until_sha}").strip())
                if window_commits < 5:
                    continue

                seen_culprits.add((culprit_sha, sym))
                found_case = {
                    "case_id": f"{name}-suspect-{len(cases)+1:03d}",
                    "repo": name,
                    "repo_slug": repo_meta["repo"],
                    "language": language,
                    "fix_commit": fix_sha,
                    "fix_subject": subject[:140],
                    "until_commit": until_sha,
                    "since_commit": since_sha,
                    "culprit_commit": culprit_sha,
                    "bisect_verified": True,
                    "window_commits": window_commits,
                    "culprit_age_commits": dist,
                    "symptom_symbol": sym,
                    "symptom_file": fpath,
                    "symptom_line": sym_line,
                    "buggy_line": old_lno,
                }
                break
            if found_case:
                break

        if found_case:
            cases.append(found_case)

    return cases


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--corpus", type=Path, required=True)
    parser.add_argument("--repos-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--blast-per-repo", type=int, default=35)
    parser.add_argument("--suspects-per-repo", type=int, default=18)
    args = parser.parse_args()

    corpus = json.loads(args.corpus.read_text())
    for repo_meta in corpus["repositories"]:
        slug_lower = repo_meta["repo"].lower()
        name_lower = repo_meta["name"].lower()
        if any(ex in slug_lower or ex == name_lower for ex in EXCLUDED_OWNER_REPOS):
            raise SystemExit(f"owner repository forbidden in accuracy corpus: {repo_meta['repo']}")

    all_blast: list[dict] = []
    all_suspects: list[dict] = []
    for repo_meta in corpus["repositories"]:
        repo_dir = args.repos_dir / repo_meta["name"]
        if not repo_dir.is_dir():
            raise SystemExit(f"missing local clone: {repo_dir}")
        head = git(repo_dir, "rev-parse", "HEAD").strip()
        if head != repo_meta["pinned_commit"]:
            git(repo_dir, "checkout", "--detach", "--force", repo_meta["pinned_commit"])
        print(f"[{repo_meta['name']}] extracting blast cases...", file=sys.stderr)
        b_cases = extract_blast_cases(repo_dir, repo_meta, args.blast_per_repo)
        print(f"[{repo_meta['name']}] found {len(b_cases)} blast cases", file=sys.stderr)
        all_blast.extend(b_cases)

        print(f"[{repo_meta['name']}] extracting bisect-verified suspects cases...", file=sys.stderr)
        s_cases = extract_suspects_cases(repo_dir, repo_meta, args.suspects_per_repo)
        print(f"[{repo_meta['name']}] found {len(s_cases)} suspects cases", file=sys.stderr)
        all_suspects.extend(s_cases)

    args.out_dir.mkdir(parents=True, exist_ok=True)
    (args.out_dir / "blast_cases.json").write_text(json.dumps(all_blast, indent=2) + "\n")
    (args.out_dir / "suspects_cases.json").write_text(json.dumps(all_suspects, indent=2) + "\n")
    print(f"Total: {len(all_blast)} blast cases, {len(all_suspects)} suspects cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
