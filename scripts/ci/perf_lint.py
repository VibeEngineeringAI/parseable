#!/usr/bin/env python3
"""Parseable static performance guardrail linter (zero external deps)."""

from __future__ import annotations

import argparse
import bisect
import dataclasses
import json
import os
import re
import sys
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence, Set, Tuple

HOT_MODULE_PREFIXES: Tuple[str, ...] = (
    "src/event/",
    "src/parseable/streams/",
    "src/query/",
    "src/storage/",
    "src/metastore/",
    "src/connectors/kafka/",
    "crates/parseable-otel/src/",
    "crates/parseable-json/src/",
    "crates/parseable-staging/src/",
    "crates/parseable-event-format/src/",
    "crates/parseable-connectors/src/kafka/",
    "crates/parseable-query-core/src/",
    "crates/parseable-promql/src/",
)

HOT_WORKSPACE_CRATES: Tuple[str, ...] = (
    "parseable-event-format",
    "parseable-json",
    "parseable-otel",
    "parseable-promql",
    "parseable-query-core",
    "parseable-staging",
)

MAX_INTEGRATION_TEST_BINARIES: int = 2
DEFAULT_BASELINE_REL: str = "scripts/ci/perf_lint_baseline.json"

HOT_MODULE_ROOT_FILES: Set[str] = {
    prefix.rstrip("/") + ".rs" for prefix in HOT_MODULE_PREFIXES
}
SKIP_EXACT_PATHS: Set[str] = {
    "src/test_alloc.rs",
    "src/test_http.rs",
    "crates/parseable-test-util/src/lib.rs",
}

SKIP_EXACT_NAMES: Set[str] = {
    "track_e.rs",
    "tests.rs",
    "test.rs",
}

SKIP_SUFFIXES: Tuple[str, ...] = (
    "_tests.rs",
    "_test.rs",
    "_props.rs",
)


@dataclasses.dataclass(frozen=True)
class RuleSpec:
    rule_id: str
    severity: str  # "ERROR" | "WARN"
    hot_only: bool
    summary: str


RULES: Dict[str, RuleSpec] = {
    r.rule_id: r
    for r in (
        RuleSpec(
            "tokio-builder-uncapped",
            "ERROR",
            False,
            "Builder::new_multi_thread() without both .worker_threads(...) and .max_blocking_threads(...)",
        ),
        RuleSpec(
            "blocking-io-in-async",
            "ERROR",
            False,
            "Blocking std::fs / sync_all / sync_data / std::thread::sleep directly inside an async function or block",
        ),
        RuleSpec(
            "vec-front-shift",
            "ERROR",
            False,
            "O(N) front shift via .remove(0) or .insert(0, ...) in production code",
        ),
        RuleSpec(
            "unjustified-indexing-allow",
            "ERROR",
            False,
            "#[allow|expect(clippy::indexing_slicing)] without // BCE: <reason> or PERF-ALLOW",
        ),
        RuleSpec(
            "unbounded-tls-scratch",
            "ERROR",
            False,
            "thread_local! RefCell<Vec<...>> scratch buffer without capacity cap/shrink guard",
        ),
        RuleSpec(
            "notify-waiters-without-enable",
            "ERROR",
            False,
            "Notify::notified() awaited after a branch without .enable() in a file calling notify_waiters()",
        ),
        RuleSpec(
            "integration-test-binary-budget",
            "ERROR",
            False,
            "Crate has more than 2 top-level tests/*.rs integration test binaries",
        ),
        RuleSpec(
            "hot-loop-alloc",
            "WARN",
            True,
            "Heap allocation (.to_string/.to_owned/.to_vec/format!/Vec::new) inside loop in hot module",
        ),
        RuleSpec(
            "inline-error-format",
            "WARN",
            True,
            "Inline format! inside Err(...) or .ok_or_else(...) in non-#[cold] hot-module function",
        ),
        RuleSpec(
            "ignored-durable-write",
            "WARN",
            False,
            "Directly discarded sync_all or sync_data result",
        ),
        RuleSpec(
            "tokio-sync-lock",
            "WARN",
            False,
            "tokio::sync::Mutex or tokio::sync::RwLock in production code",
        ),
        RuleSpec(
            "bytes-slice-retention",
            "WARN",
            True,
            "Bytes .slice()/.slice_ref() in hot module without nearby detach/copy",
        ),
        RuleSpec(
            "spawn-in-loop",
            "WARN",
            False,
            "tokio::spawn(...) inside a loop in production code",
        ),
        RuleSpec(
            "unbounded-os-thread-stack",
            "WARN",
            False,
            "Bare std::thread::spawn/thread::spawn instead of thread::Builder::new().stack_size(...)",
        ),
        RuleSpec(
            "fast-polling-timer",
            "WARN",
            False,
            "interval()/sleep() with sub-second duration (<1000ms, micros, or nanos)",
        ),
        RuleSpec(
            "hot-debug-log-bloat",
            "WARN",
            True,
            "tracing macro using Debug formatting (?expr or {:?}) in hot module",
        ),
        RuleSpec(
            "std-hashmap-hot",
            "WARN",
            True,
            "std::collections::HashMap/HashSet in hot module (prefer fast hasher)",
        ),
        RuleSpec(
            "layout-niche-or-repr-c",
            "WARN",
            True,
            "Option<int> without NonZero, >=3 bool fields, or misordered #[repr(C)] fields in hot struct",
        ),
        RuleSpec(
            "unhoisted-multi-index-loop",
            "WARN",
            True,
            "for i in 0.. loop indexing >=2 slices without hoisted .min(...) bound",
        ),
        RuleSpec(
            "large-enum-allow-without-size-assert",
            "WARN",
            False,
            "#[allow|expect(clippy::large_enum_variant)] without compile-time const size_of guard",
        ),
        RuleSpec(
            "hot-crate-missing-size-guard",
            "WARN",
            True,
            "Hot opt-level=3 workspace crate has zero compile-time const size_of assertions",
        ),
        RuleSpec(
            "dyn-in-hot-loop",
            "WARN",
            True,
            "Dynamic dispatch (&dyn / Box<dyn>) inside hot-module loop body",
        ),
        RuleSpec(
            "arc-clone-in-loop",
            "WARN",
            True,
            "Arc::clone(...) inside hot-module loop body",
        ),
        RuleSpec(
            "durable-write-in-loop",
            "WARN",
            False,
            ".sync_all() or .sync_data() called inside a loop body",
        ),
    )
}


@dataclasses.dataclass(frozen=True)
class Finding:
    path: str
    line: int
    severity: str
    rule: str
    message: str

    def format_text(self) -> str:
        return f"{self.path}:{self.line}: {self.severity} [{self.rule}] {self.message}"

    def to_dict(self) -> Dict[str, object]:
        return {
            "path": self.path,
            "line": self.line,
            "severity": self.severity,
            "rule": self.rule,
            "message": self.message,
        }


PERF_ALLOW_RE = re.compile(
    r"PERF-ALLOW\(\s*([a-z0-9-]+)\s*\)\s*:(.*?)"
    r"(?=(?://\s*)?PERF-ALLOW\s*\(|$)"
)
BCE_ALLOW_RE = re.compile(r"^\s*BCE\s*:\s*(\S.*)$")


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


@dataclasses.dataclass
class LexedFile:
    orig: str
    code: str  # comments, strings, char literals replaced with spaces (newlines kept)
    line_starts: List[int]
    suppressions: Dict[int, Set[str]]  # 1-based line -> set of allowed rule ids
    line_has_code: List[bool]  # 1-based index (index 0 unused)
    line_has_comment: List[bool]  # 1-based index (index 0 unused)
    string_spans: List[Tuple[int, int]]  # (start, end) spans of real string literals in orig


def _record_suppressions(comment: str, line: int, suppressions: Dict[int, Set[str]]) -> None:
    stripped = comment.lstrip()
    if stripped.startswith("BCE:"):
        if BCE_ALLOW_RE.match(stripped):
            suppressions.setdefault(line, set()).add("unjustified-indexing-allow")
        return
    if not stripped.startswith("PERF-ALLOW("):
        return
    for match in PERF_ALLOW_RE.finditer(comment):
        rule_id, reason = match.groups()
        if rule_id in RULES and reason.strip():
            suppressions.setdefault(line, set()).add(rule_id)


