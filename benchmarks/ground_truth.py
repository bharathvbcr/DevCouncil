"""Seeded caller/definition ground truth that no tool under test computed.

`generate(root, seed)` writes one small package per language under
`root/gt_<language>/` and returns the truth it planted: every definition, and
for every leaf function the exact set of functions that call it across files.
The answers come from the generator's own plan, so a tool's callers answer can
be scored against something other than another tool's output.

Names are unique per language and per module, so the truth does not depend on
how a tool disambiguates namesakes; it measures whether a cross-file call is
found at all (recall) and whether anything else is reported (precision).
"""
from __future__ import annotations

import json
from pathlib import Path
import random
import re
import subprocess

LANGUAGES = ("python", "go", "rust", "typescript")
MODULES = 6
CALLERS_PER_MODULE = 2
PACK_SCHEMA_VERSION = 1

_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
_REPO_RE = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")


class PackValidationError(ValueError):
    """Raised when a public-repo ground-truth pack fails schema or commit checks."""


def _plan(seed: int) -> dict[str, list[dict]]:
    """Per language, per module: which leaf each of its callers calls."""
    rng = random.Random(seed)
    plan: dict[str, list[dict]] = {}
    for language in LANGUAGES:
        modules = []
        for index in range(MODULES):
            others = [other for other in range(MODULES) if other != index]
            modules.append({"index": index,
                            "calls": [rng.choice(others) for _ in range(CALLERS_PER_MODULE)]})
        plan[language] = modules
    return plan


def leaf(language: str, index: int) -> str:
    return f"gt_{language}_leaf_{index}"


def caller(language: str, index: int, slot: int) -> str:
    return f"gt_{language}_caller_{index}_{slot}"


def module_path(language: str, index: int) -> str:
    extension = {"python": "py", "go": "go", "rust": "rs", "typescript": "ts"}[language]
    return f"gt_{language}/m{index}.{extension}"


def _source(language: str, index: int, calls: list[int]) -> str:
    own = leaf(language, index)
    targets = sorted(set(calls))
    if language == "python":
        lines = [f"from gt_python.m{t} import {leaf(language, t)}" for t in targets]
        lines += ["", "", f"def {own}():", "    return 1"]
        for slot, target in enumerate(calls):
            lines += ["", "", f"def {caller(language, index, slot)}():",
                      f"    return {leaf(language, target)}()"]
    elif language == "go":
        # One package across files: a cross-file call needs no import.
        lines = ["package gtgo", "", f"func {own}() int {{ return 1 }}"]
        for slot, target in enumerate(calls):
            lines += ["", f"func {caller(language, index, slot)}() int {{ return {leaf(language, target)}() }}"]
    elif language == "rust":
        lines = [f"use super::m{t}::{leaf(language, t)};" for t in targets]
        lines += ["", f"pub fn {own}() -> i32 {{ 1 }}"]
        for slot, target in enumerate(calls):
            lines += ["", f"pub fn {caller(language, index, slot)}() -> i32 {{ {leaf(language, target)}() }}"]
    else:
        lines = [f'import {{ {leaf(language, t)} }} from "./m{t}";' for t in targets]
        lines += ["", f"export function {own}(): number {{ return 1; }}"]
        for slot, target in enumerate(calls):
            lines += ["", f"export function {caller(language, index, slot)}(): number {{ return {leaf(language, target)}(); }}"]
    return "\n".join(lines) + "\n"


