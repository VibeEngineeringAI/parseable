#!/usr/bin/env python3
"""Unit tests for scripts/ci/doc_lint.py."""

from __future__ import annotations

import io
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import doc_lint  # noqa: E402


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(repo),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=True,
        text=True,
    )
    return proc.stdout


def _init_repo(repo: Path) -> None:
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Test User")
    (repo / "README.md").write_text("# Repo\n", encoding="utf-8")
    (repo / "docs").mkdir()
    (repo / "docs" / "foo.md").write_text("# Old Doc\n", encoding="utf-8")
    (repo / "docs" / "legacy.md").write_text("# Legacy\n", encoding="utf-8")
    _git(repo, "add", ".")
    _git(repo, "commit", "-m", "initial commit")


def _run_doc_lint(args: list[str], env_overrides: dict[str, str] | None = None) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    env = dict(os.environ)
    env.pop("ALLOW_DOCS_CHANGE", None)
    env.pop("GITHUB_BASE_REF", None)
    if env_overrides:
        env.update(env_overrides)
    with mock.patch.dict(os.environ, env, clear=True):
        with redirect_stdout(out), redirect_stderr(err):
            rc = doc_lint.main(args)
    return rc, out.getvalue(), err.getvalue()


class TestDocLint(unittest.TestCase):
    def test_allowed_agents_and_readme_edits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            _git(repo, "checkout", "-b", "feature")
            (repo / "AGENTS.md").write_text("# Agents\n", encoding="utf-8")
            (repo / "README.md").write_text("# Repo Updated\n", encoding="utf-8")
            _git(repo, "add", "AGENTS.md", "README.md")
            _git(repo, "commit", "-m", "update allowed docs")

            rc, out, err = _run_doc_lint(["--repo", str(repo), "--base", "main"])
            self.assertEqual(rc, 0, msg=err)
            self.assertIn("OK", out)

    def test_blocked_new_committed_markdown_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            _git(repo, "checkout", "-b", "feature")
            (repo / "DESIGN.md").write_text("# New Doc\n", encoding="utf-8")
            _git(repo, "add", "DESIGN.md")
            _git(repo, "commit", "-m", "add design doc")

            rc, _, err = _run_doc_lint(["--repo", str(repo), "--base", "main"])
            self.assertEqual(rc, 1)
            self.assertIn("DESIGN.md", err)

    def test_blocked_modified_docs_foo_md(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            _git(repo, "checkout", "-b", "feature")
            (repo / "docs" / "foo.md").write_text("# Modified\n", encoding="utf-8")

            rc, _, err = _run_doc_lint(["--repo", str(repo), "--base", "main"])
            self.assertEqual(rc, 1)
            self.assertIn("docs/foo.md", err)

    def test_blocked_untracked_markdown_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            (repo / "notes.md").write_text("# Scratch notes\n", encoding="utf-8")

            rc, _, err = _run_doc_lint(["--repo", str(repo)])
            self.assertEqual(rc, 1)
            self.assertIn("notes.md", err)

    def test_allowed_deletion_of_markdown_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            _git(repo, "checkout", "-b", "feature")
            _git(repo, "rm", "docs/legacy.md")
            _git(repo, "commit", "-m", "delete legacy doc")

            rc, out, err = _run_doc_lint(["--repo", str(repo), "--base", "main"])
            self.assertEqual(rc, 0, msg=err)
            self.assertIn("OK", out)

    def test_blocked_renamed_markdown_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            _git(repo, "checkout", "-b", "feature")
            _git(repo, "mv", "docs/legacy.md", "docs/renamed.md")
            _git(repo, "commit", "-m", "rename doc")

            rc, _, err = _run_doc_lint(["--repo", str(repo), "--base", "main"])
            self.assertEqual(rc, 1)
            self.assertIn("docs/renamed.md", err)

    def test_allow_docs_change_env_override(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            (repo / "notes.md").write_text("# Notes\n", encoding="utf-8")

            rc, out, err = _run_doc_lint(
                ["--repo", str(repo)],
                env_overrides={"ALLOW_DOCS_CHANGE": "1"},
            )
            self.assertEqual(rc, 0, msg=err)
            self.assertIn("ALLOW_DOCS_CHANGE=1", out)

    def test_allow_path_flag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            (repo / "docs" / "foo.md").write_text("# Edited\n", encoding="utf-8")

            rc, out, err = _run_doc_lint(
                ["--repo", str(repo), "--allow-path", "docs/foo.md"],
            )
            self.assertEqual(rc, 0, msg=err)
            self.assertIn("OK", out)

            # Another disallowed markdown file is still blocked
            (repo / "other.md").write_text("# Other\n", encoding="utf-8")
            rc2, _, err2 = _run_doc_lint(
                ["--repo", str(repo), "--allow-path", "docs/foo.md"],
            )
            self.assertEqual(rc2, 1)
            self.assertIn("other.md", err2)

    def test_require_base_and_unresolvable_github_base_ref_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            rc, _, err = _run_doc_lint(["--repo", str(repo), "--require-base"])
            self.assertEqual(rc, 2)
            self.assertIn("--require-base", err)

            rc2, _, err2 = _run_doc_lint(
                ["--repo", str(repo)],
                env_overrides={"GITHUB_BASE_REF": "nonexistent-branch"},
            )
            self.assertEqual(rc2, 2)
            self.assertIn("GITHUB_BASE_REF", err2)

    def test_markdown_extension_and_agents_line_budget(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _init_repo(repo)
            (repo / "notes.markdown").write_text("# Blocked\n", encoding="utf-8")
            rc, _, err = _run_doc_lint(["--repo", str(repo)])
            self.assertEqual(rc, 1)
            self.assertIn("notes.markdown", err)
            (repo / "notes.markdown").unlink()

            (repo / "AGENTS.md").write_text("line\n" * 81, encoding="utf-8")
            rc2, _, err2 = _run_doc_lint(["--repo", str(repo)])
            self.assertEqual(rc2, 1)
            self.assertIn("AGENTS.md", err2)


if __name__ == "__main__":
    unittest.main()
