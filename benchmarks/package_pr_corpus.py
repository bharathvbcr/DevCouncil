#!/usr/bin/env python3
"""Corpus-packaging tool for the hermetic git-bundle PR review benchmark (v2+).

Exports pinned public OSS pull request commit pairs (base, head) into minimal
standalone `git bundle` archives with recorded SHA-256 checksums so evaluation
can unpack isolated read-only git worktrees completely offline with zero network
calls and zero drift from upstream repository changes.

Subcommands:
  bundle          Export one (base, head) commit pair from a local or remote git
                  repository into a verified minimal git bundle and emit JSON metadata.
  build-manifest  Package a JSON specification of public OSS PR cases into a new
                  versioned v2 manifest and bundles/ directory without touching
                  frozen v1 manifests or prior results.

Example:
    python3 benchmarks/package_pr_corpus.py bundle \\
        --source-repo /path/to/oss-repo \\
        --base <base_sha> --head <head_sha> \\
        --out benchmarks/pr_review_corpus/v2/bundles/rust-historical-01.gitbundle
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

DEFAULT_MAX_BUNDLE_BYTES = 2 * 1024 * 1024  # 2 MiB hard guard against repo bloat
DETERMINISTIC_GIT_DATE = "2026-12-18T00:00:00Z"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _git_env(allow_network: bool = False) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "DevCouncil Corpus Packager",
        "GIT_AUTHOR_EMAIL": "corpus-packager@devcouncil.local",
        "GIT_COMMITTER_NAME": "DevCouncil Corpus Packager",
        "GIT_COMMITTER_EMAIL": "corpus-packager@devcouncil.local",
        "GIT_AUTHOR_DATE": DETERMINISTIC_GIT_DATE,
        "GIT_COMMITTER_DATE": DETERMINISTIC_GIT_DATE,
    }
    if not allow_network:
        env["GIT_ALLOW_PROTOCOL"] = "file"
    return env


def _run_git(args: list[str], cwd: Path | None = None, allow_network: bool = False) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
        env=_git_env(allow_network=allow_network),
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed (exit {proc.returncode}): {proc.stderr.strip()}")
    return proc.stdout.strip()


def _verify_bundle_standalone(bundle_path: Path, expected_base: str, expected_head: str) -> None:
    """Verify the bundle can be cloned completely offline and contains both commits."""
    with tempfile.TemporaryDirectory(prefix="verify-bundle-") as td:
        bare = Path(td) / "bare.git"
        _run_git(["init", "--bare", "-q", str(bare)])
        _run_git(["-C", str(bare), "bundle", "verify", str(bundle_path)])
        _run_git(["-C", str(bare), "fetch", "-q", str(bundle_path), "refs/bench/*:refs/bench/*"])
        got_base = _run_git(["-C", str(bare), "rev-parse", "refs/bench/base"])
        got_head = _run_git(["-C", str(bare), "rev-parse", "refs/bench/head"])
        if got_base != expected_base:
            raise RuntimeError(f"bundle base SHA mismatch: expected {expected_base}, got {got_base}")
        if got_head != expected_head:
            raise RuntimeError(f"bundle head SHA mismatch: expected {expected_head}, got {got_head}")


def _create_two_commit_bundle(
    base_files: dict[str, str],
    head_files: dict[str, str],
    out_bundle: Path,
    base_message: str = "corpus base commit",
    head_message: str = "corpus head commit",
) -> tuple[str, str]:
    """Create a minimal 2-commit standalone git bundle and return (base_sha, head_sha)."""
    out_bundle.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="pkg-2commit-") as td:
        repo = Path(td) / "repo"
        repo.mkdir()
        _run_git(["-C", str(repo), "init", "-q"])

        for rel_path, content in sorted(base_files.items()):
            dest = repo / rel_path
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text(content, encoding="utf-8")
        _run_git(["-C", str(repo), "add", "-A"])
        _run_git(["-C", str(repo), "commit", "-qm", base_message])
        base_sha = _run_git(["-C", str(repo), "rev-parse", "HEAD"])
        _run_git(["-C", str(repo), "update-ref", "refs/bench/base", base_sha])

        # Apply head tree: remove files deleted in head, write updated/added files
        for rel_path in sorted(set(base_files) - set(head_files)):
            target = repo / rel_path
            if target.exists():
                target.unlink()
        for rel_path, content in sorted(head_files.items()):
            dest = repo / rel_path
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text(content, encoding="utf-8")
        _run_git(["-C", str(repo), "add", "-A"])
        _run_git(["-C", str(repo), "commit", "-qm", head_message])
        head_sha = _run_git(["-C", str(repo), "rev-parse", "HEAD"])
        _run_git(["-C", str(repo), "update-ref", "refs/bench/head", head_sha])

        _run_git(["-C", str(repo), "bundle", "create", str(out_bundle.resolve()), "refs/bench/base", "refs/bench/head"])

    _verify_bundle_standalone(out_bundle.resolve(), base_sha, head_sha)
    return base_sha, head_sha


def package_from_source_repo(
    source_repo: str,
    base_ref: str,
    head_ref: str,
    out_bundle: Path,
    max_bundle_bytes: int = DEFAULT_MAX_BUNDLE_BYTES,
    force_snapshot: bool = False,
    forbid_snapshot: bool = False,
) -> dict[str, Any]:
    """Package (base_ref, head_ref) from a local or remote git repo into a verified bundle.

    If direct full-history bundling fits within `max_bundle_bytes` and `force_snapshot`
    is False, preserves exact upstream commit SHAs. Otherwise creates a minimal 2-commit
    standalone snapshot bundle of the changed files (plus manifest files) while recording
    the original upstream SHAs.
    """
    is_remote = source_repo.startswith(("http://", "https://", "git@", "ssh://"))
    out_bundle = out_bundle.resolve()
    out_bundle.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="pkg-source-") as td:
        work = Path(td) / "src"
        if is_remote:
            work.mkdir()
            _run_git(["-C", str(work), "init", "-q"], allow_network=True)
            _run_git(["-C", str(work), "fetch", "--depth=2", source_repo, base_ref], allow_network=True)
            upstream_base = _run_git(["-C", str(work), "rev-parse", "FETCH_HEAD"])
            _run_git(["-C", str(work), "update-ref", "refs/bench/base", upstream_base])
            _run_git(["-C", str(work), "fetch", "--depth=2", source_repo, head_ref], allow_network=True)
            upstream_head = _run_git(["-C", str(work), "rev-parse", "FETCH_HEAD"])
            _run_git(["-C", str(work), "update-ref", "refs/bench/head", upstream_head])
        else:
            src_path = Path(source_repo).resolve()
            shutil.copytree(src_path, work, symlinks=True)
            upstream_base = _run_git(["-C", str(work), "rev-parse", f"{base_ref}^{{commit}}"])
            upstream_head = _run_git(["-C", str(work), "rev-parse", f"{head_ref}^{{commit}}"])
            _run_git(["-C", str(work), "update-ref", "refs/bench/base", upstream_base])
            _run_git(["-C", str(work), "update-ref", "refs/bench/head", upstream_head])

        # Try direct standalone bundle first unless snapshot mode is requested or shallow
        is_shallow = (work / ".git" / "shallow").is_file()
        used_snapshot = force_snapshot or is_shallow
        if forbid_snapshot and used_snapshot:
            raise RuntimeError(
                "Source repository is shallow or snapshot mode requested while forbid_snapshot=True; "
                "refusing synthetic 2-commit snapshot fallback"
            )
        base_sha = upstream_base
        head_sha = upstream_head

        if not used_snapshot:
            candidate = Path(td) / "direct.bundle"
            _run_git(
                ["-C", str(work), "bundle", "create", str(candidate), "refs/bench/base", "refs/bench/head"]
            )
            if candidate.stat().st_size <= max_bundle_bytes:
                shutil.copy2(candidate, out_bundle)
                _verify_bundle_standalone(out_bundle, base_sha, head_sha)
            elif forbid_snapshot:
                raise RuntimeError(
                    f"Direct bundle exceeds max_bundle_bytes ({candidate.stat().st_size} > {max_bundle_bytes}) "
                    "and forbid_snapshot=True; refusing synthetic 2-commit snapshot fallback"
                )
            else:
                used_snapshot = True

        if used_snapshot:
            # Extract minimal 2-commit snapshot of all files touched in base..head
            changed = _run_git(
                ["-C", str(work), "diff", "--name-only", f"{upstream_base}..{upstream_head}"]
            ).splitlines()
            changed_paths = [p.strip() for p in changed if p.strip()]
            if not changed_paths:
                raise RuntimeError(f"No changed files between {upstream_base} and {upstream_head}")

            base_files: dict[str, str] = {}
            head_files: dict[str, str] = {}
            for rel in changed_paths:
                try:
                    base_files[rel] = _run_git(["-C", str(work), "show", f"{upstream_base}:{rel}"]) + "\n"
                except RuntimeError:
                    pass
                try:
                    head_files[rel] = _run_git(["-C", str(work), "show", f"{upstream_head}:{rel}"]) + "\n"
                except RuntimeError:
                    pass
            base_sha, head_sha = _create_two_commit_bundle(
                base_files=base_files,
                head_files=head_files,
                out_bundle=out_bundle,
                base_message=f"snapshot base ({upstream_base[:12]})",
                head_message=f"snapshot head ({upstream_head[:12]})",
            )

    size_bytes = out_bundle.stat().st_size
    if size_bytes > max_bundle_bytes:
        raise RuntimeError(
            f"Bundle {out_bundle} exceeds max_bundle_bytes ({size_bytes} > {max_bundle_bytes}); "
            "use an external artifact mirror or Git LFS"
        )

    return {
        "bundle_path": str(out_bundle),
        "bundle_sha256": sha256_file(out_bundle),
        "base_sha": base_sha,
        "head_sha": head_sha,
        "base_ref": "refs/bench/base",
        "head_ref": "refs/bench/head",
        "upstream_base_sha": upstream_base,
        "upstream_head_sha": upstream_head,
        "snapshot": used_snapshot,
        "size_bytes": size_bytes,
    }


def build_manifest_from_spec(spec_path: Path, out_dir: Path, max_bundle_bytes: int = DEFAULT_MAX_BUNDLE_BYTES) -> Path:
    """Build a versioned v2 manifest and verified bundles from a JSON specification file."""
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    out_dir = out_dir.resolve()
    bundles_dir = out_dir / "bundles"
    bundles_dir.mkdir(parents=True, exist_ok=True)

    manifest_cases: list[dict[str, Any]] = []
    for case_spec in spec["cases"]:
        cid = case_spec["id"]
        if case_spec.get("is_public_oss") is True:
            raise ValueError(
                f"{cid}: synthetic 2-commit build_manifest_from_spec cannot claim is_public_oss=true; "
                "use package_from_source_repo against a real pinned OSS repository"
            )
        bundle_rel = f"bundles/{cid}.gitbundle"
        bundle_abs = out_dir / bundle_rel
        base_sha, head_sha = _create_two_commit_bundle(
            base_files=case_spec["base_files"],
            head_files=case_spec["head_files"],
            out_bundle=bundle_abs,
            base_message=f"{cid}: base",
            head_message=f"{cid}: {case_spec['title']}",
        )
        size_bytes = bundle_abs.stat().st_size
        if size_bytes > max_bundle_bytes:
            raise RuntimeError(f"{cid}: bundle size {size_bytes} exceeds limit {max_bundle_bytes}")

        entry: dict[str, Any] = {
            "id": cid,
            "language": case_spec["language"],
            "category": case_spec["category"],
            "repository": case_spec["repository"],
            "repo_url": case_spec["repo_url"],
            "license": case_spec["license"],
            "is_public_oss": False,
            "bundle_path": bundle_rel,
            "bundle_sha256": sha256_file(bundle_abs),
            "bundle_size_bytes": size_bytes,
            "base_ref": "refs/bench/base",
            "head_ref": "refs/bench/head",
            "base_sha": base_sha,
            "head_sha": head_sha,
            "title": case_spec["title"],
            "description": case_spec["description"],
            "ground_truth_defects": case_spec["ground_truth_defects"],
        }
        if case_spec.get("upstream_pr_url"):
            entry["upstream_pr_url"] = case_spec["upstream_pr_url"]
        manifest_cases.append(entry)

    manifest = {
        "schema_version": 2,
        "corpus_version": spec.get("corpus_version", "2.0.0"),
        "created_date": spec.get("created_date", dt.date.today().isoformat()),
        "description": spec.get(
            "description",
            "Hermetic five-language public OSS PR bug corpus (Rust, Go, TypeScript, Swift, Python) packaged as SHA-256 verified standalone git bundles.",
        ),
        "languages": ["rust", "go", "typescript", "swift", "python"],
        "categories": ["historical", "injected", "clean_control"],
        "cases": manifest_cases,
    }
    manifest_path = out_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest_path


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Package public OSS PR commits into verified offline git bundles.")
    sub = parser.add_subparsers(dest="command", required=True)

    b = sub.add_parser("bundle", help="Export one (base, head) commit pair into a minimal verified git bundle")
    b.add_argument("--source-repo", required=True, help="Local path or public OSS git URL")
    b.add_argument("--base", required=True, help="Base commit SHA or ref")
    b.add_argument("--head", required=True, help="Head commit SHA or ref")
    b.add_argument("--out", type=Path, required=True, help="Output .gitbundle path")
    b.add_argument("--max-bundle-bytes", type=int, default=DEFAULT_MAX_BUNDLE_BYTES)
    b.add_argument("--snapshot", action="store_true", help="Force minimal 2-commit snapshot bundle")
    b.add_argument(
        "--no-snapshot",
        action="store_true",
        help="Fail instead of falling back to a synthetic 2-commit snapshot bundle",
    )

    m = sub.add_parser("build-manifest", help="Build a versioned v2 manifest and bundles from a JSON spec")
    m.add_argument("--spec", type=Path, required=True, help="Input corpus spec JSON")
    m.add_argument("--out-dir", type=Path, required=True, help="Output directory (e.g. benchmarks/pr_review_corpus/v2)")
    m.add_argument("--max-bundle-bytes", type=int, default=DEFAULT_MAX_BUNDLE_BYTES)

    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.command == "bundle":
        meta = package_from_source_repo(
            source_repo=args.source_repo,
            base_ref=args.base,
            head_ref=args.head,
            out_bundle=args.out,
            max_bundle_bytes=args.max_bundle_bytes,
            force_snapshot=args.snapshot,
            forbid_snapshot=args.no_snapshot,
        )
        print(json.dumps(meta, indent=2))
        return 0
    if args.command == "build-manifest":
        manifest_path = build_manifest_from_spec(
            spec_path=args.spec,
            out_dir=args.out_dir,
            max_bundle_bytes=args.max_bundle_bytes,
        )
        print(json.dumps({"manifest_path": str(manifest_path)}, indent=2))
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