def lex_rust_source(src: str) -> LexedFile:
    """Strip Rust comments, string literals, and char literals while preserving line numbers."""
    n = len(src)
    out: List[str] = [" "] * n
    line_starts: List[int] = [0]
    suppressions: Dict[int, Set[str]] = {}
    comment_lines: Set[int] = set()
    string_spans: List[Tuple[int, int]] = []

    i = 0
    line = 1
    while i < n:
        ch = src[i]

        if ch == "\n":
            out[i] = "\n"
            i += 1
            line += 1
            line_starts.append(i)
            continue

        # Line comment //
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            comment_lines.add(line)
            i += 2
            start = i
            while i < n and src[i] != "\n":
                i += 1
            _record_suppressions(src[start:i], line, suppressions)
            continue

        # Block comment /* ... */ (supports nesting in Rust)
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            comment_lines.add(line)
            i += 2
            while i < n and depth > 0:
                if src[i] == "\n":
                    out[i] = "\n"
                    line += 1
                    line_starts.append(i + 1)
                    comment_lines.add(line)
                    i += 1
                elif src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue

        # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if ch in ("r", "b", "c") and (i == 0 or not _is_ident_char(src[i - 1])):
            j = i
            if ch in ("b", "c") and j + 1 < n and src[j + 1] == "r":
                j += 2
            elif ch == "r":
                j += 1
            else:
                j = -1

            if j != -1:
                hashes = 0
                while j < n and src[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and src[j] == '"':
                    # Confirmed raw string
                    str_start = i
                    j += 1
                    while j < n:
                        if src[j] == "\n":
                            out[j] = "\n"
                            line += 1
                            line_starts.append(j + 1)
                            j += 1
                        elif src[j] == '"':
                            end_h = j + 1
                            matched = 0
                            while matched < hashes and end_h < n and src[end_h] == "#":
                                matched += 1
                                end_h += 1
                            if matched == hashes:
                                j = end_h
                                break
                            j += 1
                        else:
                            j += 1
                    string_spans.append((str_start, j))
                    i = j
                    continue

            # Byte string b"..." or C string c"..."
            if ch in ("b", "c") and i + 1 < n and src[i + 1] == '"':
                str_start = i
                j = i + 2
                while j < n:
                    if src[j] == "\\":
                        if j + 1 < n and src[j + 1] == "\n":
                            out[j + 1] = "\n"
                            line += 1
                            line_starts.append(j + 2)
                        j += 2
                    elif src[j] == '"':
                        j += 1
                        break
                    elif src[j] == "\n":
                        out[j] = "\n"
                        line += 1
                        line_starts.append(j + 1)
                        j += 1
                    else:
                        j += 1
                string_spans.append((str_start, j))
                i = j
                continue

            # Byte char literal b'...'
            if ch == "b" and i + 1 < n and src[i + 1] == "'":
                end_c = _match_char_literal(src, i + 1)
                if end_c is not None:
                    i = end_c
                    continue

        # Normal string literal "..."
        if ch == '"':
            str_start = i
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    if j + 1 < n and src[j + 1] == "\n":
                        out[j + 1] = "\n"
                        line += 1
                        line_starts.append(j + 2)
                    j += 2
                elif src[j] == '"':
                    j += 1
                    break
                elif src[j] == "\n":
                    out[j] = "\n"
                    line += 1
                    line_starts.append(j + 1)
                    j += 1
                else:
                    j += 1
            string_spans.append((str_start, j))
            i = j
            continue

        # Char literal '...' (must NOT swallow Rust lifetimes like 'a or 'static)
        if ch == "'":
            end_c = _match_char_literal(src, i)
            if end_c is not None:
                i = end_c
                continue

        out[i] = ch
        i += 1

    code = "".join(out)
    total_lines = len(line_starts)
    line_has_code = [False] * (total_lines + 1)
    line_has_comment = [False] * (total_lines + 1)
    for ln_idx, start_off in enumerate(line_starts, start=1):
        end_off = line_starts[ln_idx] - 1 if ln_idx < total_lines else n
        if code[start_off:end_off].strip():
            line_has_code[ln_idx] = True
        if ln_idx in comment_lines:
            line_has_comment[ln_idx] = True

    return LexedFile(
        orig=src,
        code=code,
        line_starts=line_starts,
        suppressions=suppressions,
        line_has_code=line_has_code,
        line_has_comment=line_has_comment,
        string_spans=string_spans,
    )


def _match_char_literal(src: str, quote_idx: int) -> Optional[int]:
    """Return index immediately after closing single quote if quote_idx starts a char literal."""
    n = len(src)
    if quote_idx + 2 >= n:
        return None
    nxt = src[quote_idx + 1]
    if nxt in ("\n", "\r", "'"):
        return None
    if nxt == "\\":
        j = quote_idx + 2
        if j >= n:
            return None
        esc = src[j]
        if esc == "u" and j + 1 < n and src[j + 1] == "{":
            k = j + 2
            while k < n and src[k] not in ("}", "\n", "\r"):
                k += 1
            if k + 1 < n and src[k] == "}" and src[k + 1] == "'":
                return k + 2
            return None
        if esc == "x":
            if j + 3 < n and src[j + 3] == "'":
                return j + 4
            return None
        if j + 1 < n and src[j + 1] == "'":
            return j + 2
        return None
    if src[quote_idx + 2] == "'":
        return quote_idx + 3
    return None


def offset_to_line(line_starts: List[int], offset: int) -> int:
    return bisect.bisect_right(line_starts, offset)


def build_delim_map(code: str) -> Dict[int, int]:
    """Map every opening (, [, { to its matching closing ), ], }."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    closers = {")", "]", "}"}
    stack: List[Tuple[str, int]] = []
    mapping: Dict[int, int] = {}
    for idx, ch in enumerate(code):
        if ch in pairs:
            stack.append((pairs[ch], idx))
        elif ch in closers:
            while stack:
                expected, open_idx = stack.pop()
                if expected == ch:
                    mapping[open_idx] = idx
                    break
    return mapping


def _split_top_level_commas(text: str) -> List[str]:
    parts: List[str] = []
    depth = 0
    start = 0
    for idx, ch in enumerate(text):
        if ch in "([{<":
            depth += 1
        elif ch in ")]}>":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            parts.append(text[start:idx].strip())
            start = idx + 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def _cfg_expr_requires_test(expr: str) -> bool:
    s = "".join(expr.split())
    if s == "test":
        return True
    if s.startswith("all(") and s.endswith(")"):
        inner = s[4:-1]
        return any(_cfg_expr_requires_test(part) for part in _split_top_level_commas(inner))
    return False


def _is_test_attribute(attr_inner: str) -> bool:
    s = "".join(attr_inner.split())
    if s.startswith("cfg(") and s.endswith(")"):
        return _cfg_expr_requires_test(s[4:-1])
    if s == "test" or s.endswith("::test") or s.startswith("tokio::test(") or s == "tokio::test":
        return True
    if s.startswith("rstest") or s.startswith("proptest"):
        return True
    return False


def _blank_span(chars: List[str], start: int, end_inclusive: int) -> None:
    for idx in range(start, min(end_inclusive + 1, len(chars))):
        if chars[idx] != "\n":
            chars[idx] = " "


def _find_enclosing_brace_span(
    code: str, delim: Dict[int, int], pos: int
) -> Optional[Tuple[int, int]]:
    best: Optional[Tuple[int, int]] = None
    for open_idx, close_idx in delim.items():
        if code[open_idx] == "{" and open_idx < pos < close_idx:
            if best is None or (close_idx - open_idx) < (best[1] - best[0]):
                best = (open_idx, close_idx)
    return best


def mask_test_items(code: str) -> str:
    """Replace #[cfg(test)] / #[test] annotated items (and #![cfg(test)] scopes) with spaces."""
    delim = build_delim_map(code)
    n = len(code)
    chars = list(code)

    # Check crate/file-level or module-level #![cfg(test)]
    for m in re.finditer(r"#!\s*\[", code):
        open_b = m.end() - 1
        close_b = delim.get(open_b)
        if close_b is not None:
            inner = code[open_b + 1 : close_b]
            s = "".join(inner.split())
            if s.startswith("cfg(") and s.endswith(")") and _cfg_expr_requires_test(s[4:-1]):
                enclosing = _find_enclosing_brace_span(code, delim, m.start())
                if enclosing is None:
                    return "".join("\n" if ch == "\n" else " " for ch in code)
                _blank_span(chars, enclosing[0] + 1, enclosing[1] - 1)

    i = 0
    while i < n:
        if chars[i] == "#" and i + 1 < n:
            j = i + 1
            while j < n and chars[j].isspace():
                j += 1
            if j < n and chars[j] == "[":
                close_b = delim.get(j)
                if close_b is not None:
                    inner = code[j + 1 : close_b]
                    if _is_test_attribute(inner):
                        end_pos = _find_annotated_item_end(code, delim, close_b + 1)
                        _blank_span(chars, i, end_pos)
                        i = end_pos + 1
                        continue
                    i = close_b + 1
                    continue
        i += 1
    return "".join(chars)


RUST_ITEM_KEYWORDS = {
    "fn",
    "async",
    "unsafe",
    "const",
    "extern",
    "default",
    "struct",
    "enum",
    "union",
    "trait",
    "impl",
    "mod",
    "type",
    "static",
    "use",
    "macro_rules",
}


def _peek_item_keyword(code: str, delim: Dict[int, int], start: int) -> Optional[str]:
    """Skip chained #[...] attributes and optional pub(...) visibility, then return next identifier."""
    n = len(code)
    i = start
    while i < n:
        while i < n and code[i].isspace():
            i += 1
        if i >= n:
            return None
        if code[i] == "#":
            j = i + 1
            while j < n and code[j].isspace():
                j += 1
            if j < n and code[j] == "[" and j in delim:
                i = delim[j] + 1
                continue
            return None
        if _is_ident_char(code[i]):
            end_w = i
            while end_w < n and _is_ident_char(code[end_w]):
                end_w += 1
            word = code[i:end_w]
            if word == "pub":
                k = _skip_ws(code, end_w)
                if k < n and code[k] == "(" and k in delim:
                    i = delim[k] + 1
                else:
                    i = k
                continue
            return word
        return None
    return None


def _find_annotated_item_end(code: str, delim: Dict[int, int], start: int) -> int:
    """Find the inclusive end offset of the Rust item, field, variant, or statement after #[...]."""
    n = len(code)
    kw = _peek_item_keyword(code, delim, start)
    is_top_item = kw in RUST_ITEM_KEYWORDS

    i = start
    while i < n:
        ch = code[i]
        if ch.isspace():
            i += 1
            continue
        # Chained attribute #[...]
        if ch == "#":
            j = i + 1
            while j < n and code[j].isspace():
                j += 1
            if j < n and code[j] == "[" and j in delim:
                i = delim[j] + 1
                continue
        if ch in ("(", "[") and i in delim:
            i = delim[i] + 1
            continue
        if ch == "<":
            nxt = _skip_angle_generics(code, i)
            if nxt != i:
                i = nxt
                continue
        if ch == "{":
            close_brace = delim.get(i, n - 1)
            if is_top_item:
                return close_brace
            # Braced enum variant `Variant { ... },` or block expression: consume the braces
            # and keep going to consume any trailing comma/semicolon if present.
            after = _skip_ws(code, close_brace + 1)
            if after < n and code[after] in (",", ";"):
                return after
            return close_brace
        if ch == ";":
            return i
        if not is_top_item:
            if ch == ",":
                return i
            if ch == "}":
                # Closing brace of enclosing struct/enum/block without trailing comma
                return max(start, i - 1)
        i += 1
    return n - 1


def is_suppressed(lexed: LexedFile, line: int, rule_id: str) -> bool:
    """Check PERF-ALLOW(<rule>): <reason> on finding line or immediately preceding line."""
    if rule_id in lexed.suppressions.get(line, ()):
        return True
    prev = line - 1
    if prev >= 1 and rule_id in lexed.suppressions.get(prev, ()):
        return True
    return False


def is_skipped_file(rel_posix: str) -> bool:
    if rel_posix in SKIP_EXACT_PATHS:
        return True
    parts = rel_posix.split("/")
    if "tests" in parts:
        return True
    name = parts[-1]
    if name in SKIP_EXACT_NAMES:
        return True
    if any(name.endswith(sfx) for sfx in SKIP_SUFFIXES):
        return True
    return False


def is_hot_module(rel_posix: str) -> bool:
    return rel_posix in HOT_MODULE_ROOT_FILES or any(
        rel_posix.startswith(prefix) for prefix in HOT_MODULE_PREFIXES
    )


def _skip_ws(code: str, idx: int) -> int:
    n = len(code)
    while idx < n and code[idx].isspace():
        idx += 1
    return idx


def _skip_angle_generics(code: str, idx: int) -> int:
    """If code[idx] == '<', skip matching '<...>' (handling '->' safely)."""
    n = len(code)
    if idx >= n or code[idx] != "<":
        return idx
    depth = 0
    i = idx
    while i < n:
        ch = code[i]
        if ch == "<":
            depth += 1
        elif ch == ">":
            if i > 0 and code[i - 1] == "-":
                i += 1
                continue
            depth -= 1
            if depth == 0:
                return i + 1
        elif ch in ("{", ";"):
            return idx
        i += 1
    return idx


def _is_impl_for_keyword(code: str, for_start: int) -> bool:
    """Return True if `for` at for_start belongs to `impl ... for ...`."""
    # Walk backwards to nearest '{', '}', or ';' at relative depth 0
    depth = 0
    i = for_start - 1
    while i >= 0:
        ch = code[i]
        if ch in (")", "]", ">"):
            if ch == ">" and i > 0 and code[i - 1] == "-":
                i -= 1
                continue
            depth += 1
        elif ch in ("(", "[", "<"):
            if depth > 0:
                depth -= 1
            else:
                break
        elif depth == 0 and ch in ("{", "}", ";"):
            break
        i -= 1
    prefix = code[i + 1 : for_start]
    return bool(re.search(r"\bimpl\b", prefix))


def find_loop_spans(code: str, delim: Dict[int, int]) -> List[Tuple[int, int]]:
    """Return (open_brace, close_brace) spans for all `for`, `while`, and `loop` blocks."""
    spans: List[Tuple[int, int]] = []
    n = len(code)

    for m in re.finditer(r"(?<![.\w:])\b(for|while|loop)\b", code):
        kw = m.group(1)
        kw_start = m.start(1)
        pos = _skip_ws(code, m.end(1))
        if pos >= n:
            continue

        if kw == "loop":
            if code[pos] == "{" and pos in delim:
                spans.append((pos, delim[pos]))
            continue

        if kw == "for":
            # Skip HRTB `for<'a>` and `impl Trait for Type`
            if code[pos] == "<":
                continue
            if _is_impl_for_keyword(code, kw_start):
                continue
            # Scan until `in` keyword at depth 0, then find loop body `{`
            i = pos
            saw_in = False
            while i < n:
                ch = code[i]
                if ch in ("(", "[") and i in delim:
                    i = delim[i] + 1
                    continue
                if ch == "{":
                    if saw_in:
                        if i in delim:
                            spans.append((i, delim[i]))
                        break
                    # Destructuring struct pattern before `in`: `for Item { v } in items { ... }`
                    if i in delim:
                        i = delim[i] + 1
                        continue
                    break
                if ch == ";":
                    break
                if (
                    not saw_in
                    and code.startswith("in", i)
                    and (i == 0 or not _is_ident_char(code[i - 1]))
                    and (i + 2 >= n or not _is_ident_char(code[i + 2]))
                ):
                    saw_in = True
                    i += 2
                    continue
                i += 1
            continue

        if kw == "while":
            # For `while let Pat { ... } = expr { ... }`, pass `=` before matching body `{`.
            i = pos
            is_while_let = (
                code.startswith("let", i)
                and (i + 3 >= n or not _is_ident_char(code[i + 3]))
            )
            saw_eq = not is_while_let
            while i < n:
                ch = code[i]
                if ch in ("(", "[") and i in delim:
                    i = delim[i] + 1
                    continue
                if ch == "{":
                    if saw_eq and i in delim:
                        spans.append((i, delim[i]))
                        break
                    if i in delim:
                        i = delim[i] + 1
                        continue
                if ch == ";":
                    break
                if not saw_eq and ch == "=" and (i + 1 >= n or code[i + 1] != "="):
                    saw_eq = True
                i += 1

    return spans


@dataclasses.dataclass(frozen=True)
class FnSpan:
    name: str
    fn_start: int
    body_start: int
    body_end: int
    is_async: bool
    is_cold: bool


def _collect_preceding_attrs(code: str, delim: Dict[int, int], item_start: int) -> Tuple[List[str], bool]:
    """Scan backwards from item_start over modifiers and #[...] attributes.

    Returns (list of attribute interiors, saw_async).
    """
    # Build reverse map for ']' -> '['
    close_to_open: Dict[int, int] = {v: k for k, v in delim.items() if code[k] == "["}
    paren_close_to_open: Dict[int, int] = {v: k for k, v in delim.items() if code[k] == "("}

    attrs: List[str] = []
    saw_async = False
    i = item_start - 1
    while i >= 0:
        while i >= 0 and code[i].isspace():
            i -= 1
        if i < 0:
            break
        if code[i] == "]":
            open_b = close_to_open.get(i)
            if open_b is None:
                break
            j = open_b - 1
            while j >= 0 and code[j].isspace():
                j -= 1
            if j >= 0 and code[j] == "#":
                attrs.append(code[open_b + 1 : i])
                i = j - 1
                continue
            break
        if code[i] == ")":
            # Handles `pub(crate)`, `pub(super)`, `pub(in ...)`
            open_p = paren_close_to_open.get(i)
            if open_p is None:
                break
            i = open_p - 1
            continue
        if _is_ident_char(code[i]):
            end_w = i + 1
            while i >= 0 and _is_ident_char(code[i]):
                i -= 1
            word = code[i + 1 : end_w]
            if word == "async":
                saw_async = True
                continue
            if word in ("pub", "unsafe", "const", "extern", "default"):
                continue
            break
        break
    return attrs, saw_async


def _has_cold_attr(attrs: Sequence[str]) -> bool:
    for attr in attrs:
        if "".join(attr.split()) == "cold":
            return True
    return False


def _has_repr_c_attr(attrs: Sequence[str]) -> bool:
    for attr in attrs:
        s = "".join(attr.split())
        if s.startswith("repr(") and s.endswith(")"):
            inner = s[5:-1]
            if "C" in _split_top_level_commas(inner):
                return True
    return False


def find_fn_spans(code: str, delim: Dict[int, int]) -> List[FnSpan]:
    """Return all function definitions with bodies."""
    fns: List[FnSpan] = []
    n = len(code)
    for m in re.finditer(r"(?<![.\w:])\bfn\s+([A-Za-z_][A-Za-z0-9_]*)", code):
        fn_kw_start = m.start()
        fn_name = m.group(1)
        pos = _skip_ws(code, m.end())
        if pos < n and code[pos] == "<":
            pos = _skip_angle_generics(code, pos)
            pos = _skip_ws(code, pos)
        if pos >= n or code[pos] != "(" or pos not in delim:
            continue
        i = delim[pos] + 1
        body_start: Optional[int] = None
        while i < n:
            ch = code[i]
            if ch in ("(", "[") and i in delim:
                i = delim[i] + 1
                continue
            if ch == "{":
                body_start = i
                break
            if ch == ";":
                break
            i += 1
        if body_start is None or body_start not in delim:
            continue
        attrs, is_async = _collect_preceding_attrs(code, delim, fn_kw_start)
        fns.append(
            FnSpan(
                name=fn_name,
                fn_start=fn_kw_start,
                body_start=body_start,
                body_end=delim[body_start],
                is_async=is_async,
                is_cold=_has_cold_attr(attrs),
            )
        )
    return fns


def _offset_in_ranges(offset: int, ranges: Sequence[Tuple[int, int]]) -> bool:
    for start, end in ranges:
        if start <= offset <= end:
            return True
    return False


# --- Individual rule checks ---

OFFLOAD_CALL_RE = re.compile(
    r"(?:"
    r"\b(?:spawn_blocking|run_blocking|block_in_place)"
    r"|\bcpu_pool::[A-Za-z_][A-Za-z0-9_]*"
    r")\s*\("
)

STD_FS_BLOCKING_FNS = {
    "read",
    "read_to_string",
    "write",
    "remove_file",
    "remove_dir",
    "remove_dir_all",
    "create_dir",
    "create_dir_all",
    "read_dir",
    "copy",
    "rename",
    "hard_link",
    "metadata",
    "symlink_metadata",
    "set_permissions",
    "canonicalize",
    "read_link",
    "soft_link",
}

STD_FS_NON_BLOCKING_ALWAYS = {
    "Metadata",
    "Permissions",
    "DirEntry",
    "FileType",
    "ReadDir",
}

STD_FS_TYPE_ONLY_WITHOUT_CALL = {
    "File",
    "OpenOptions",
}

BLOCKING_IN_ASYNC_RE = re.compile(
    r"(?P<stdfs>\bstd::fs::(?P<fsitem>[A-Za-z_][A-Za-z0-9_]*))"
    r"|(?P<sync>\.(?:sync_all|sync_data)\s*\(\s*\))"
    r"|(?P<sleep>\bstd::thread::sleep\s*\()"
)


def _extract_imported_blocking_symbols(
    code: str,
) -> Tuple[Set[str], Set[str], Set[str], Set[str], Set[str]]:
    """Extract (fs_module_aliases, bare_fs_fns, fs_type_aliases, thread_module_aliases, bare_sleep_fns)."""
    fs_aliases: Set[str] = set()
    bare_fs_fns: Set[str] = set()
    fs_type_aliases: Set[str] = set()
    thread_aliases: Set[str] = set()
    bare_sleep_fns: Set[str] = set()

    # `use std::fs;` or `use std::fs as myfs;`
    for m in re.finditer(r"\buse\s+(?:::)?std::fs(?:\s+as\s+([A-Za-z_][A-Za-z0-9_]*))?\s*;", code):
        fs_aliases.add(m.group(1) or "fs")

    # `use std::{..., fs, ...};` or `use std::{..., fs::{...}, ...};`
    for m in re.finditer(r"\buse\s+(?:::)?std::\{([^;{}]*(?:\{[^;{}]*\}[^;{}]*)*)\}\s*;", code):
        inner = m.group(1)
        for part in _split_top_level_commas(inner):
            p = part.strip()
            if p == "fs":
                fs_aliases.add("fs")
            elif p.startswith("fs as "):
                alias = p[6:].strip()
                if alias:
                    fs_aliases.add(alias)
            elif p.startswith("fs::{") and p.endswith("}"):
                for item in _split_top_level_commas(p[5:-1]):
                    _record_fs_use_item(item, fs_aliases, bare_fs_fns, fs_type_aliases)
            elif p.startswith("fs::"):
                _record_fs_use_item(p[4:], fs_aliases, bare_fs_fns, fs_type_aliases)
            elif p == "thread":
                thread_aliases.add("thread")
            elif p.startswith("thread as "):
                alias = p[10:].strip()
                if alias:
                    thread_aliases.add(alias)
            elif p.startswith("thread::sleep"):
                _record_sleep_use_item(p[8:], bare_sleep_fns)
            elif p.startswith("thread::{") and p.endswith("}"):
                for item in _split_top_level_commas(p[9:-1]):
                    it = item.strip()
                    if it == "self":
                        thread_aliases.add("thread")
                    elif it.startswith("self as "):
                        thread_aliases.add(it[8:].strip())
                    else:
                        _record_sleep_use_item(it, bare_sleep_fns)

    # `use std::fs::{...};`
    for m in re.finditer(r"\buse\s+(?:::)?std::fs::\{([^}]*)\}\s*;", code):
        for item in _split_top_level_commas(m.group(1)):
            _record_fs_use_item(item, fs_aliases, bare_fs_fns, fs_type_aliases)

    # `use std::fs::item [as alias];`
    for m in re.finditer(
        r"\buse\s+(?:::)?std::fs::([A-Za-z_][A-Za-z0-9_]*(?:\s+as\s+[A-Za-z_][A-Za-z0-9_]*)?)\s*;",
        code,
    ):
        _record_fs_use_item(m.group(1), fs_aliases, bare_fs_fns, fs_type_aliases)

    # `use std::thread;` / `use std::thread as ...;` / `use std::thread::sleep [as ...];`
    for m in re.finditer(r"\buse\s+(?:::)?std::thread(?:\s+as\s+([A-Za-z_][A-Za-z0-9_]*))?\s*;", code):
        thread_aliases.add(m.group(1) or "thread")
    for m in re.finditer(r"\buse\s+(?:::)?std::thread::\{([^}]*)\}\s*;", code):
        for item in _split_top_level_commas(m.group(1)):
            it = item.strip()
            if it == "self":
                thread_aliases.add("thread")
            elif it.startswith("self as "):
                thread_aliases.add(it[8:].strip())
            else:
                _record_sleep_use_item(it, bare_sleep_fns)
    for m in re.finditer(
        r"\buse\s+(?:::)?std::thread::(sleep(?:\s+as\s+[A-Za-z_][A-Za-z0-9_]*)?)\s*;",
        code,
    ):
        _record_sleep_use_item(m.group(1), bare_sleep_fns)

    return fs_aliases, bare_fs_fns, fs_type_aliases, thread_aliases, bare_sleep_fns


def _record_sleep_use_item(item: str, bare_sleep_fns: Set[str]) -> None:
    parts = item.strip().split()
    if len(parts) == 1 and parts[0] == "sleep":
        bare_sleep_fns.add("sleep")
    elif len(parts) == 3 and parts[0] == "sleep" and parts[1] == "as":
        bare_sleep_fns.add(parts[2])


def _record_fs_use_item(
    item: str, fs_aliases: Set[str], bare_fs_fns: Set[str], fs_type_aliases: Set[str]
) -> None:
    it = item.strip()
    if it == "self":
        fs_aliases.add("fs")
    elif it.startswith("self as "):
        alias = it[8:].strip()
        if alias:
            fs_aliases.add(alias)
    else:
        parts = it.split()
        if len(parts) == 1:
            if parts[0] in STD_FS_BLOCKING_FNS:
                bare_fs_fns.add(parts[0])
            elif parts[0] in STD_FS_TYPE_ONLY_WITHOUT_CALL:
                fs_type_aliases.add(parts[0])
        elif len(parts) == 3 and parts[1] == "as":
            if parts[0] in STD_FS_BLOCKING_FNS:
                bare_fs_fns.add(parts[2])
            elif parts[0] in STD_FS_TYPE_ONLY_WITHOUT_CALL:
                fs_type_aliases.add(parts[2])


def _match_closure_at(
    code: str, delim: Dict[int, int], start: int, limit: int
) -> Optional[Tuple[int, int]]:
    """If a Rust closure starts at `start` (optional `move`, then `||` or `|...|`), return its body span."""
    i = _skip_ws(code, start)
    if i >= limit:
        return None
    if (
        code.startswith("move", i)
        and (i + 4 >= limit or not _is_ident_char(code[i + 4]))
    ):
        i = _skip_ws(code, i + 4)
    if i >= limit or code[i] != "|":
        return None
    if i + 1 < limit and code[i + 1] == "|":
        body_start = i + 2
    else:
        j = i + 1
        param_close = None
        while j < limit:
            if code[j] in ("(", "[", "{") and j in delim:
                j = delim[j] + 1
                continue
            if code[j] == "|":
                param_close = j
                break
            j += 1
        if param_close is None:
            return None
        body_start = param_close + 1

    b = _skip_ws(code, body_start)
    if b + 1 < limit and code[b : b + 2] == "->":
        b += 2
        while b < limit and code[b] != "{":
            if code[b] in ("(", "[") and b in delim:
                b = delim[b] + 1
                continue
            b += 1

    if b < limit and code[b] == "{" and b in delim:
        return (body_start, min(delim[b], limit))

    j = b
    while j < limit:
        if code[j] in ("(", "[", "{") and j in delim:
            j = delim[j] + 1
            continue
        if code[j] in (",", "}", ";"):
            break
        j += 1
    return (body_start, j)


def _find_offload_closure_body_spans(
    code: str, delim: Dict[int, int], open_p: int, close_p: int
) -> List[Tuple[int, int]]:
    """Return ONLY the offloaded closure body span passed to `spawn_blocking(...)` / `cpu_pool::*(...)`.

    Avoids exempting eager expressions or iterator closures (e.g. `.map(|x| std::fs::read(x))`)
    evaluated before constructing the offloaded closure.
    """
    spans: List[Tuple[int, int]] = []
    # Split top-level arguments inside `(open_p..close_p)`
    arg_ranges: List[Tuple[int, int]] = []
    arg_start = open_p + 1
    i = open_p + 1
    while i < close_p:
        ch = code[i]
        if ch in ("(", "[", "{") and i in delim:
            i = delim[i] + 1
            continue
        if ch == "<":
            nxt = _skip_angle_generics(code, i)
            if nxt != i:
                i = nxt
                continue
        if ch == ",":
            arg_ranges.append((arg_start, i))
            arg_start = i + 1
        i += 1
    arg_ranges.append((arg_start, close_p))

    for a_start, a_end in arg_ranges:
        pos = _skip_ws(code, a_start)
        if pos >= a_end:
            continue
        # Direct closure argument: `spawn_blocking(move || ...)`
        direct = _match_closure_at(code, delim, pos, a_end)
        if direct is not None:
            spans.append(direct)
            continue
        # Block expression returning a tail closure: `spawn_blocking({ let p = ...; move || ... })`
        if code[pos] == "{" and pos in delim and delim[pos] <= a_end:
            blk_close = delim[pos]
            # Find start of the last statement/tail expression at depth 0 inside `{ ... }`
            tail_start = pos + 1
            k = pos + 1
            while k < blk_close:
                ch = code[k]
                if ch in ("(", "[", "{") and k in delim:
                    k = delim[k] + 1
                    continue
                if ch == ";":
                    tail_start = k + 1
                k += 1
            tail_closure = _match_closure_at(code, delim, tail_start, blk_close)
            if tail_closure is not None:
                spans.append(tail_closure)
    return spans


def check_tokio_builder_uncapped(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    n = len(code)
    # Build enclosing brace lookup
    brace_pairs = sorted((k, v) for k, v in delim.items() if code[k] == "{")

    for m in re.finditer(r"\bBuilder::new_multi_thread\s*\(\s*\)", code):
        pos = m.start()
        # Find enclosing statement end (';' at current brace depth)
        i = m.end()
        stmt_end = n
        while i < n:
            ch = code[i]
            if ch in ("(", "[", "{") and i in delim:
                i = delim[i] + 1
                continue
            if ch in (";", "}"):
                stmt_end = i
                break
            i += 1
        stmt = code[pos:stmt_end]
        has_worker = ".worker_threads(" in re.sub(r"\s+", "", stmt)
        has_blocking = ".max_blocking_threads(" in re.sub(r"\s+", "", stmt)
        if has_worker and has_blocking:
            continue

        # Also handle `let mut b = Builder::new_multi_thread(); b.worker_threads(...); b.max_blocking_threads(...);`
        innermost_block: Optional[Tuple[int, int]] = None
        for b_start, b_end in brace_pairs:
            if b_start < pos < b_end:
                if innermost_block is None or (b_end - b_start) < (
                    innermost_block[1] - innermost_block[0]
                ):
                    innermost_block = (b_start, b_end)

        if innermost_block is not None:
            b_start, b_end = innermost_block
            # Look backwards in current statement for `let [mut] <var> =`
            line_back_start = max(b_start, code.rfind(";", b_start, pos) + 1)
            assign_m = re.search(
                r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]+)?=",
                code[line_back_start:pos],
            )
            if assign_m:
                var = re.escape(assign_m.group(1))
                # Inspect statements in the enclosing block after the builder creation statement,
                # stopping at any statement that calls `.build(` on `var` (including chained
                # `b.enable_all().build()`) or rebinds `var`.
                scan_pos = stmt_end + 1 if stmt_end < b_end else b_end
                while scan_pos < b_end:
                    # Find end of next statement at this block depth
                    s_end = scan_pos
                    while s_end < b_end:
                        ch = code[s_end]
                        if ch in ("(", "[", "{") and s_end in delim:
                            s_end = delim[s_end] + 1
                            continue
                        if ch == ";":
                            break
                        s_end += 1
                    sub = code[scan_pos:s_end]
                    if re.search(rf"\blet\s+(?:mut\s+)?{var}\b", sub) or re.search(
                        rf"(?<![=!<>])\b{var}\s*=(?!=)", sub
                    ):
                        break
                    if re.search(rf"\b{var}\b", sub):
                        # If `.build(` appears in this statement, only credit setters before it
                        build_m = re.search(r"\.\s*build\s*\(", sub)
                        check_slice = sub[: build_m.start()] if build_m else sub
                        compact = re.sub(r"\s+", "", check_slice)
                        if not has_worker and ".worker_threads(" in compact:
                            has_worker = True
                        if not has_blocking and ".max_blocking_threads(" in compact:
                            has_blocking = True
                        if build_m is not None:
                            break
                    scan_pos = s_end + 1

        if not (has_worker and has_blocking):
            missing = []
            if not has_worker:
                missing.append(".worker_threads(...)")
            if not has_blocking:
                missing.append(".max_blocking_threads(...)")
            hits.append(
                (
                    offset_to_line(line_starts, pos),
                    f"Builder::new_multi_thread() missing {' and '.join(missing)}",
                )
            )
    return hits