def _namesake_files(language: str) -> dict[str, str]:
    """Two distinct modules defining the same bare symbol name, plus disambiguated
    direct callers, a 2-hop transitive caller, and a test file."""
    sym = f"gt_{language}_shared"
    if language == "python":
        return {
            "gt_python/ns_a.py": f"def {sym}():\n    return 10\n",
            "gt_python/ns_b.py": f"def {sym}():\n    return 20\n",
            "gt_python/ns_a_caller.py": (
                f"from gt_python.ns_a import {sym}\n\n\n"
                f"def gt_python_ns_a_direct():\n    return {sym}()\n"
            ),
            "gt_python/ns_b_caller.py": (
                f"from gt_python.ns_b import {sym}\n\n\n"
                f"def gt_python_ns_b_direct():\n    return {sym}()\n"
            ),
            "gt_python/ns_a_outer.py": (
                "from gt_python.ns_a_caller import gt_python_ns_a_direct\n\n\n"
                "def gt_python_ns_a_transitive():\n    return gt_python_ns_a_direct()\n"
            ),
            "gt_python/test_ns_a.py": (
                "from gt_python.ns_a_outer import gt_python_ns_a_transitive\n\n\n"
                "def test_gt_python_ns_a():\n    assert gt_python_ns_a_transitive() == 10\n"
            ),
        }
    if language == "go":
        return {
            "gt_go/nsa/ns.go": f"package nsa\n\nfunc {sym}() int {{ return 10 }}\n",
            "gt_go/nsb/ns.go": f"package nsb\n\nfunc {sym}() int {{ return 20 }}\n",
            "gt_go/nsa_caller/caller.go": (
                "package nsacaller\n\n"
                'import "gt_go/nsa"\n\n'
                f"func GtGoNsADirect() int {{ return nsa.{sym}() }}\n"
            ),
            "gt_go/nsb_caller/caller.go": (
                "package nsbcaller\n\n"
                'import "gt_go/nsb"\n\n'
                f"func GtGoNsBDirect() int {{ return nsb.{sym}() }}\n"
            ),
            "gt_go/nsa_outer/outer.go": (
                "package nsaouter\n\n"
                'import "gt_go/nsa_caller"\n\n'
                "func GtGoNsATransitive() int { return nsacaller.GtGoNsADirect() }\n"
            ),
            "gt_go/nsa_outer/outer_test.go": (
                "package nsaouter\n\n"
                'import "testing"\n\n'
                "func TestGtGoNsA(t *testing.T) { _ = GtGoNsATransitive() }\n"
            ),
        }
    if language == "rust":
        return {
            "gt_rust/ns_a.rs": f"pub fn {sym}() -> i32 {{ 10 }}\n",
            "gt_rust/ns_b.rs": f"pub fn {sym}() -> i32 {{ 20 }}\n",
            "gt_rust/ns_a_caller.rs": (
                f"use super::ns_a::{sym};\n\n"
                f"pub fn gt_rust_ns_a_direct() -> i32 {{ {sym}() }}\n"
            ),
            "gt_rust/ns_b_caller.rs": (
                f"use super::ns_b::{sym};\n\n"
                f"pub fn gt_rust_ns_b_direct() -> i32 {{ {sym}() }}\n"
            ),
            "gt_rust/ns_a_outer.rs": (
                "use super::ns_a_caller::gt_rust_ns_a_direct;\n\n"
                "pub fn gt_rust_ns_a_transitive() -> i32 { gt_rust_ns_a_direct() }\n"
            ),
            "gt_rust/tests_ns_a.rs": (
                "use super::ns_a_outer::gt_rust_ns_a_transitive;\n\n"
                "#[test]\nfn test_gt_rust_ns_a() { assert_eq!(gt_rust_ns_a_transitive(), 10); }\n"
            ),
        }
    return {
        "gt_typescript/ns_a.ts": f"export function {sym}(): number {{ return 10; }}\n",
        "gt_typescript/ns_b.ts": f"export function {sym}(): number {{ return 20; }}\n",
        "gt_typescript/ns_a_caller.ts": (
            f'import {{ {sym} }} from "./ns_a";\n\n'
            f"export function gt_typescript_ns_a_direct(): number {{ return {sym}(); }}\n"
        ),
        "gt_typescript/ns_b_caller.ts": (
            f'import {{ {sym} }} from "./ns_b";\n\n'
            f"export function gt_typescript_ns_b_direct(): number {{ return {sym}(); }}\n"
        ),
        "gt_typescript/ns_a_outer.ts": (
            'import { gt_typescript_ns_a_direct } from "./ns_a_caller";\n\n'
            "export function gt_typescript_ns_a_transitive(): number { return gt_typescript_ns_a_direct(); }\n"
        ),
        "gt_typescript/ns_a.test.ts": (
            'import { gt_typescript_ns_a_transitive } from "./ns_a_outer";\n\n'
            "export function test_gt_typescript_ns_a(): number { return gt_typescript_ns_a_transitive(); }\n"
        ),
    }


