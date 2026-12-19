#!/usr/bin/env python3
"""Unit tests for scripts/ci/dep_lint.py."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dep_lint  # noqa: E402


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _make_valid_workspace(root: Path) -> None:
    hot_list = ", ".join(f"`{c}`" for c in dep_lint.DESIGNATED_HOT_CRATES)
    _write(
        root / "AGENTS.md",
        f"# Parseable Engineering Rules\n- **Hot crates (`opt-level = 3`)**: {hot_list}\n",
    )
    hot_profiles = "\n".join(
        f"[profile.release.package.{c}]\nopt-level = 3\n" for c in dep_lint.DESIGNATED_HOT_CRATES
    )
    members = ", ".join(
        ['"."'] + [f'"crates/{c}"' for c in sorted(dep_lint.CRATE_TIERS) if c != "parseable"]
    )
    _write(
        root / "Cargo.toml",
        f"""
[workspace]
members = [{members}]

[package]
name = "parseable"

[lints]
workspace = true

[dependencies]
parseable-common = {{ path = "crates/parseable-common" }}
parseable-connectors = {{ path = "crates/parseable-connectors", optional = true }}

[profile.release]
opt-level = "z"

{hot_profiles}
""",
    )
    _write(root / "src" / "lib.rs", "pub fn x() { unsafe { } }\n")
    for crate in sorted(dep_lint.CRATE_TIERS):
        if crate == "parseable":
            continue
        extra_deps = ""
        if crate == "parseable-otel":
            extra_deps = 'opentelemetry-proto = { version = "0.32.0", default-features = false, features = ["gen-tonic-messages"] }\n'
        elif crate == "parseable-staging":
            extra_deps = 'parquet = { version = "59.3.0", optional = true }\n'
        elif crate == "parseable-connectors":
            extra_deps = 'rdkafka = { version = "0.39.0", optional = true }\n'
        _write(
            root / "crates" / crate / "Cargo.toml",
            f'[package]\nname = "{crate}"\n\n[lints]\nworkspace = true\n\n[dependencies]\n{extra_deps}',
        )
        body = "pub fn f() { unsafe { } }\n" if crate in dep_lint.UNSAFE_CODE_SRC_ALLOWLIST else "pub fn f() {}\n"
        _write(root / "crates" / crate / "src" / "lib.rs", body)


class TestDepLint(unittest.TestCase):
    def test_valid_workspace_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            self.assertEqual(dep_lint.check_workspace(root), [])

    def test_missing_lint_inheritance_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(root / "crates" / "parseable-json" / "Cargo.toml", '[package]\nname = "parseable-json"\n')
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("lint-inheritance-drift", rules)

    def test_tier1a_tokio_dep_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(
                root / "crates" / "parseable-json" / "Cargo.toml",
                '[package]\nname = "parseable-json"\n[lints]\nworkspace = true\n[dependencies]\ntokio = "1"\n',
            )
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("hot-crate-cold-dep", rules)

    def test_otel_gen_tonic_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(
                root / "crates" / "parseable-otel" / "Cargo.toml",
                '[package]\nname = "parseable-otel"\n[lints]\nworkspace = true\n[dependencies]\nopentelemetry-proto = { version = "0.32.0", features = ["gen-tonic"] }\n',
            )
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("hot-crate-cold-dep", rules)

    def test_test_tooling_in_normal_deps_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(
                root / "crates" / "parseable-json" / "Cargo.toml",
                '[package]\nname = "parseable-json"\n[lints]\nworkspace = true\n[dependencies]\nparseable-test-util = { path = "../parseable-test-util" }\n',
            )
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("test-tooling-in-normal-deps", rules)

    def test_agents_md_hot_crate_drift_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(root / "AGENTS.md", "# Rules\n- **Hot crates (`opt-level = 3`)**: `parseable-json`\n")
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("hot-crate-parity-drift", rules)

    def test_unallowlisted_unsafe_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_valid_workspace(root)
            _write(root / "crates" / "parseable-json" / "src" / "lib.rs", "pub fn bad() { unsafe { } }\n")
            rules = {v.rule for v in dep_lint.check_workspace(root)}
            self.assertIn("unsafe-code-not-allowlisted", rules)


if __name__ == "__main__":
    unittest.main()