def _async_bodies(
    code: str, delim: Dict[int, int], fns: Sequence[FnSpan]
) -> Dict[FnSpan, List[Tuple[int, int]]]:
    """Map each async body to the nested function ranges it should skip."""
    candidates = [fn for fn in fns if fn.is_async]
    for match in re.finditer(r"(?<![.\w:#])async\b(?:\s+move\b)?\s*\{", code):
        start = match.end() - 1
        if start in delim:
            candidates.append(
                FnSpan("", match.start(), start, delim[start], is_async=True, is_cold=False)
            )

    # Walk the brace nesting once. An enclosing async body already covers
    # nested blocks, but a nested function has its own offload context.
    bodies: Dict[FnSpan, List[Tuple[int, int]]] = {}
    parents: List[FnSpan] = []
    for body in sorted(candidates, key=lambda span: span.body_start):
        while parents and parents[-1].body_end < body.body_start:
            parents.pop()
        if parents:
            if not body.name:
                continue
            bodies[parents[-1]].append((body.body_start, body.body_end))
        bodies[body] = []
        parents.append(body)
    return bodies


def check_blocking_io_in_async(
    code: str, delim: Dict[int, int], fns: Sequence[FnSpan], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    fs_aliases, bare_fs_fns, fs_type_aliases, thread_aliases, bare_sleep_fns = (
        _extract_imported_blocking_symbols(code)
    )

    # Build dynamic matcher for imported fs/thread blocking calls in addition to fully qualified ones
    extra_parts: List[str] = []
    if fs_aliases:
        alias_alt = "|".join(re.escape(a) for a in sorted(fs_aliases))
        extra_parts.append(
            rf"(?P<aliasfs>(?<![.\w:])(?:{alias_alt})::(?P<aliasfsitem>[A-Za-z_][A-Za-z0-9_]*))"
        )
    if fs_type_aliases:
        type_alt = "|".join(re.escape(a) for a in sorted(fs_type_aliases))
        extra_parts.append(
            rf"(?P<fstype>(?<![.\w:])(?:{type_alt})::[A-Za-z_][A-Za-z0-9_]*\s*\()"
        )
    if bare_fs_fns:
        fn_alt = "|".join(re.escape(f) for f in sorted(bare_fs_fns))
        extra_parts.append(rf"(?P<barefs>(?<![.\w:])(?:{fn_alt})\s*\()")
    if thread_aliases:
        t_alt = "|".join(re.escape(a) for a in sorted(thread_aliases))
        extra_parts.append(rf"(?P<aliassleep>(?<![.\w:])(?:{t_alt})::sleep\s*\()")
    if bare_sleep_fns:
        s_alt = "|".join(re.escape(s) for s in sorted(bare_sleep_fns))
        extra_parts.append(rf"(?P<baresleep>(?<![.\w:])(?:{s_alt})\s*\()")
    extra_re = re.compile("|".join(extra_parts)) if extra_parts else None

    for fn, inner_async_ranges in _async_bodies(code, delim, fns).items():
        context = f"async fn {fn.name}" if fn.name else "async block"
        body = code[fn.body_start : fn.body_end + 1]
        # Exclude only the closure body inside offload calls: spawn_blocking(...),
        # run_blocking(...), block_in_place(...), cpu_pool::*(...)
        offload_ranges: List[Tuple[int, int]] = []
        for om in OFFLOAD_CALL_RE.finditer(body):
            open_p = fn.body_start + om.end() - 1
            close_p = delim.get(open_p)
            if close_p is not None:
                offload_ranges.extend(
                    _find_offload_closure_body_spans(code, delim, open_p, close_p)
                )

        seen_offsets: Set[int] = set()

        def _is_use_stmt(abs_pos: int) -> bool:
            stmt_prev = max(fn.body_start, code.rfind(";", fn.body_start, abs_pos) + 1)
            prefix = code[stmt_prev:abs_pos]
            return bool(re.search(r"\buse\s+$", prefix) or re.search(r"\buse\s+[^;]*$", prefix))

        for bm in BLOCKING_IN_ASYNC_RE.finditer(body):
            abs_pos = fn.body_start + bm.start()
            abs_end = fn.body_start + bm.end()
            if _offset_in_ranges(abs_pos, offload_ranges):
                continue
            if _offset_in_ranges(abs_pos, inner_async_ranges):
                continue

            if bm.group("stdfs"):
                if _is_use_stmt(abs_pos):
                    continue
                fs_item = bm.group("fsitem")
                if fs_item in STD_FS_NON_BLOCKING_ALWAYS:
                    continue
                after = _skip_ws(code, abs_end)
                if fs_item in STD_FS_TYPE_ONLY_WITHOUT_CALL and not code.startswith("::", after):
                    continue
                seen_offsets.add(abs_pos)
                hits.append(
                    (
                        offset_to_line(line_starts, abs_pos),
                        f"blocking `{bm.group(0)}` directly in `{context}`; offload via cpu_pool or spawn_blocking",
                    )
                )
            elif bm.group("sync"):
                after = _skip_ws(code, abs_end)
                if re.match(r"\.\s*await\b", code[after : after + 16]):
                    continue
                seen_offsets.add(abs_pos)
                hits.append(
                    (
                        offset_to_line(line_starts, abs_pos),
                        f"blocking `{bm.group(0).strip()}` directly in `{context}`; offload via spawn_blocking",
                    )
                )
            elif bm.group("sleep"):
                seen_offsets.add(abs_pos)
                hits.append(
                    (
                        offset_to_line(line_starts, abs_pos),
                        f"blocking `std::thread::sleep` directly in `{context}`; use tokio::time::sleep or offload",
                    )
                )

        if extra_re is not None:
            for em in extra_re.finditer(body):
                abs_pos = fn.body_start + em.start()
                abs_end = fn.body_start + em.end()
                if abs_pos in seen_offsets:
                    continue
                if _offset_in_ranges(abs_pos, offload_ranges):
                    continue
                if _offset_in_ranges(abs_pos, inner_async_ranges):
                    continue
                if _is_use_stmt(abs_pos):
                    continue
                gd = em.groupdict()
                if gd.get("aliasfs"):
                    fs_item = gd["aliasfsitem"]
                    if fs_item in STD_FS_NON_BLOCKING_ALWAYS:
                        continue
                    after = _skip_ws(code, abs_end)
                    if fs_item in STD_FS_TYPE_ONLY_WITHOUT_CALL and not code.startswith("::", after):
                        continue
                    # If followed by `.await`, it's tokio::fs (not std::fs)
                    # Check only known blocking items or File::/OpenOptions:: calls
                    if fs_item not in STD_FS_BLOCKING_FNS and fs_item not in STD_FS_TYPE_ONLY_WITHOUT_CALL:
                        continue
                    # Skip if awaited (`fs::read_dir(...).await` from shadowed tokio::fs)
                    if after < len(code) and code[after] == "(" and after in delim:
                        post_call = _skip_ws(code, delim[after] + 1)
                        if re.match(r"\.\s*await\b", code[post_call : post_call + 16]):
                            continue
                    hits.append(
                        (
                            offset_to_line(line_starts, abs_pos),
                            f"blocking `{em.group(0)}` (imported from std::fs) directly in `{context}`; offload via cpu_pool or spawn_blocking",
                        )
                    )
                elif gd.get("fstype"):
                    open_p = abs_end - 1
                    if open_p in delim:
                        post_call = _skip_ws(code, delim[open_p] + 1)
                        if re.match(r"\.\s*await\b", code[post_call : post_call + 16]):
                            continue
                    hits.append(
                        (
                            offset_to_line(line_starts, abs_pos),
                            f"blocking `{em.group(0).rstrip('(').strip()}` (imported from std::fs) directly in `{context}`; offload via cpu_pool or spawn_blocking",
                        )
                    )
                elif gd.get("barefs"):
                    # Skip if awaited (e.g. local async helper)
                    open_p = abs_end - 1
                    if open_p in delim:
                        post_call = _skip_ws(code, delim[open_p] + 1)
                        if re.match(r"\.\s*await\b", code[post_call : post_call + 16]):
                            continue
                    hits.append(
                        (
                            offset_to_line(line_starts, abs_pos),
                            f"blocking `{em.group(0).rstrip('(').strip()}` (imported from std::fs) directly in `{context}`; offload via cpu_pool or spawn_blocking",
                        )
                    )
                elif gd.get("aliassleep") or gd.get("baresleep"):
                    open_p = abs_end - 1
                    if open_p in delim:
                        post_call = _skip_ws(code, delim[open_p] + 1)
                        if re.match(r"\.\s*await\b", code[post_call : post_call + 16]):
                            continue
                    hits.append(
                        (
                            offset_to_line(line_starts, abs_pos),
                            f"blocking `{em.group(0).rstrip('(').strip()}` (imported from std::thread) directly in `{context}`; use tokio::time::sleep or offload",
                        )
                    )
    return hits


# Match simple receivers only. A following ?, error handler or conversion
# means the result is not directly discarded. Strings and comments are masked.
_SYNC_CALL = r"(?:[a-zA-Z_]\w*\s*\.\s*)+(sync_all|sync_data)\s*\(\s*\)(?:\s*\.\s*await)?"
DISCARDED_SYNC = (
    re.compile(r"\blet\s+_\s*=\s*" + _SYNC_CALL + r"\s*;"),
    re.compile(
        r"(?<![.\w:])(?:(?:(?:std|core)\s*::\s*)?mem\s*::\s*)?drop\s*\(\s*"
        + _SYNC_CALL + r"\s*,?\s*\)"
    ),
)


def check_ignored_durable_write(code: str, line_starts: List[int]) -> Iterable[Tuple[int, str]]:
    for pattern in DISCARDED_SYNC:
        for match in pattern.finditer(code):
            yield (
                offset_to_line(line_starts, match.start()),
                f"Discarded {match.group(1)}() result can hide a persistence failure",
            )


def _collect_deque_vars(region: str) -> Set[str]:
    deque_vars: Set[str] = set()
    for dm in re.finditer(
        r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=;]*\bVecDeque\b[^=;]*=\s*|[^=;]*=\s*(?:std::collections::)?VecDeque::)",
        region,
    ):
        deque_vars.add(dm.group(1))
    for dm in re.finditer(
        r"\b([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(?:&\s*(?:mut\s+)?)?(?:std::collections::)?VecDeque\b",
        region,
    ):
        deque_vars.add(dm.group(1))
    return deque_vars