def namesake_sources() -> dict[str, str]:
    """Deterministic namesake-collision, transitive-impact, and test fixture files."""
    files: dict[str, str] = {}
    for language in LANGUAGES:
        files.update(_namesake_files(language))
    return files


def namesake_truth() -> dict:
    """Expected references (disambiguated), transitive impact, and affected tests
    for `namesake_sources()`."""
    specs = {
        "python": (
            "gt_python/ns_a.py", "gt_python/ns_b.py",
            "gt_python/ns_a_caller.py", "gt_python_ns_a_direct",
            "gt_python/ns_b_caller.py", "gt_python_ns_b_direct",
            "gt_python/ns_a_outer.py", "gt_python_ns_a_transitive",
            "gt_python/test_ns_a.py", "test_gt_python_ns_a",
        ),
        "go": (
            "gt_go/nsa/ns.go", "gt_go/nsb/ns.go",
            "gt_go/nsa_caller/caller.go", "GtGoNsADirect",
            "gt_go/nsb_caller/caller.go", "GtGoNsBDirect",
            "gt_go/nsa_outer/outer.go", "GtGoNsATransitive",
            "gt_go/nsa_outer/outer_test.go", "TestGtGoNsA",
        ),
        "rust": (
            "gt_rust/ns_a.rs", "gt_rust/ns_b.rs",
            "gt_rust/ns_a_caller.rs", "gt_rust_ns_a_direct",
            "gt_rust/ns_b_caller.rs", "gt_rust_ns_b_direct",
            "gt_rust/ns_a_outer.rs", "gt_rust_ns_a_transitive",
            "gt_rust/tests_ns_a.rs", "test_gt_rust_ns_a",
        ),
        "typescript": (
            "gt_typescript/ns_a.ts", "gt_typescript/ns_b.ts",
            "gt_typescript/ns_a_caller.ts", "gt_typescript_ns_a_direct",
            "gt_typescript/ns_b_caller.ts", "gt_typescript_ns_b_direct",
            "gt_typescript/ns_a_outer.ts", "gt_typescript_ns_a_transitive",
            "gt_typescript/ns_a.test.ts", "test_gt_typescript_ns_a",
        ),
    }
    references, transitive_impact, affected_tests = [], [], []
    for language in LANGUAGES:
        sym = f"gt_{language}_shared"
        (ns_a, ns_b, a_caller_f, a_caller_s, b_caller_f, b_caller_s,
         a_outer_f, a_outer_s, test_f, test_s) = specs[language]
        references.append({
            "id": f"synthetic-{language}-ns-a",
            "symbol": sym,
            "qualified_symbol": f"{ns_a}::{sym}",
            "target_file": ns_a,
            "namesake_files": [ns_b],
            "expected": [[a_caller_f, a_caller_s]],
        })
        references.append({
            "id": f"synthetic-{language}-ns-b",
            "symbol": sym,
            "qualified_symbol": f"{ns_b}::{sym}",
            "target_file": ns_b,
            "namesake_files": [ns_a],
            "expected": [[b_caller_f, b_caller_s]],
        })
        transitive_impact.append({
            "id": f"synthetic-{language}-impact-ns-a",
            "target": f"{ns_a}::{sym}",
            "depth": 3,
            "expected": sorted([[a_caller_f, a_caller_s], [a_outer_f, a_outer_s], [test_f, test_s]]),
        })
        affected_tests.append({
            "id": f"synthetic-{language}-affected-ns-a",
            "targets": [f"{ns_a}::{sym}"],
            "depth": 3,
            "expected": [test_f],
        })
    return {
        "references": references,
        "transitive_impact": transitive_impact,
        "affected_tests": affected_tests,
    }


