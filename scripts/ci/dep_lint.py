#!/usr/bin/env python3
"""Parseable workspace dependency, tier-DAG, and hot/cold boundary linter (zero external deps)."""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import sys
import tomllib
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Set, Tuple

# Designated hot workspace crates that MUST compile at opt-level = 3 in root
# Cargo.toml and match AGENTS.md's hot-crate list (3-way parity).
DESIGNATED_HOT_CRATES: Tuple[str, ...] = (
    "parseable",
    "parseable-event-format",
    "parseable-json",
    "parseable-otel",
    "parseable-promql",
    "parseable-query-core",
    "parseable-staging",
)

# Strict workspace tier DAG:
#   Tier 0       : pure primitives / shared types (no async, no Arrow/DataFusion/serde_json)
#   Tier 1A      : sync hot ingest / format / staging / PromQL kernels (no tokio/datafusion/actix/tonic)
#   Tier 1B      : async query execution kernels (DataFusion/Arrow/Tokio, no actix/tonic/catalog/hottier)
#   Tier 2       : cold metadata / cache / opt-in connector services
#   Tier 3       : root parseable server binary
#   TestTooling  : dev-only test helpers (never in normal [dependencies] of shipped crates)
CRATE_TIERS: Dict[str, str] = {
    "parseable-common": "tier0",
    "parseable-json": "tier1a",
    "parseable-otel": "tier1a",
    "parseable-event-format": "tier1a",
    "parseable-staging": "tier1a",
    "parseable-promql": "tier1a",
    "parseable-query-core": "tier1b",
    "parseable-catalog": "tier2",
    "parseable-hottier": "tier2",
    "parseable-connectors": "tier2",
    "parseable": "tier3",
    "parseable-test-util": "test-tooling",
}

TIER_RANK: Dict[str, int] = {
    "tier0": 0,
    "tier1a": 1,
    "tier1b": 2,
    "tier2": 3,
    "tier3": 4,
}

# Forbidden non-optional normal dependencies for Tier 0 / Tier 1A / Tier 1B crates.
TIER0_FORBIDDEN_DEPS: Set[str] = {
    "tokio",
    "tokio-util",
    "tokio-stream",
    "futures",
    "futures-util",
    "async-trait",
    "arrow",
    "arrow-array",
    "parquet",
    "datafusion",
    "serde_json",
    "rayon",
    "reqwest",
    "clap",
    "tonic",
    "actix-web",
    "actix-http",
    "rdkafka",
}

TIER1A_FORBIDDEN_DEPS: Set[str] = {
    "tokio",
    "tokio-util",
    "tokio-stream",
    "futures",
    "futures-util",
    "async-trait",
    "datafusion",
    "datafusion-common",
    "actix-web",
    "actix-http",
    "tonic",
    "tonic-prost",
    "hyper",
    "reqwest",
    "clap",
    "rdkafka",
}

TIER1B_FORBIDDEN_DEPS: Set[str] = {
    "actix-web",
    "actix-http",
    "tonic",
    "tonic-prost",
    "reqwest",
    "clap",
    "rdkafka",
}

# Opt-in backends that MUST stay optional in root Cargo.toml and off in default features.
OPT_IN_ROOT_CRATES: Set[str] = {
    "parseable-connectors",
}

# Crates allowlisted to contain `unsafe` in production `src/` (non-test code).
UNSAFE_CODE_SRC_ALLOWLIST: Dict[str, str] = {
    "parseable": "jemalloc MallocConf static / FFI shims in server binary",
    "parseable-query-core": "SSE2/AVX2 SIMD intrinsics in src/filter_optimizer.rs",
    "parseable-staging": "GenericByteArray::new_unchecked in src/arrow/mod.rs",
    "parseable-test-util": "GlobalAlloc tracking allocator (dev-only test crate)",
}

SKIP_TEST_NAMES: Set[str] = {"tests.rs", "test.rs", "track_e.rs"}
SKIP_TEST_SUFFIXES: Tuple[str, ...] = ("_tests.rs", "_test.rs", "_props.rs")
UNSAFE_RE = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b)")


@dataclasses.dataclass(frozen=True)
class Violation:
    rule: str
    crate: str
    path: str
    message: str

    def format_text(self) -> str:
        return f"ERROR [{self.rule}] {self.crate} ({self.path}): {self.message}"

    def to_dict(self) -> Dict[str, str]:
        return {
            "rule": self.rule,
            "crate": self.crate,
            "path": self.path,
            "message": self.message,
        }