def check_vec_front_shift(
    code: str, fns: Sequence[FnSpan], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    # Precompute per-function VecDeque variable names (signature + body) so a VecDeque in one
    # function cannot silence a real Vec front-shift in another function.
    fn_deques: List[Tuple[int, int, Set[str]]] = [
        (fn.fn_start, fn.body_end, _collect_deque_vars(code[fn.fn_start : fn.body_end + 1]))
        for fn in fns
    ]

    for m in re.finditer(r"\.(remove\s*\(\s*0\s*\)|insert\s*\(\s*0\s*,)", code):
        pos = m.start()
        end_recv = pos
        k = end_recv - 1
        while k >= 0 and code[k].isspace():
            k -= 1
        recv_end = k + 1
        while k >= 0 and _is_ident_char(code[k]):
            k -= 1
        recv = code[k + 1 : recv_end]

        if recv:
            if "deque" in recv.lower():
                continue
            # Find innermost enclosing function span
            enclosing_deques: Set[str] = set()
            best_len: Optional[int] = None
            for f_start, f_end, dvars in fn_deques:
                if f_start <= pos <= f_end:
                    span_len = f_end - f_start
                    if best_len is None or span_len < best_len:
                        best_len = span_len
                        enclosing_deques = dvars
            if recv in enclosing_deques:
                continue

        op = ".remove(0)" if m.group(1).startswith("remove") else ".insert(0, ...)"
        hits.append(
            (
                offset_to_line(line_starts, pos),
                f"O(N) front shift `{op}`; prefer VecDeque or swap_remove/reverse",
            )
        )
    return hits


HOT_LOOP_ALLOC_RE = re.compile(
    r"\.to_string\s*\(\s*\)"
    r"|\.to_owned\s*\(\s*\)"
    r"|\.to_vec\s*\(\s*\)"
    r"|\bformat!\s*[(\[{]"
    r"|\bVec::new\s*\(\s*\)"
)


def check_hot_loop_alloc(
    code: str, loop_spans: Sequence[Tuple[int, int]], line_starts: List[int]
) -> List[Tuple[int, str]]:
    if not loop_spans:
        return []
    hits: List[Tuple[int, str]] = []
    for m in HOT_LOOP_ALLOC_RE.finditer(code):
        if _offset_in_ranges(m.start(), loop_spans):
            token = re.sub(r"\s+", "", m.group(0))
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    f"allocation `{token}` inside loop in hot module; hoist or reuse buffer",
                )
            )
    return hits