def sources(seed: int, *, include_namesakes: bool = False) -> dict[str, str]:
    """Relative path -> file content, deterministic for a seed."""
    files: dict[str, str] = {}
    for language, modules in _plan(seed).items():
        for module in modules:
            files[module_path(language, module["index"])] = _source(language, module["index"], module["calls"])
        if language == "rust":
            mod_lines = [f"pub mod m{i};\n" for i in range(MODULES)]
            if include_namesakes:
                mod_lines += [
                    "pub mod ns_a;\n",
                    "pub mod ns_b;\n",
                    "pub mod ns_a_caller;\n",
                    "pub mod ns_b_caller;\n",
                    "pub mod ns_a_outer;\n",
                    "#[cfg(test)]\nmod tests_ns_a;\n",
                ]
            files["gt_rust/mod.rs"] = "".join(mod_lines)
        if language == "python":
            files["gt_python/__init__.py"] = ""
    if include_namesakes:
        files.update(namesake_sources())
    return files


def truth(seed: int, *, include_namesakes: bool = False) -> dict:
    """Definitions and, per leaf, the exact (file, caller) set that calls it."""
    definitions: list[list[str]] = []
    callers: dict[str, list[list[str]]] = {}
    for language, modules in _plan(seed).items():
        for module in modules:
            path = module_path(language, module["index"])
            definitions.append([path, leaf(language, module["index"])])
            callers.setdefault(leaf(language, module["index"]), [])
            for slot in range(len(module["calls"])):
                definitions.append([path, caller(language, module["index"], slot)])
        for module in modules:
            path = module_path(language, module["index"])
            for slot, target in enumerate(module["calls"]):
                callers[leaf(language, target)].append([path, caller(language, module["index"], slot)])
    for rows in callers.values():
        rows.sort()
    result = {"seed": seed, "languages": list(LANGUAGES), "modules_per_language": MODULES,
              "definitions": sorted(definitions), "callers": dict(sorted(callers.items()))}
    if include_namesakes:
        result.update(namesake_truth())
    return result


def generate(root: Path, seed: int, truth_path: Path | None = None, *,
             include_namesakes: bool = False) -> dict:
    """Write the fixture tree under `root`, and the truth to `truth_path`.

    The truth file is kept out of the indexed tree when a path is given, so no
    tool under test can read its own answers from the corpus."""
    for relative, content in sources(seed, include_namesakes=include_namesakes).items():
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)
    planted = truth(seed, include_namesakes=include_namesakes)
    if truth_path is not None:
        truth_path.write_text(json.dumps(planted, indent=2) + "\n")
    return planted


def score(expected: set[tuple[str, str]], returned: set[tuple[str, str]]) -> dict:
    """Precision and recall of one callers answer. An empty truth set has no
    recall to measure, and an empty answer has no precision to measure: both
    are reported as None rather than as 0 or 1."""
    hits = expected & returned
    return {"expected": len(expected), "returned": len(returned), "true_positives": len(hits),
            "precision": len(hits) / len(returned) if returned else None,
            "recall": len(hits) / len(expected) if expected else None,
            "missed": sorted(expected - returned), "extra": sorted(returned - expected)}


def score_paths(expected: set[str], returned: set[str]) -> dict:
    """Precision and recall for path sets (such as affected tests). Empty truth
    or empty answer sets report None rather than 0 or 1."""
    hits = expected & returned
    return {"expected": len(expected), "returned": len(returned), "true_positives": len(hits),
            "precision": len(hits) / len(returned) if returned else None,
            "recall": len(hits) / len(expected) if expected else None,
            "missed": sorted(expected - returned), "extra": sorted(returned - expected)}