def _load_toml(path: Path) -> Dict[str, object]:
    with path.open("rb") as f:
        return tomllib.load(f)


def _is_optional_dep(spec: object) -> bool:
    return isinstance(spec, dict) and bool(spec.get("optional", False))


def _dep_features(spec: object) -> List[str]:
    if isinstance(spec, dict):
        feats = spec.get("features", [])
        if isinstance(feats, list):
            return [str(x) for x in feats]
    return []


def _strip_comments_strings_and_tests(src: str) -> str:
    """Return production-only Rust source with comments, strings, and #[cfg(test)] blocks blanked."""
    import perf_lint  # type: ignore

    lexed = perf_lint.lex_rust_source(src)
    return perf_lint.mask_test_items(lexed.code)


def _crate_has_prod_unsafe(crate_dir: Path) -> bool:
    src_dir = crate_dir / "src"
    if not src_dir.is_dir():
        return False
    for rs_path in sorted(src_dir.rglob("*.rs")):
        rel = rs_path.relative_to(src_dir).as_posix()
        name = rs_path.name
        if (
            "/tests/" in f"/{rel}"
            or name in SKIP_TEST_NAMES
            or name.endswith(SKIP_TEST_SUFFIXES)
            or rel in ("test_alloc.rs", "test_http.rs")
        ):
            continue
        text = rs_path.read_text(encoding="utf-8", errors="replace")
        prod = _strip_comments_strings_and_tests(text)
        if UNSAFE_RE.search(prod):
            return True
    return False


def _parse_agents_hot_crates(agents_path: Path) -> Optional[Set[str]]:
    if not agents_path.is_file():
        return None
    text = agents_path.read_text(encoding="utf-8", errors="replace")
    # Match a line like: - **Hot crates (`opt-level = 3`)**: `parseable`, `parseable-json`, ...
    for line in text.splitlines():
        if "opt-level = 3" in line and "Hot crates" in line:
            after_colon = line.split(":", 1)[1] if ":" in line else line
            first_sentence = after_colon.split(".", 1)[0]
            crates = set(re.findall(r"`([a-z0-9_-]+)`", first_sentence))
            if crates:
                return crates
    return None