def check_inline_error_format(
    code: str, delim: Dict[int, int], fns: Sequence[FnSpan], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen_lines: Set[int] = set()
    for fn in fns:
        if fn.is_cold:
            continue
        body = code[fn.body_start : fn.body_end + 1]
        # Skip inner #[cold] functions nested inside this function
        cold_inner = [
            (other.body_start, other.body_end)
            for other in fns
            if other is not fn
            and other.is_cold
            and fn.body_start < other.body_start
            and other.body_end < fn.body_end
        ]
        for m in re.finditer(r"(?:\bErr|\.ok_or_else)\s*\(", body):
            abs_start = fn.body_start + m.start()
            if _offset_in_ranges(abs_start, cold_inner):
                continue
            open_p = fn.body_start + m.end() - 1
            close_p = delim.get(open_p)
            if close_p is None:
                continue
            span = code[open_p + 1 : close_p]
            if re.search(r"\bformat!\s*[(\[{]", span):
                ln = offset_to_line(line_starts, abs_start)
                if ln not in seen_lines:
                    seen_lines.add(ln)
                    hits.append(
                        (
                            ln,
                            f"inline `format!` in error path of hot `fn {fn.name}`; move to `#[cold] #[inline(never)]` helper",
                        )
                    )
    return hits


def check_tokio_sync_lock(code: str, line_starts: List[int]) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen_lines: Set[int] = set()
    for m in re.finditer(r"\btokio::sync::(Mutex|RwLock)\b", code):
        ln = offset_to_line(line_starts, m.start())
        if ln not in seen_lines:
            seen_lines.add(ln)
            hits.append(
                (
                    ln,
                    f"`tokio::sync::{m.group(1)}` used; prefer sync lock (parking_lot/std) unless held across .await",
                )
            )
    for m in re.finditer(r"\buse\s+tokio::sync::\{([^}]*)\}", code):
        if re.search(r"\b(Mutex|RwLock)\b", m.group(1)):
            ln = offset_to_line(line_starts, m.start())
            if ln not in seen_lines:
                seen_lines.add(ln)
                hits.append(
                    (
                        ln,
                        "importing `tokio::sync::{Mutex|RwLock}`; prefer sync lock unless held across .await",
                    )
                )
    return hits


DETACH_NEARBY_RE = re.compile(
    r"\bcopy_from_slice\b"
    r"|\.to_vec\s*\("
    r"|\.copy_to_bytes\s*\("
    r"|\.to_owned\s*\("
    r"|\bVec::from\s*\("
    r"|\bdetach(?:_[A-Za-z0-9_]+)?\s*\("
)


def check_bytes_slice_retention(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    total_lines = len(line_starts)
    n = len(code)
    for m in re.finditer(r"\.(slice(?:_ref)?)\s*\(", code):
        method = m.group(1)
        open_p = m.end() - 1
        close_p = delim.get(open_p)
        if close_p is not None and method == "slice":
            # Bytes::slice takes a single Range argument; Arrow RecordBatch/Array::slice
            # takes 2 arguments (offset, length). Skip 2+ arg `.slice(a, b)` calls.
            args = _split_top_level_commas(code[open_p + 1 : close_p])
            if len(args) >= 2:
                continue
        ln = offset_to_line(line_starts, m.start())
        win_start_line = max(1, ln - 3)
        win_end_line = min(total_lines, ln + 3)
        start_off = line_starts[win_start_line - 1]
        end_off = line_starts[win_end_line] if win_end_line < total_lines else n
        if DETACH_NEARBY_RE.search(code[start_off:end_off]):
            continue
        hits.append(
            (
                ln,
                f"`.{method}(...)` in hot module may retain parent buffer; detach via Bytes::copy_from_slice or annotate PERF-ALLOW",
            )
        )
    return hits


def check_spawn_in_loop(
    code: str, loop_spans: Sequence[Tuple[int, int]], line_starts: List[int]
) -> List[Tuple[int, str]]:
    if not loop_spans:
        return []
    hits: List[Tuple[int, str]] = []
    for m in re.finditer(r"\btokio::spawn\s*\(", code):
        if _offset_in_ranges(m.start(), loop_spans):
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    "`tokio::spawn(...)` inside loop; bound concurrency (JoinSet/Semaphore/buffer_unordered)",
                )
            )
    return hits