def aggregate_scores(case_scores: list[dict]) -> dict:
    """Micro-averaged precision and recall across verified cases."""
    totals = {"expected": 0, "returned": 0, "true_positives": 0}
    for row in case_scores:
        for key in totals:
            totals[key] += row[key]
    return {
        **totals,
        "precision": totals["true_positives"] / totals["returned"] if totals["returned"] else None,
        "recall": totals["true_positives"] / totals["expected"] if totals["expected"] else None,
    }


def _validate_pairs(rows: object, context: str) -> list[list[str]]:
    if not isinstance(rows, list):
        raise PackValidationError(f"{context}: expected must be a list of [file, symbol] pairs")
    validated: list[list[str]] = []
    for index, pair in enumerate(rows):
        if (not isinstance(pair, list) or len(pair) != 2
                or not all(isinstance(part, str) and part.strip() for part in pair)):
            raise PackValidationError(f"{context}[{index}]: must be a [file, symbol] pair of non-empty strings")
        validated.append([pair[0], pair[1]])
    return sorted(validated)


def _validate_paths(rows: object, context: str) -> list[str]:
    if not isinstance(rows, list):
        raise PackValidationError(f"{context}: expected must be a list of file paths")
    validated: list[str] = []
    for index, item in enumerate(rows):
        if not isinstance(item, str) or not item.strip():
            raise PackValidationError(f"{context}[{index}]: must be a non-empty file path string")
        validated.append(item)
    return sorted(validated)


def validate_pack(data: object) -> dict:
    """Validate a versioned public-repo ground-truth pack dictionary."""
    if not isinstance(data, dict):
        raise PackValidationError("ground-truth pack must be a JSON object")
    version = data.get("schema_version")
    if type(version) is not int or version != PACK_SCHEMA_VERSION:
        raise PackValidationError(f"unsupported pack schema_version {version!r}; expected {PACK_SCHEMA_VERSION}")
    repository = data.get("repository")
    if not isinstance(repository, str) or not _REPO_RE.fullmatch(repository):
        raise PackValidationError(f"invalid pack repository name: {repository!r}")
    commit_sha = data.get("commit_sha")
    if not isinstance(commit_sha, str) or not _SHA_RE.fullmatch(commit_sha):
        raise PackValidationError(f"invalid pack commit_sha {commit_sha!r}; expected 40-char lowercase hex SHA")

    references_raw = data.get("references")
    if not isinstance(references_raw, list):
        raise PackValidationError("pack 'references' must be a list")
    references = []
    for index, entry in enumerate(references_raw):
        ctx = f"references[{index}]"
        if not isinstance(entry, dict):
            raise PackValidationError(f"{ctx} must be an object")
        symbol = entry.get("symbol")
        target_file = entry.get("target_file")
        if not isinstance(symbol, str) or not symbol.strip():
            raise PackValidationError(f"{ctx}.symbol must be a non-empty string")
        if not isinstance(target_file, str) or not target_file.strip():
            raise PackValidationError(f"{ctx}.target_file must be a non-empty string")
        qualified = entry.get("qualified_symbol", f"{target_file}::{symbol}")
        if not isinstance(qualified, str) or not qualified.strip():
            raise PackValidationError(f"{ctx}.qualified_symbol must be a non-empty string")
        namesakes = entry.get("namesake_files", [])
        if not isinstance(namesakes, list) or not all(isinstance(p, str) and p.strip() for p in namesakes):
            raise PackValidationError(f"{ctx}.namesake_files must be a list of non-empty strings")
        case_id = entry.get("id", f"ref-{index}")
        if not isinstance(case_id, str) or not case_id.strip():
            raise PackValidationError(f"{ctx}.id must be a non-empty string")
        references.append({
            "id": case_id,
            "symbol": symbol,
            "qualified_symbol": qualified,
            "target_file": target_file,
            "namesake_files": list(namesakes),
            "expected": _validate_pairs(entry.get("expected"), f"{ctx}.expected"),
        })

    impact_raw = data.get("transitive_impact")
    if not isinstance(impact_raw, list):
        raise PackValidationError("pack 'transitive_impact' must be a list")
    transitive_impact = []
    for index, entry in enumerate(impact_raw):
        ctx = f"transitive_impact[{index}]"
        if not isinstance(entry, dict):
            raise PackValidationError(f"{ctx} must be an object")
        target = entry.get("target")
        depth = entry.get("depth")
        if not isinstance(target, str) or not target.strip():
            raise PackValidationError(f"{ctx}.target must be a non-empty string")
        if type(depth) is not int or depth < 1:
            raise PackValidationError(f"{ctx}.depth must be an integer >= 1")
        case_id = entry.get("id", f"impact-{index}")
        if not isinstance(case_id, str) or not case_id.strip():
            raise PackValidationError(f"{ctx}.id must be a non-empty string")
        transitive_impact.append({
            "id": case_id,
            "target": target,
            "depth": depth,
            "expected": _validate_pairs(entry.get("expected"), f"{ctx}.expected"),
        })

    tests_raw = data.get("affected_tests")
    if not isinstance(tests_raw, list):
        raise PackValidationError("pack 'affected_tests' must be a list")
    affected_tests = []
    for index, entry in enumerate(tests_raw):
        ctx = f"affected_tests[{index}]"
        if not isinstance(entry, dict):
            raise PackValidationError(f"{ctx} must be an object")
        targets = entry.get("targets")
        if (not isinstance(targets, list) or not targets
                or not all(isinstance(t, str) and t.strip() for t in targets)):
            raise PackValidationError(f"{ctx}.targets must be a non-empty list of strings")
        depth = entry.get("depth", 3)
        if type(depth) is not int or depth < 1:
            raise PackValidationError(f"{ctx}.depth must be an integer >= 1")
        case_id = entry.get("id", f"affected-{index}")
        if not isinstance(case_id, str) or not case_id.strip():
            raise PackValidationError(f"{ctx}.id must be a non-empty string")
        affected_tests.append({
            "id": case_id,
            "targets": list(targets),
            "depth": depth,
            "expected": _validate_paths(entry.get("expected"), f"{ctx}.expected"),
        })

    return {
        "schema_version": version,
        "repository": repository,
        "commit_sha": commit_sha,
        "description": data.get("description", ""),
        "references": references,
        "transitive_impact": transitive_impact,
        "affected_tests": affected_tests,
    }