def check_workspace(root: Path) -> List[Violation]:
    root = root.resolve()
    violations: List[Violation] = []

    root_toml_path = root / "Cargo.toml"
    if not root_toml_path.is_file():
        raise RuntimeError(f"Root Cargo.toml not found under {root}")
    root_toml = _load_toml(root_toml_path)

    workspace = root_toml.get("workspace", {})
    if not isinstance(workspace, dict):
        raise RuntimeError("Root Cargo.toml missing [workspace] table")
    members = workspace.get("members", [])
    if not isinstance(members, list):
        raise RuntimeError("Root Cargo.toml [workspace].members must be a list")

    member_manifests: Dict[str, Tuple[Path, Dict[str, object]]] = {}
    for member in members:
        member_dir = (root / str(member)).resolve()
        manifest_path = member_dir / "Cargo.toml"
        if not manifest_path.is_file():
            violations.append(
                Violation(
                    "missing-member-manifest",
                    str(member),
                    str(member),
                    f"workspace member manifest not found: {manifest_path}",
                )
            )
            continue
        manifest = _load_toml(manifest_path)
        pkg = manifest.get("package", {})
        if not isinstance(pkg, dict) or "name" not in pkg:
            continue
        name = str(pkg["name"])
        member_manifests[name] = (member_dir, manifest)

    ws_names = set(member_manifests.keys())

    # 1. Lint inheritance check: every workspace member must inherit [lints] workspace = true.
    for name, (mdir, manifest) in sorted(member_manifests.items()):
        rel_manifest = (mdir / "Cargo.toml").relative_to(root).as_posix()
        lints = manifest.get("lints")
        if not (isinstance(lints, dict) and lints.get("workspace") is True):
            violations.append(
                Violation(
                    "lint-inheritance-drift",
                    name,
                    rel_manifest,
                    "workspace member must declare `[lints] workspace = true`",
                )
            )

    # 2. Hot vs cold release profile & 3-way parity with AGENTS.md.
    profile = root_toml.get("profile", {})
    release = profile.get("release", {}) if isinstance(profile, dict) else {}
    if not isinstance(release, dict) or release.get("opt-level") != "z":
        violations.append(
            Violation(
                "release-profile-not-compact",
                "parseable",
                "Cargo.toml",
                '[profile.release] must set `opt-level = "z"` as the compact cold default',
            )
        )

    rel_pkgs = release.get("package", {}) if isinstance(release, dict) else {}
    cargo_hot_ws: Set[str] = set()
    if isinstance(rel_pkgs, dict):
        for pkg_name, cfg in rel_pkgs.items():
            if pkg_name in ws_names and isinstance(cfg, dict) and cfg.get("opt-level") == 3:
                cargo_hot_ws.add(pkg_name)

    designated_hot = set(DESIGNATED_HOT_CRATES)
    for missing in sorted(designated_hot - cargo_hot_ws):
        violations.append(
            Violation(
                "hot-crate-missing-opt-level-3",
                missing,
                "Cargo.toml",
                f"designated hot crate `{missing}` missing `[profile.release.package.{missing}] opt-level = 3`",
            )
        )
    for extra in sorted(cargo_hot_ws - designated_hot):
        violations.append(
            Violation(
                "hot-crate-parity-drift",
                extra,
                "Cargo.toml",
                f"workspace crate `{extra}` has `opt-level = 3` in Cargo.toml but is not in DESIGNATED_HOT_CRATES",
            )
        )

    agents_path = root / "AGENTS.md"
    agents_hot = _parse_agents_hot_crates(agents_path)
    if agents_hot is None:
        violations.append(
            Violation(
                "hot-crate-parity-drift",
                "parseable",
                "AGENTS.md",
                "AGENTS.md missing `- **Hot crates (`opt-level = 3`)**: ...` declaration",
            )
        )
    elif agents_hot != designated_hot:
        missing_in_agents = sorted(designated_hot - agents_hot)
        extra_in_agents = sorted(agents_hot - designated_hot)
        violations.append(
            Violation(
                "hot-crate-parity-drift",
                "parseable",
                "AGENTS.md",
                f"AGENTS.md hot-crate list drifts from Cargo.toml/dep_lint (missing={missing_in_agents}, extra={extra_in_agents})",
            )
        )

    # 3. Tier DAG, forbidden cold deps, test-tooling isolation, and opt-in backend isolation.
    for name, (mdir, manifest) in sorted(member_manifests.items()):
        rel_manifest = (mdir / "Cargo.toml").relative_to(root).as_posix()
        tier = CRATE_TIERS.get(name)
        if tier is None:
            violations.append(
                Violation(
                    "unclassified-crate-tier",
                    name,
                    rel_manifest,
                    f"workspace crate `{name}` is not classified in dep_lint.CRATE_TIERS",
                )
            )
            continue

        deps = manifest.get("dependencies", {})
        if not isinstance(deps, dict):
            deps = {}

        for dep_name, dep_spec in sorted(deps.items()):
            optional = _is_optional_dep(dep_spec)
            dep_tier = CRATE_TIERS.get(dep_name)

            # Test-tooling crates must NEVER be in normal [dependencies].
            if dep_tier == "test-tooling":
                violations.append(
                    Violation(
                        "test-tooling-in-normal-deps",
                        name,
                        rel_manifest,
                        f"dev-only test crate `{dep_name}` must not appear in [dependencies]",
                    )
                )
                continue

            # Tier DAG check for internal workspace deps.
            if dep_tier is not None and tier in TIER_RANK and dep_tier in TIER_RANK:
                if TIER_RANK[dep_tier] > TIER_RANK[tier]:
                    violations.append(
                        Violation(
                            "tier-dag-violation",
                            name,
                            rel_manifest,
                            f"{tier} crate `{name}` must not depend on higher-tier {dep_tier} crate `{dep_name}`",
                        )
                    )
                elif tier == "tier0" and dep_tier == "tier0":
                    violations.append(
                        Violation(
                            "tier-dag-violation",
                            name,
                            rel_manifest,
                            f"tier0 crate `{name}` must not depend on sibling tier0 crate `{dep_name}`",
                        )
                    )

            # Forbidden non-optional normal deps by tier.
            if not optional:
                if tier == "tier0" and dep_name in TIER0_FORBIDDEN_DEPS:
                    violations.append(
                        Violation(
                            "hot-crate-cold-dep",
                            name,
                            rel_manifest,
                            f"tier0 pure crate `{name}` must not pull `{dep_name}` in non-optional [dependencies]",
                        )
                    )
                elif tier == "tier1a" and dep_name in TIER1A_FORBIDDEN_DEPS:
                    violations.append(
                        Violation(
                            "hot-crate-cold-dep",
                            name,
                            rel_manifest,
                            f"tier1a sync hot crate `{name}` must not pull `{dep_name}` in non-optional [dependencies]",
                        )
                    )
                elif tier == "tier1b" and dep_name in TIER1B_FORBIDDEN_DEPS:
                    violations.append(
                        Violation(
                            "hot-crate-cold-dep",
                            name,
                            rel_manifest,
                            f"tier1b query kernel `{name}` must not pull `{dep_name}` in non-optional [dependencies]",
                        )
                    )

            # Specific crate-boundary invariants:
            if name == "parseable-otel" and dep_name == "opentelemetry-proto":
                feats = set(_dep_features(dep_spec))
                default_feats = dep_spec.get("default-features", True) if isinstance(dep_spec, dict) else True
                if default_feats is not False or "gen-tonic" in feats:
                    violations.append(
                        Violation(
                            "hot-crate-cold-dep",
                            name,
                            rel_manifest,
                            "parseable-otel must use `default-features = false` and `gen-tonic-messages` (never `gen-tonic`) on opentelemetry-proto",
                        )
                    )

            if name == "parseable-staging" and dep_name == "parquet" and not optional:
                violations.append(
                    Violation(
                        "hot-crate-cold-dep",
                        name,
                        rel_manifest,
                        "parseable-staging must keep `parquet` optional (feature-gated)",
                    )
                )

            if name == "parseable-connectors" and dep_name == "rdkafka" and not optional:
                violations.append(
                    Violation(
                        "opt-in-backend-linked-by-default",
                        name,
                        rel_manifest,
                        "parseable-connectors must keep `rdkafka` optional behind `kafka` feature",
                    )
                )

            if name == "parseable" and dep_name in OPT_IN_ROOT_CRATES and not optional:
                violations.append(
                    Violation(
                        "opt-in-backend-linked-by-default",
                        name,
                        rel_manifest,
                        f"opt-in backend `{dep_name}` must be `optional = true` in root Cargo.toml",
                    )
                )

        # Ensure root default features never enable opt-in backends.
        if name == "parseable":
            features = manifest.get("features", {})
            default_feats = features.get("default", []) if isinstance(features, dict) else []
            if isinstance(default_feats, list):
                for feat in default_feats:
                    s = str(feat)
                    if s == "kafka" or any(opt in s for opt in OPT_IN_ROOT_CRATES):
                        violations.append(
                            Violation(
                                "opt-in-backend-linked-by-default",
                                name,
                                rel_manifest,
                                f"root [features].default must not enable opt-in backend `{s}`",
                            )
                        )

    # 4. Unsafe allowlist check across production src/ of all workspace crates.
    for name, (mdir, _) in sorted(member_manifests.items()):
        has_unsafe = _crate_has_prod_unsafe(mdir)
        allowlisted = name in UNSAFE_CODE_SRC_ALLOWLIST
        rel_src = (mdir / "src").relative_to(root).as_posix()
        if has_unsafe and not allowlisted:
            violations.append(
                Violation(
                    "unsafe-code-not-allowlisted",
                    name,
                    rel_src,
                    f"production `unsafe` found in `{name}` which is not in UNSAFE_CODE_SRC_ALLOWLIST",
                )
            )
        elif not has_unsafe and allowlisted:
            violations.append(
                Violation(
                    "unsafe-allowlist-stale",
                    name,
                    rel_src,
                    f"`{name}` is in UNSAFE_CODE_SRC_ALLOWLIST but has no production `unsafe`; tighten allowlist",
                )
            )

    violations.sort(key=lambda v: (v.rule, v.crate, v.path))
    return violations


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Enforce Parseable workspace dependency DAG, hot/cold profile parity, and unsafe allowlist."
    )
    parser.add_argument(
        "--root",
        default=".",
        help="Repository root directory (default: current working directory)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON output",
    )
    return parser.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    # Allow importing sibling perf_lint for comment/test masking.
    script_dir = str(Path(__file__).resolve().parent)
    if script_dir not in sys.path:
        sys.path.insert(0, script_dir)

    try:
        violations = check_workspace(Path(args.root))
    except RuntimeError as exc:
        print(f"dep_lint: error: {exc}", file=sys.stderr)
        return 2

    if args.json:
        print(
            json.dumps(
                {
                    "violation_count": len(violations),
                    "violations": [v.to_dict() for v in violations],
                },
                indent=2,
            )
        )
    else:
        for v in violations:
            print(v.format_text(), file=sys.stderr)
        if violations:
            print(f"dep_lint: FAILED ({len(violations)} violation(s))", file=sys.stderr)
        else:
            print(
                f"dep_lint: OK ({len(CRATE_TIERS)} crates checked, {len(DESIGNATED_HOT_CRATES)} hot opt-level=3 crates verified)"
            )

    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