def check_unbounded_os_thread_stack(code: str, line_starts: List[int]) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    for m in re.finditer(r"(?<![.\w:])(?:std::)?thread::spawn\s*\(", code):
        hits.append(
            (
                offset_to_line(line_starts, m.start()),
                "bare `thread::spawn(...)` uses default OS stack; use `thread::Builder::new().stack_size(...)`",
            )
        )
    return hits


FAST_TIMER_CALL_RE = re.compile(
    r"(?:tokio::time::|time::|(?<![.\w:]))(interval|sleep)\s*\("
)
SUBSEC_CALL_RE = re.compile(r"\bfrom_(millis|micros|nanos)\s*\(")
INT_LIT_RE = re.compile(r"^\s*([0-9][0-9_]*)(?:_?u(?:8|16|32|64|128|size))?\s*$")
SUBSEC_THRESHOLDS = {
    "millis": 1_000,
    "micros": 1_000_000,
    "nanos": 1_000_000_000,
}


def check_fast_polling_timer(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    for m in FAST_TIMER_CALL_RE.finditer(code):
        open_p = m.end() - 1
        close_p = delim.get(open_p)
        if close_p is None:
            continue
        arg = code[open_p + 1 : close_p]
        sm = SUBSEC_CALL_RE.search(arg)
        if not sm:
            continue
        unit = sm.group(1)
        sub_open = open_p + 1 + sm.end() - 1
        sub_close = delim.get(sub_open)
        if sub_close is None:
            continue
        inner = code[sub_open + 1 : sub_close]
        lit = INT_LIT_RE.match(inner)
        if lit:
            val = int(lit.group(1).replace("_", ""))
            if val < SUBSEC_THRESHOLDS[unit]:
                hits.append(
                    (
                        offset_to_line(line_starts, m.start()),
                        f"sub-second `{m.group(1)}(...from_{unit}({val}))` polling timer (<1s)",
                    )
                )
        elif unit in ("micros", "nanos"):
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    f"sub-second `{m.group(1)}(...from_{unit}(...))` polling timer",
                )
            )
    return hits


TRACING_MACRO_RE = re.compile(r"\btracing::(?:trace|debug|info|warn|error)!\s*([(\[{])")
PREFIX_DEBUG_SIGIL_RE = re.compile(r"(?:^|[(,=])\s*\?\s*[A-Za-z_]")
FMT_DEBUG_SPEC_RE = re.compile(r"\{[^{}]*\?\}")


def check_hot_debug_log_bloat(
    lexed: LexedFile, code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    str_starts = [s for s, _ in lexed.string_spans]
    for m in TRACING_MACRO_RE.finditer(code):
        open_d = m.end() - 1
        close_d = delim.get(open_d)
        if close_d is None:
            continue
        inner_code = code[open_d + 1 : close_d]
        flagged = bool(PREFIX_DEBUG_SIGIL_RE.search(inner_code))
        if not flagged:
            # Inspect ONLY real lexer-identified string literals inside the macro call
            idx = bisect.bisect_left(str_starts, open_d + 1)
            while idx < len(lexed.string_spans):
                s_start, s_end = lexed.string_spans[idx]
                if s_start >= close_d:
                    break
                if s_end <= close_d and FMT_DEBUG_SPEC_RE.search(lexed.orig[s_start:s_end]):
                    flagged = True
                    break
                idx += 1
        if flagged:
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    "tracing macro uses Debug formatting (`?` / `{:?}`) in hot module; prefer Display (`%`) or scalar fields",
                )
            )
    return hits


def check_std_hashmap_hot(code: str, line_starts: List[int]) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen_lines: Set[int] = set()
    for m in re.finditer(
        r"\bstd::collections::(?:(?:hash_map::)?HashMap|(?:hash_set::)?HashSet)\b",
        code,
    ):
        ln = offset_to_line(line_starts, m.start())
        if ln not in seen_lines:
            seen_lines.add(ln)
            hits.append(
                (
                    ln,
                    f"`{m.group(0)}` in hot module uses SipHash; prefer ahash/rustc_hash/foldhash",
                )
            )
    for m in re.finditer(r"\buse\s+std::collections::\{([^}]*)\}", code):
        if re.search(r"\b(HashMap|HashSet)\b", m.group(1)):
            ln = offset_to_line(line_starts, m.start())
            if ln not in seen_lines:
                seen_lines.add(ln)
                hits.append(
                    (
                        ln,
                        "importing `std::collections::{HashMap|HashSet}` in hot module; prefer fast hasher",
                    )
                )
    return hits


OPTION_INT_RE = re.compile(
    r"\b(?:(?:std|core)::option::)?Option\s*<\s*(u32|u64|usize|i32|i64)\s*>"
)

KNOWN_ALIGNMENTS: Dict[str, int] = {
    "u8": 1,
    "i8": 1,
    "bool": 1,
    "u16": 2,
    "i16": 2,
    "u32": 4,
    "i32": 4,
    "f32": 4,
    "char": 4,
    "AtomicU32": 4,
    "AtomicI32": 4,
    "NonZeroU32": 4,
    "NonZeroI32": 4,
    "u64": 8,
    "i64": 8,
    "f64": 8,
    "usize": 8,
    "isize": 8,
    "AtomicU64": 8,
    "AtomicI64": 8,
    "AtomicUsize": 8,
    "AtomicIsize": 8,
    "NonZeroU64": 8,
    "NonZeroI64": 8,
    "NonZeroUsize": 8,
    "NonZeroIsize": 8,
    "String": 8,
    "Bytes": 8,
    "u128": 16,
    "i128": 16,
}


def _estimate_align(type_str: str) -> Optional[int]:
    t = " ".join(type_str.split())
    if not t:
        return None
    if t.startswith(("*const ", "*mut ", "&")):
        return 8
    base = t.split("<", 1)[0].strip()
    if "::" in base:
        base = base.rsplit("::", 1)[-1]
    if base in ("Box", "Arc", "Rc", "Vec"):
        return 8
    return KNOWN_ALIGNMENTS.get(base)


def _strip_field_leading_attrs(field_text: str) -> Tuple[str, int]:
    """Strip leading #[...] attributes from a struct field; return (remainder, offset_delta)."""
    i = 0
    n = len(field_text)
    while i < n:
        while i < n and field_text[i].isspace():
            i += 1
        if i < n and field_text[i] == "#":
            j = i + 1
            while j < n and field_text[j].isspace():
                j += 1
            if j < n and field_text[j] == "[":
                depth = 1
                k = j + 1
                while k < n and depth > 0:
                    if field_text[k] == "[":
                        depth += 1
                    elif field_text[k] == "]":
                        depth -= 1
                    k += 1
                i = k
                continue
        break
    return field_text[i:], i


def _split_struct_fields_with_offsets(body: str, base_offset: int) -> List[Tuple[int, str, str]]:
    """Parse struct fields returning list of (abs_offset, field_name, field_type)."""
    fields: List[Tuple[int, str, str]] = []
    depth = 0
    start = 0
    chunks: List[Tuple[int, str]] = []
    for idx, ch in enumerate(body):
        if ch in "([{<":
            depth += 1
        elif ch in ")]}>":
            if ch == ">" and idx > 0 and body[idx - 1] == "-":
                continue
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            chunks.append((base_offset + start, body[start:idx]))
            start = idx + 1
    if start < len(body):
        chunks.append((base_offset + start, body[start:]))

    for chunk_off, chunk in chunks:
        stripped, delta = _strip_field_leading_attrs(chunk)
        if not stripped.strip():
            continue
        # Find top-level ':' separating field name and type (skip `pub(crate)` parens)
        colon_idx = -1
        d = 0
        for idx, ch in enumerate(stripped):
            if ch in "([{<":
                d += 1
            elif ch in ")]}>":
                d = max(0, d - 1)
            elif ch == ":" and d == 0:
                if idx + 1 < len(stripped) and stripped[idx + 1] == ":":
                    continue
                if idx > 0 and stripped[idx - 1] == ":":
                    continue
                colon_idx = idx
                break
        if colon_idx == -1:
            continue
        lhs = stripped[:colon_idx].strip()
        rhs = stripped[colon_idx + 1 :].strip()
        name_m = re.search(r"([A-Za-z_][A-Za-z0-9_]*)\s*$", lhs)
        if not name_m:
            continue
        fields.append((chunk_off + delta, name_m.group(1), rhs))
    return fields


