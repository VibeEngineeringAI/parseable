#!/usr/bin/env python3
"""Enforce Parseable's no-markdown-sprawl guardrail on git diffs."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Set, Tuple

DEFAULT_ALLOWLIST: Set[str] = {
    "AGENTS.md",
    "README.md",
}


def _git(repo: Path, args: Sequence[str], check: bool = False) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", *args],
        cwd=str(repo),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=check,
    )


def _ref_exists(repo: Path, ref: str) -> bool:
    proc = _git(repo, ["rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"])
    return proc.returncode == 0


def resolve_base_ref(
    repo: Path,
    explicit_base: Optional[str],
    require_base: bool = False,
) -> Optional[str]:
    if explicit_base:
        if not _ref_exists(repo, explicit_base):
            raise RuntimeError(f"Specified --base ref {explicit_base!r} cannot be resolved in {repo}")
        return explicit_base

    gh_base = os.environ.get("GITHUB_BASE_REF", "").strip()
    if gh_base:
        candidate = f"origin/{gh_base}"
        if _ref_exists(repo, candidate):
            return candidate
        if _ref_exists(repo, gh_base):
            return gh_base
        raise RuntimeError(
            f"GITHUB_BASE_REF={gh_base!r} could not be resolved as {candidate!r} or {gh_base!r} in {repo}"
        )

    if require_base:
        raise RuntimeError(
            f"--require-base was set but no --base ref or GITHUB_BASE_REF was provided in {repo}"
        )

    if _ref_exists(repo, "origin/main"):
        return "origin/main"

    if _ref_exists(repo, "HEAD"):
        return "HEAD"

    return None


def _normalize_repo_path(path: str) -> str:
    p = path.replace("\\", "/")
    while p.startswith("./"):
        p = p[2:]
    return p


MAX_AGENTS_MD_LINES: int = 80


def _is_markdown_path(path: str) -> bool:
    lower = path.lower()
    return lower.endswith(".md") or lower.endswith(".markdown")


def _parse_name_status_z(raw: bytes) -> List[Tuple[str, str]]:
    """Parse `git diff --name-status -z` output into list of (status_code, effective_path)."""
    tokens = raw.decode("utf-8", errors="replace").split("\0")
    results: List[Tuple[str, str]] = []
    i = 0
    n = len(tokens)
    while i < n:
        status = tokens[i]
        if not status:
            i += 1
            continue
        code = status[0]
        if code in ("R", "C"):
            if i + 2 < n:
                dest_path = _normalize_repo_path(tokens[i + 2])
                results.append((code, dest_path))
                i += 3
                continue
            break
        else:
            if i + 1 < n:
                path = _normalize_repo_path(tokens[i + 1])
                results.append((code, path))
                i += 2
                continue
            break
    return results


def _collect_untracked_files(repo: Path) -> List[str]:
    proc = _git(repo, ["status", "--porcelain", "-z", "--untracked-files=all"])
    if proc.returncode != 0:
        raise RuntimeError(
            f"git status failed: {proc.stderr.decode('utf-8', errors='replace').strip()}"
        )
    tokens = proc.stdout.decode("utf-8", errors="replace").split("\0")
    untracked: List[str] = []
    i = 0
    while i < len(tokens):
        entry = tokens[i]
        if not entry:
            i += 1
            continue
        if entry.startswith("?? "):
            untracked.append(_normalize_repo_path(entry[3:]))
            i += 1
        elif entry[:2].strip() and entry[0] in ("R", "C"):
            # Porcelain -z emits an extra path token for renames/copies
            i += 2
        else:
            i += 1
    return untracked


def _collect_diff_changes(repo: Path, base_ref: Optional[str]) -> List[Tuple[str, str]]:
    if base_ref is None:
        # Unborn HEAD: inspect staged files only (untracked are collected separately)
        proc = _git(repo, ["diff", "--cached", "--name-status", "-z", "--diff-filter=AMCR"])
        if proc.returncode != 0:
            raise RuntimeError(
                f"git diff --cached failed on unborn HEAD: {proc.stderr.decode('utf-8', errors='replace').strip()}"
            )
        return _parse_name_status_z(proc.stdout)

    compare_ref = base_ref
    if base_ref != "HEAD" and _ref_exists(repo, "HEAD"):
        mb = _git(repo, ["merge-base", base_ref, "HEAD"])
        if mb.returncode == 0:
            resolved = mb.stdout.decode("utf-8", errors="replace").strip()
            if resolved:
                compare_ref = resolved

    proc = _git(repo, ["diff", "--name-status", "-z", "--diff-filter=AMCR", compare_ref])
    if proc.returncode != 0:
        raise RuntimeError(
            f"git diff failed against {compare_ref}: {proc.stderr.decode('utf-8', errors='replace').strip()}"
        )
    return _parse_name_status_z(proc.stdout)


def check_repo(
    repo: Path,
    base_ref: Optional[str] = None,
    extra_allow: Optional[Sequence[str]] = None,
    require_base: bool = False,
) -> Tuple[Optional[str], List[Tuple[str, str]]]:
    """Return (resolved_base_ref, list of violating (status, repo_relative_path))."""
    allowlist = set(DEFAULT_ALLOWLIST)
    if extra_allow:
        for p in extra_allow:
            allowlist.add(_normalize_repo_path(p))

    resolved_base = resolve_base_ref(repo, base_ref, require_base=require_base)
    changes = _collect_diff_changes(repo, resolved_base)
    untracked = _collect_untracked_files(repo)

    violations_by_path: Dict[str, str] = {}
    for status, path in changes:
        if _is_markdown_path(path) and path not in allowlist:
            violations_by_path[path] = status
    for path in untracked:
        if _is_markdown_path(path) and path not in allowlist:
            violations_by_path.setdefault(path, "??")

    violations = sorted((status, path) for path, status in violations_by_path.items())
    agents_path = repo / "AGENTS.md"
    if agents_path.is_file():
        line_count = len(agents_path.read_text(encoding="utf-8", errors="replace").splitlines())
        if line_count > MAX_AGENTS_MD_LINES:
            violations.append(
                (
                    "LEN",
                    f"AGENTS.md ({line_count} lines > {MAX_AGENTS_MD_LINES} line budget)",
                )
            )
    return resolved_base, violations


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Check git diff for disallowed Markdown file additions or edits."
    )
    parser.add_argument(
        "--base",
        default=None,
        help="Git base ref to diff against (default: origin/$GITHUB_BASE_REF, origin/main, or HEAD)",
    )
    parser.add_argument(
        "--repo",
        default=".",
        help="Path to git repository root (default: current working directory)",
    )
    parser.add_argument(
        "--allow-path",
        action="append",
        default=[],
        help="Additional repo-relative markdown path to allow (repeatable)",
    )
    parser.add_argument(
        "--require-base",
        action="store_true",
        help="Fail closed (exit 2) if no explicit --base or resolvable GITHUB_BASE_REF is available",
    )
    return parser.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)

    if os.environ.get("ALLOW_DOCS_CHANGE") == "1":
        print("doc_lint: ALLOW_DOCS_CHANGE=1 is set; skipping markdown sprawl check.")
        return 0

    repo = Path(args.repo).resolve()
    try:
        resolved_base, violations = check_repo(
            repo=repo,
            base_ref=args.base,
            extra_allow=args.allow_path,
            require_base=args.require_base,
        )
    except RuntimeError as exc:
        print(f"doc_lint: error: {exc}", file=sys.stderr)
        return 2

    if violations:
        allowed_str = ", ".join(sorted(DEFAULT_ALLOWLIST | {_normalize_repo_path(p) for p in args.allow_path}))
        print(
            f"doc_lint: ERROR: disallowed Markdown file change(s) detected (base={resolved_base or 'unborn'}):",
            file=sys.stderr,
        )
        for status, path in violations:
            print(f"  [{status}] {path}", file=sys.stderr)
        print(
            f"Only [{allowed_str}] may be added or edited (deletions are always allowed). "
            "Set ALLOW_DOCS_CHANGE=1 to override intentionally.",
            file=sys.stderr,
        )
        return 1

    print(f"doc_lint: OK (base={resolved_base or 'unborn'}, 0 disallowed markdown changes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