def verify_pack_checkout(pack: dict, repo_root: Path) -> str:
    """Verify that `repo_root` is checked out at `pack['commit_sha']`."""
    try:
        actual = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=repo_root, text=True, stderr=subprocess.PIPE
        ).strip()
    except (OSError, subprocess.CalledProcessError) as exc:
        raise PackValidationError(f"failed to resolve git HEAD in {repo_root}: {exc}") from exc
    if actual != pack["commit_sha"]:
        raise PackValidationError(
            f"commit SHA mismatch for {pack['repository']}: "
            f"pack requires {pack['commit_sha']}, checkout is {actual}"
        )
    return actual


def load_pack(path: Path, *, repo_root: Path | None = None,
              expected_repo: str | None = None, expected_commit: str | None = None) -> dict:
    """Load, validate, and optionally verify a versioned public-repo ground-truth pack."""
    try:
        raw = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as exc:
        raise PackValidationError(f"failed to read ground-truth pack {path}: {exc}") from exc
    pack = validate_pack(raw)
    if expected_repo is not None and pack["repository"] != expected_repo:
        raise PackValidationError(
            f"pack repository mismatch: expected {expected_repo!r}, got {pack['repository']!r}"
        )
    if expected_commit is not None and pack["commit_sha"] != expected_commit:
        raise PackValidationError(
            f"pack commit_sha mismatch: expected {expected_commit}, got {pack['commit_sha']}"
        )
    if repo_root is not None:
        verify_pack_checkout(pack, repo_root)
    return pack