def check_layout_niche_or_repr_c(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    n = len(code)
    for m in re.finditer(r"(?<![.\w:])\bstruct\s+([A-Za-z_][A-Za-z0-9_]*)", code):
        struct_start = m.start()
        struct_name = m.group(1)
        pos = _skip_ws(code, m.end())
        if pos < n and code[pos] == "<":
            pos = _skip_angle_generics(code, pos)
            pos = _skip_ws(code, pos)
        # Skip optional `where ...` clause until `{`, `(`, or `;`
        i = pos
        brace_open: Optional[int] = None
        while i < n:
            ch = code[i]
            if ch in ("(", "["):
                # Tuple struct `struct Foo(u32);` -> not a named-field struct
                break
            if ch == ";":
                break
            if ch == "{":
                brace_open = i
                break
            i += 1
        if brace_open is None or brace_open not in delim:
            continue
        brace_close = delim[brace_open]
        attrs, _ = _collect_preceding_attrs(code, delim, struct_start)
        is_repr_c = _has_repr_c_attr(attrs)

        body = code[brace_open + 1 : brace_close]
        fields = _split_struct_fields_with_offsets(body, brace_open + 1)
        struct_line = offset_to_line(line_starts, struct_start)

        bool_count = 0
        prev_align: Optional[int] = None
        prev_field: Optional[str] = None
        repr_c_flagged = False

        for f_off, f_name, f_type in fields:
            f_line = offset_to_line(line_starts, f_off)
            opt_m = OPTION_INT_RE.search(f_type)
            if opt_m:
                hits.append(
                    (
                        f_line,
                        f"struct `{struct_name}` field `{f_name}` uses `Option<{opt_m.group(1)}>` (no niche); consider NonZero or sentinel",
                    )
                )
            if "".join(f_type.split()) == "bool":
                bool_count += 1
            if is_repr_c and not repr_c_flagged:
                align = _estimate_align(f_type)
                if align is not None:
                    if prev_align is not None and align > prev_align:
                        repr_c_flagged = True
                        hits.append(
                            (
                                struct_line,
                                f"`#[repr(C)]` struct `{struct_name}` has misordered alignment (`{prev_field}` align {prev_align} before `{f_name}` align {align}); sort fields largest-align first",
                            )
                        )
                    prev_align = align
                    prev_field = f_name

        if bool_count >= 3:
            hits.append(
                (
                    struct_line,
                    f"hot struct `{struct_name}` has {bool_count} `bool` fields; pack into bitflags/u8",
                )
            )
    return hits


INDEXING_ALLOW_RE = re.compile(r"#!?\s*\[\s*(?:allow|expect)\s*\([^]]*\bclippy::indexing_slicing\b[^]]*\)\s*\]")
TLS_BLOCK_RE = re.compile(r"\bthread_local!\s*\{")
TLS_REFCELL_VEC_RE = re.compile(r"\bRefCell\s*<\s*Vec\s*<")
TLS_CAP_GUARD_RE = re.compile(
    r"\b(?:shrink_to|shrink_to_fit|MAX_[A-Z0-9_]+|65536)\b|64\s*\*\s*1024|\.capacity\(\)\s*[>>=]"
)
NOTIFY_WAITERS_RE = re.compile(r"\.\s*notify_waiters\s*\(")
NOTIFIED_BIND_RE = re.compile(r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*[^;]*?\.\s*notified\s*\(\s*\)\s*;")
LARGE_ENUM_ALLOW_RE = re.compile(r"#\s*\[\s*(?:allow|expect)\s*\([^]]*\bclippy::large_enum_variant\b[^]]*\)\s*\]")
CONST_SIZE_OF_RE = re.compile(r"\bconst\b[^;]*\bsize_of\s*::\s*<")
FOR_ZERO_RANGE_RE = re.compile(r"\bfor\s+([A-Za-z_][A-Za-z0-9_]*)\s+in\s+0\s*\.\.\s*=?\s*([^{]+)\{")
DYN_TRAIT_RE = re.compile(r"(?:&\s*(?:mut\s+)?dyn\b|\bBox\s*<\s*dyn\b)")
ARC_CLONE_RE = re.compile(r"\bArc\s*::\s*clone\s*\(")
DURABLE_SYNC_RE = re.compile(r"\.\s*(?:sync_all|sync_data)\s*\(")


def check_unjustified_indexing_allow(
    code: str, line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    for m in INDEXING_ALLOW_RE.finditer(code):
        hits.append(
            (
                offset_to_line(line_starts, m.start()),
                "indexing_slicing allow/expect requires a `// BCE: <reason>` proof comment",
            )
        )
    return hits


def check_unbounded_tls_scratch(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    if TLS_CAP_GUARD_RE.search(code):
        return hits
    for m in TLS_BLOCK_RE.finditer(code):
        brace = m.end() - 1
        end = delim.get(brace)
        if end is None:
            continue
        body = code[brace:end + 1]
        for vm in TLS_REFCELL_VEC_RE.finditer(body):
            hits.append(
                (
                    offset_to_line(line_starts, brace + vm.start()),
                    "thread_local! RefCell<Vec<...>> scratch buffer has no capacity cap/shrink guard",
                )
            )
    return hits


def check_notify_waiters_without_enable(
    code: str, line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    if not NOTIFY_WAITERS_RE.search(code):
        return hits
    for m in NOTIFIED_BIND_RE.finditer(code):
        var = m.group(1)
        tail = code[m.end():m.end() + 1200]
        await_m = re.search(rf"\b{re.escape(var)}\s*\.\s*await\b", tail)
        if not await_m:
            continue
        between = tail[:await_m.start()]
        if re.search(r"\b(?:if|match|while)\b", between) and not re.search(
            rf"\b{re.escape(var)}\b[^;]*\.\s*enable\s*\(", between
        ):
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    f"`{var} = ...notified()` branches before `.await` without `.enable()` in a `notify_waiters()` file",
                )
            )
    return hits


def check_large_enum_allow_without_size_assert(
    code: str, line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    for m in LARGE_ENUM_ALLOW_RE.finditer(code):
        after = code[m.end():m.end() + 200]
        enum_m = re.search(r"\benum\s+([A-Za-z_][A-Za-z0-9_]*)", after)
        if enum_m:
            enum_name = enum_m.group(1)
            if re.search(rf"\bconst\b[^;]*\bsize_of\s*::\s*<\s*{re.escape(enum_name)}\b", code):
                continue
            label = f"`{enum_name}`"
        else:
            if CONST_SIZE_OF_RE.search(code):
                continue
            label = "enum"
        hits.append(
            (
                offset_to_line(line_starts, m.start()),
                f"#[allow(clippy::large_enum_variant)] on {label} lacks a compile-time `const` `size_of` guard",
            )
        )
    return hits


def check_unhoisted_multi_index_loop(
    code: str, delim: Dict[int, int], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    for m in FOR_ZERO_RANGE_RE.finditer(code):
        var = m.group(1)
        bound = m.group(2)
        brace = m.end() - 1
        end = delim.get(brace)
        if end is None:
            continue
        if ".min(" in bound:
            continue
        preceding = code[max(0, m.start() - 300):m.start()]
        if ".min(" in preceding:
            continue
        body = code[brace + 1:end]
        indexed = set(
            re.findall(rf"\b([A-Za-z_][A-Za-z0-9_]*)\s*\[\s*{re.escape(var)}\s*\]", body)
        )
        if len(indexed) >= 2:
            hits.append(
                (
                    offset_to_line(line_starts, m.start()),
                    f"`for {var} in 0..` indexes {len(indexed)} slices ({', '.join(sorted(indexed)[:3])}) without hoisted `.min(` bound",
                )
            )
    return hits


def check_dyn_in_hot_loop(
    code: str, loop_spans: Sequence[Tuple[int, int]], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen: Set[int] = set()
    for start, end in loop_spans:
        for m in DYN_TRAIT_RE.finditer(code, start, end):
            ln = offset_to_line(line_starts, m.start())
            if ln not in seen:
                seen.add(ln)
                hits.append((ln, "dynamic dispatch (`&dyn`/`Box<dyn>`) inside hot loop; prefer static enum/slice dispatch"))
    return hits


def check_arc_clone_in_loop(
    code: str, loop_spans: Sequence[Tuple[int, int]], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen: Set[int] = set()
    for start, end in loop_spans:
        for m in ARC_CLONE_RE.finditer(code, start, end):
            ln = offset_to_line(line_starts, m.start())
            if ln not in seen:
                seen.add(ln)
                hits.append((ln, "`Arc::clone(...)` inside hot loop; hoist clone or pass `&T`"))
    return hits


def check_durable_write_in_loop(
    code: str, loop_spans: Sequence[Tuple[int, int]], line_starts: List[int]
) -> List[Tuple[int, str]]:
    hits: List[Tuple[int, str]] = []
    seen: Set[int] = set()
    for start, end in loop_spans:
        for m in DURABLE_SYNC_RE.finditer(code, start, end):
            ln = offset_to_line(line_starts, m.start())
            if ln not in seen:
                seen.add(ln)
                hits.append((ln, "`.sync_all()`/`.sync_data()` inside loop body; batch writes before syncing"))
    return hits


def _check_workspace_structural_rules(root: Path) -> List[Finding]:
    """Run workspace-wide crate-level structural rules (hot size guards, integration test binaries)."""
    findings: List[Finding] = []
    # 1. Integration test binary budget (<= 2 top-level tests/*.rs per crate).
    crate_dirs: List[Tuple[str, Path]] = [("parseable", root)]
    crates_root = root / "crates"
    if crates_root.is_dir():
        for entry in sorted(crates_root.iterdir()):
            if entry.is_dir() and (entry / "Cargo.toml").is_file():
                crate_dirs.append((entry.name, entry))
    for crate_name, cdir in crate_dirs:
        tests_dir = cdir / "tests"
        if tests_dir.is_dir():
            bins = sorted(p for p in tests_dir.glob("*.rs") if p.is_file())
            if len(bins) > MAX_INTEGRATION_TEST_BINARIES:
                rel = tests_dir.relative_to(root).as_posix()
                findings.append(
                    Finding(
                        path=rel,
                        line=1,
                        severity="ERROR",
                        rule="integration-test-binary-budget",
                        message=f"crate `{crate_name}` has {len(bins)} tests/*.rs binaries (budget <= {MAX_INTEGRATION_TEST_BINARIES})",
                    )
                )

    # 2. Hot workspace crates must have at least one compile-time const size_of guard.
    for hot_crate in HOT_WORKSPACE_CRATES:
        src_dir = root / "crates" / hot_crate / "src"
        if not src_dir.is_dir():
            continue
        has_guard = False
        for rs_path in sorted(src_dir.rglob("*.rs")):
            rel = rs_path.relative_to(root).as_posix()
            if is_skipped_file(rel):
                continue
            src = rs_path.read_text(encoding="utf-8", errors="replace")
            prod = mask_test_items(lex_rust_source(src).code)
            if CONST_SIZE_OF_RE.search(prod):
                has_guard = True
                break
        if not has_guard:
            findings.append(
                Finding(
                    path=f"crates/{hot_crate}/src/lib.rs",
                    line=1,
                    severity="WARN",
                    rule="hot-crate-missing-size-guard",
                    message=f"hot crate `{hot_crate}` has zero compile-time `const` `size_of` assertions in production src/",
                )
            )
    return findings


def _crate_bucket(rel_posix: str) -> str:
    if rel_posix.startswith("crates/"):
        parts = rel_posix.split("/")
        if len(parts) >= 2:
            return parts[1]
    return "parseable"


def compute_warn_counts(findings: Sequence[Finding]) -> Dict[str, Dict[str, int]]:
    counts: Dict[str, Dict[str, int]] = {}
    for f in findings:
        if f.severity != "WARN":
            continue
        bucket = _crate_bucket(f.path)
        by_rule = counts.setdefault(bucket, {})
        by_rule[f.rule] = by_rule.get(f.rule, 0) + 1
    return {
        bucket: dict(sorted(by_rule.items()))
        for bucket, by_rule in sorted(counts.items())
    }


def check_ratchet_baseline(
    findings: Sequence[Finding], baseline_path: Path
) -> Tuple[List[str], List[str]]:
    """Return (regressions, tighten_notes) comparing WARN counts against baseline JSON."""
    data = json.loads(baseline_path.read_text(encoding="utf-8"))
    allowed: Dict[str, Dict[str, int]] = data.get("warn_baseline", {})
    actual = compute_warn_counts(findings)
    regressions: List[str] = []
    tighten: List[str] = []

    all_buckets = sorted(set(allowed.keys()) | set(actual.keys()))
    for bucket in all_buckets:
        a_rules = allowed.get(bucket, {})
        c_rules = actual.get(bucket, {})
        for rule in sorted(set(a_rules.keys()) | set(c_rules.keys())):
            max_ok = int(a_rules.get(rule, 0))
            cur = int(c_rules.get(rule, 0))
            if cur > max_ok:
                regressions.append(
                    f"RATCHET REGRESSION [{bucket} / {rule}]: {cur} WARN(s) > baseline {max_ok}"
                )
            elif cur < max_ok:
                tighten.append(
                    f"ratchet note [{bucket} / {rule}]: improved {max_ok} -> {cur} (run --write-baseline to tighten)"
                )
    return regressions, tighten


def lint_source(rel_posix: str, src: str) -> List[Finding]:
    if is_skipped_file(rel_posix):
        return []

    lexed = lex_rust_source(src)
    prod_code = mask_test_items(lexed.code)
    delim = build_delim_map(prod_code)
    loop_spans = find_loop_spans(prod_code, delim)
    fns = find_fn_spans(prod_code, delim)
    hot = is_hot_module(rel_posix)

    raw_hits: List[Tuple[str, int, str]] = []

    def add(rule_id: str, items: Iterable[Tuple[int, str]]) -> None:
        for ln, msg in items:
            raw_hits.append((rule_id, ln, msg))

    # ERROR rules (all prod)
    add("tokio-builder-uncapped", check_tokio_builder_uncapped(prod_code, delim, lexed.line_starts))
    add("blocking-io-in-async", check_blocking_io_in_async(prod_code, delim, fns, lexed.line_starts))
    add("vec-front-shift", check_vec_front_shift(prod_code, fns, lexed.line_starts))
    add("unjustified-indexing-allow", check_unjustified_indexing_allow(prod_code, lexed.line_starts))
    add("unbounded-tls-scratch", check_unbounded_tls_scratch(prod_code, delim, lexed.line_starts))
    add("notify-waiters-without-enable", check_notify_waiters_without_enable(prod_code, lexed.line_starts))

    # WARN rules (all prod)
    add("ignored-durable-write", check_ignored_durable_write(prod_code, lexed.line_starts))
    add("tokio-sync-lock", check_tokio_sync_lock(prod_code, lexed.line_starts))
    add("spawn-in-loop", check_spawn_in_loop(prod_code, loop_spans, lexed.line_starts))
    add("unbounded-os-thread-stack", check_unbounded_os_thread_stack(prod_code, lexed.line_starts))
    add("fast-polling-timer", check_fast_polling_timer(prod_code, delim, lexed.line_starts))
    add(
        "large-enum-allow-without-size-assert",
        check_large_enum_allow_without_size_assert(prod_code, lexed.line_starts),
    )
    add("durable-write-in-loop", check_durable_write_in_loop(prod_code, loop_spans, lexed.line_starts))

    # WARN rules (hot modules only)
    if hot:
        add("hot-loop-alloc", check_hot_loop_alloc(prod_code, loop_spans, lexed.line_starts))
        add("inline-error-format", check_inline_error_format(prod_code, delim, fns, lexed.line_starts))
        add("bytes-slice-retention", check_bytes_slice_retention(prod_code, delim, lexed.line_starts))
        add(
            "hot-debug-log-bloat",
            check_hot_debug_log_bloat(lexed, prod_code, delim, lexed.line_starts),
        )
        add("std-hashmap-hot", check_std_hashmap_hot(prod_code, lexed.line_starts))
        add("layout-niche-or-repr-c", check_layout_niche_or_repr_c(prod_code, delim, lexed.line_starts))
        add(
            "unhoisted-multi-index-loop",
            check_unhoisted_multi_index_loop(prod_code, delim, lexed.line_starts),
        )
        add("dyn-in-hot-loop", check_dyn_in_hot_loop(prod_code, loop_spans, lexed.line_starts))
        add("arc-clone-in-loop", check_arc_clone_in_loop(prod_code, loop_spans, lexed.line_starts))

    findings: List[Finding] = []
    for rule_id, ln, msg in raw_hits:
        if is_suppressed(lexed, ln, rule_id):
            continue
        spec = RULES[rule_id]
        findings.append(
            Finding(
                path=rel_posix,
                line=ln,
                severity=spec.severity,
                rule=rule_id,
                message=msg,
            )
        )

    findings.sort(key=lambda f: (f.path, f.line, 0 if f.severity == "ERROR" else 1, f.rule))
    return findings


def collect_rust_files(root: Path, paths: Optional[Sequence[str]]) -> List[Path]:
    if not root.exists():
        raise RuntimeError(f"root directory does not exist: {root}")
    if not root.is_dir():
        raise RuntimeError(f"root path is not a directory: {root}")

    targets: List[Path] = []
    if paths:
        for p in paths:
            candidate = Path(p)
            if not candidate.is_absolute():
                candidate = root / candidate
            if not candidate.exists():
                raise RuntimeError(f"specified path does not exist: {candidate}")
            targets.append(candidate)
    else:
        default_src = root / "src"
        if not default_src.is_dir():
            raise RuntimeError(f"default source directory does not exist: {default_src}")
        targets.append(default_src)
        default_crates = root / "crates"
        if default_crates.is_dir():
            targets.append(default_crates)

    files: List[Path] = []
    for t in targets:
        if t.is_file():
            if t.suffix == ".rs":
                files.append(t)
        elif t.is_dir():
            def _on_walk_error(exc: OSError) -> None:
                raise RuntimeError(f"unable to traverse directory {exc.filename or t}: {exc}") from exc

            for dirpath, dirnames, filenames in os.walk(t, onerror=_on_walk_error):
                dirnames.sort()
                for fname in sorted(filenames):
                    if fname.endswith(".rs"):
                        files.append(Path(dirpath) / fname)
        else:
            raise RuntimeError(f"unsupported path type: {t}")
    return files


def lint_paths(root: Path, paths: Optional[Sequence[str]] = None) -> List[Finding]:
    root = root.resolve()
    all_findings: List[Finding] = []
    for fpath in collect_rust_files(root, paths):
        try:
            rel_posix = fpath.resolve().relative_to(root).as_posix()
        except ValueError:
            rel_posix = fpath.as_posix()
        try:
            src = fpath.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            raise RuntimeError(f"unable to read {fpath}: {exc}") from exc
        all_findings.extend(lint_source(rel_posix, src))
    if paths is None:
        all_findings.extend(_check_workspace_structural_rules(root))
    all_findings.sort(key=lambda f: (f.path, f.line, 0 if f.severity == "ERROR" else 1, f.rule))
    return all_findings


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Parseable Rust performance guardrail linter."
    )
    parser.add_argument(
        "--root",
        default=".",
        help="Repository root directory (default: current working directory)",
    )
    parser.add_argument(
        "--paths",
        nargs="+",
        default=None,
        help="Optional files or directories to scan (default: <root>/src)",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Fail (exit 1) on WARN findings as well as ERROR findings",
    )
    parser.add_argument(
        "--baseline",
        default=None,
        help=f"Path to ratchet baseline JSON (default: <root>/{DEFAULT_BASELINE_REL} when present)",
    )
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help="Write current per-crate WARN counts to the ratchet baseline JSON and exit 0",
    )
    parser.add_argument(
        "--no-ratchet",
        action="store_true",
        help="Skip WARN ratchet baseline comparison",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON output",
    )
    parser.add_argument(
        "--list-rules",
        action="store_true",
        help="List all lint rules and exit 0",
    )
    return parser.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)

    if args.list_rules:
        if args.json:
            payload = [
                {
                    "id": r.rule_id,
                    "severity": r.severity,
                    "scope": "hot-modules" if r.hot_only else "all-prod",
                    "summary": r.summary,
                }
                for r in RULES.values()
            ]
            print(json.dumps(payload, indent=2))
        else:
            for r in RULES.values():
                scope = "hot" if r.hot_only else "all"
                print(f"{r.severity:5s}  {r.rule_id:38s}  [{scope:3s}]  {r.summary}")
        return 0

    root = Path(args.root).resolve()
    try:
        findings = lint_paths(root, args.paths)
    except RuntimeError as exc:
        print(f"perf_lint: error: {exc}", file=sys.stderr)
        return 2
    errors = [f for f in findings if f.severity == "ERROR"]
    warns = [f for f in findings if f.severity == "WARN"]

    baseline_path: Optional[Path] = None
    if args.baseline:
        baseline_path = Path(args.baseline)
        if not baseline_path.is_absolute():
            baseline_path = root / baseline_path
    elif args.paths is None:
        candidate = root / DEFAULT_BASELINE_REL
        if candidate.is_file() or args.write_baseline:
            baseline_path = candidate

    if args.write_baseline:
        if baseline_path is None:
            baseline_path = root / DEFAULT_BASELINE_REL
        payload = {
            "warn_baseline": compute_warn_counts(findings),
        }
        baseline_path.parent.mkdir(parents=True, exist_ok=True)
        baseline_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"perf_lint: wrote ratchet baseline to {baseline_path}")
        return 0

    regressions: List[str] = []
    tighten_notes: List[str] = []
    if not args.no_ratchet and args.paths is None and baseline_path is not None and baseline_path.is_file():
        regressions, tighten_notes = check_ratchet_baseline(findings, baseline_path)

    if args.json:
        counts: Dict[str, int] = {}
        for f in findings:
            counts[f.rule] = counts.get(f.rule, 0) + 1
        payload = {
            "error_count": len(errors),
            "warn_count": len(warns),
            "ratchet_regressions": regressions,
            "counts_by_rule": dict(sorted(counts.items())),
            "findings": [f.to_dict() for f in findings],
        }
        print(json.dumps(payload, indent=2))
    else:
        for f in findings:
            print(f.format_text())
        for note in tighten_notes:
            print(note)
        for reg in regressions:
            print(reg, file=sys.stderr)
        print(
            f"perf_lint summary: {len(errors)} ERROR(s), {len(warns)} WARN(s), {len(regressions)} ratchet regression(s)",
            file=sys.stderr if errors or regressions or (args.strict and warns) else sys.stdout,
        )

    if errors or regressions or (args.strict and warns):
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
