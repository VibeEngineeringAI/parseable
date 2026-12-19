#!/usr/bin/env python3
"""Unit tests for scripts/ci/perf_lint.py."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import perf_lint  # noqa: E402


def _rules_for(path: str, src: str) -> list[str]:
    return [f.rule for f in perf_lint.lint_source(path, src)]


class TestPerfLintRules(unittest.TestCase):
    # 1. tokio-builder-uncapped
    def test_tokio_builder_uncapped(self) -> None:
        bad_both = """
        pub fn mk() {
            let _rt = tokio::runtime::Builder::new_multi_thread().enable_all().build();
        }
        """
        self.assertEqual(_rules_for("src/main.rs", bad_both), ["tokio-builder-uncapped"])

        bad_one = """
        pub fn mk() {
            let _rt = Builder::new_multi_thread().worker_threads(4).build();
        }
        """
        self.assertEqual(_rules_for("src/main.rs", bad_one), ["tokio-builder-uncapped"])

        good_chain = """
        pub fn mk() {
            let _rt = Builder::new_multi_thread()
                .enable_all()
                .worker_threads(4)
                .max_blocking_threads(16)
                .build();
        }
        """
        self.assertEqual(_rules_for("src/main.rs", good_chain), [])

        good_mut = """
        pub fn mk() {
            let mut b = Builder::new_multi_thread();
            b.worker_threads(4);
            b.max_blocking_threads(16);
            let _ = b.build();
        }
        """
        self.assertEqual(_rules_for("src/main.rs", good_mut), [])

    def test_ignored_durable_write(self) -> None:
        src = """
        fn persist() {
            let _ = dir.sync_all();
            drop(self.file.sync_data());
            std::mem::drop(
                log.sync_all(),
            );
            // PERF-ALLOW(ignored-durable-write): cleanup after failed test fixture setup
            let _ = scratch.sync_data();
            let _ = ignored.sync_all(); // PERF-ALLOW(ignored-durable-write): scratch file
        }
        async fn persist_async() {
            let _ = self.fd.sync_data().await;
            drop(f.sync_all().await);
            mem::drop(self.backup.sync_data().await);
        }
        """
        hits = perf_lint.lint_source("src/file.rs", src)
        self.assertEqual([f.line for f in hits], [3, 4, 5, 13, 14, 15])
        self.assertTrue(all(f.rule == "ignored-durable-write" and f.severity == "WARN" for f in hits))

    def test_discarding_blocking_sync_reports_both_problems(self) -> None:
        src = "fn start() { spawn(async move { let _ = file.sync_all(); }); }"
        self.assertCountEqual(
            _rules_for("src/file.rs", src), ["blocking-io-in-async", "ignored-durable-write"]
        )

    def test_handled_sync_and_non_code(self) -> None:
        src = """
        fn persist() {
            let _ = file.sync_all()?;
            let _ = file.sync_data().map_err(log_error)?;
            let _ = file.sync_all().unwrap_or_else(report);
            drop(file.sync_data()?);
            let _ = f.flush();
            let result = file.sync_all();
            // let _ = file.sync_all();
            let example = "drop(log.sync_data())";
        }
        #[cfg(test)]
        fn example() { let _ = file.sync_all(); }
        """
        self.assertEqual(_rules_for("src/storage/store.rs", src), [])

    # 2. blocking-io-in-async
    def test_blocking_io_in_async_blocks(self) -> None:
        src = """
        use std::fs::read as read_file;
        fn launch() {
            tokio::spawn(async move {
                read_file("input");
                tokio::task::spawn_blocking(|| std::fs::read("offloaded")).await;
                async { std::thread::sleep(delay); }.await;
            });
            let _future = async { std::fs::read("other") };
            std::fs::read("synchronous");
        }
        async fn outer() {
            tokio::spawn(async move { std::fs::read("nested"); });
        }
        #[cfg(test)]
        fn probe() { let f = async { std::fs::read("test") }; }
        """
        hits = perf_lint.lint_source("src/file.rs", src)
        self.assertEqual([f.line for f in hits], [5, 7, 9, 13])
        self.assertTrue(all(f.rule == "blocking-io-in-async" for f in hits))
        self.assertIn("async block", hits[0].message)
        self.assertIn("async fn outer", hits[-1].message)

    def test_nested_async_functions_and_sibling_blocks(self) -> None:
        src = """
        fn launch() {
            let first = async {
                async fn inner() {
                    async { std::thread::sleep(delay); }.await;
                }
                spawn_blocking(move || std::fs::read("ok")).await;
            };
            let second = async move { std::fs::read("bad"); };
            std::fs::read("synchronous");
        }
        """
        hits = perf_lint.lint_source("src/file.rs", src)
        self.assertEqual([f.line for f in hits], [5, 9])
        self.assertIn("async fn inner", hits[0].message)
        self.assertIn("async block", hits[1].message)

    def test_blocking_io_in_async(self) -> None:
        bad = """
        pub async fn handle(f: std::fs::File) {
            let _ = std::fs::read("a");
            let _full = f.sync_all();
            let _data = f.sync_data();
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        """
        self.assertEqual(
            _rules_for("src/handlers/a.rs", bad),
            ["blocking-io-in-async"] * 4,
        )

        good_offloaded_and_async_sync = """
        pub async fn handle(f: tokio::fs::File) {
            let _h: Option<Arc<std::fs::File>> = None;
            let _p = std::fs::Permissions::from_mode(0o600);
            let _full = f.sync_all().await;
            let _data = f.sync_data().await;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::read("a");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }).await;
            crate::utils::cpu_pool::spawn_ingest(move || {
                let _ = std::fs::write("b", b"hi");
            });
            let _ = run_blocking(move || {
                let _ = std::fs::remove_file("c");
            }).await;
        }
        pub fn sync_ok() {
            let _ = std::fs::read("ok");
        }
        """
        self.assertEqual(_rules_for("src/handlers/a.rs", good_offloaded_and_async_sync), [])

    # 3. vec-front-shift
    def test_vec_front_shift(self) -> None:
        bad = """
        pub fn shift(v: &mut Vec<u32>) {
            v.remove(0);
            v.insert(0, 42);
        }
        """
        self.assertEqual(_rules_for("src/util.rs", bad), ["vec-front-shift", "vec-front-shift"])

        good = """
        pub fn ok(v: &mut Vec<u32>, d: &mut VecDeque<u32>) {
            v.remove(1);
            v.swap_remove(0);
            d.pop_front();
            d.push_front(1);
        }
        """
        self.assertEqual(_rules_for("src/util.rs", good), [])

    # 4. hot-loop-alloc
    def test_hot_loop_alloc(self) -> None:
        bad = """
        pub fn hot(items: &[&str]) {
            for s in items {
                let _a = s.to_string();
                let _b = s.to_owned();
                let _c = s.as_bytes().to_vec();
                let _d = format!("{s}");
                let _e: Vec<u8> = Vec::new();
            }
        }
        """
        self.assertEqual(_rules_for("crates/parseable-otel/src/logs.rs", bad), ["hot-loop-alloc"] * 5)
        # Same code outside hot module should NOT fire hot-loop-alloc
        self.assertEqual(_rules_for("src/handlers/http/about.rs", bad), [])

        # `impl Trait for Type` must NOT be confused with a `for` loop
        impl_not_loop = """
        impl Default for MyThing {
            fn default() -> Self {
                let _v: Vec<u8> = Vec::new();
                let _s = "x".to_string();
                Self
            }
        }
        """
        self.assertEqual(_rules_for("crates/parseable-otel/src/logs.rs", impl_not_loop), [])

    # 5. inline-error-format
    def test_inline_error_format(self) -> None:
        code = """
        pub fn hot_fn(x: Option<u32>) -> Result<u32, String> {
            let v = x.ok_or_else(|| format!("missing"))?;
            if v == 0 {
                return Err(format!("zero"));
            }
            Ok(v)
        }

        #[cold]
        #[inline(never)]
        pub fn cold_err(v: u32) -> Result<u32, String> {
            Err(format!("cold {v}"))
        }
        """
        self.assertEqual(
            _rules_for("src/query/mod.rs", code),
            ["inline-error-format", "inline-error-format"],
        )
        self.assertEqual(_rules_for("src/handlers/http/about.rs", code), [])

    # 6. tokio-sync-lock
    def test_tokio_sync_lock(self) -> None:
        bad = """
        use tokio::sync::{Mutex, RwLock};
        pub struct S {
            m: tokio::sync::Mutex<u32>,
        }
        """
        self.assertEqual(_rules_for("src/lib.rs", bad), ["tokio-sync-lock", "tokio-sync-lock"])

        good = """
        use std::sync::Mutex;
        use parking_lot::RwLock;
        """
        self.assertEqual(_rules_for("src/lib.rs", good), [])

    # 7. bytes-slice-retention
    def test_bytes_slice_retention(self) -> None:
        bad = """
        pub fn keep(b: &Bytes) -> Bytes {
            b.slice(0..4)
        }
        pub fn keep_ref(b: &Bytes, sub: &[u8]) -> Bytes {
            b.slice_ref(sub)
        }
        """
        self.assertEqual(
            _rules_for("src/storage/local.rs", bad),
            ["bytes-slice-retention", "bytes-slice-retention"],
        )
        self.assertEqual(_rules_for("src/handlers/http/about.rs", bad), [])

        good_detached = """
        pub fn detach(b: &Bytes) -> Bytes {
            let s = b.slice(0..4);
            Bytes::copy_from_slice(&s)
        }
        """
        self.assertEqual(_rules_for("src/storage/local.rs", good_detached), [])

    # 8. spawn-in-loop
    def test_spawn_in_loop(self) -> None:
        bad = """
        pub fn fanout(n: usize) {
            for i in 0..n {
                tokio::spawn(async move { let _ = i; });
            }
        }
        """
        self.assertEqual(_rules_for("src/app.rs", bad), ["spawn-in-loop"])

        good = """
        pub fn single() {
            tokio::spawn(async {});
        }
        """
        self.assertEqual(_rules_for("src/app.rs", good), [])

    # 9. unbounded-os-thread-stack
    def test_unbounded_os_thread_stack(self) -> None:
        bad = """
        pub fn start() {
            std::thread::spawn(|| {});
            thread::spawn(|| {});
        }
        """
        self.assertEqual(
            _rules_for("src/app.rs", bad),
            ["unbounded-os-thread-stack", "unbounded-os-thread-stack"],
        )

        good = """
        pub fn start() {
            let _ = std::thread::Builder::new().stack_size(1024 * 1024).spawn(|| {});
        }
        """
        self.assertEqual(_rules_for("src/app.rs", good), [])

    # 10. fast-polling-timer
    def test_fast_polling_timer(self) -> None:
        bad = """
        pub async fn poll() {
            let _ = tokio::time::interval(Duration::from_millis(250));
            tokio::time::sleep(Duration::from_micros(500)).await;
            sleep(Duration::from_nanos(10)).await;
        }
        """
        self.assertEqual(_rules_for("src/app.rs", bad), ["fast-polling-timer"] * 3)

        good = """
        pub async fn poll() {
            let _ = tokio::time::interval(Duration::from_millis(1_000));
            tokio::time::sleep(Duration::from_millis(1500)).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        """
        self.assertEqual(_rules_for("src/app.rs", good), [])

    # 11. hot-debug-log-bloat
    def test_hot_debug_log_bloat(self) -> None:
        bad = """
        pub fn log_stuff(x: u32) {
            tracing::debug!(?x, "got");
            tracing::info!(val = ?x, "got");
            tracing::warn!("val={:?}", x);
        }
        """
        self.assertEqual(_rules_for("src/metastore/mod.rs", bad), ["hot-debug-log-bloat"] * 3)
        self.assertEqual(_rules_for("src/handlers/http/about.rs", bad), [])

        good = """
        pub fn log_clean(x: u32) -> Result<(), ()> {
            tracing::info!(%x, ok = compute()?, "clean");
            Ok(())
        }
        """
        self.assertEqual(_rules_for("src/metastore/mod.rs", good), [])

    # 12. std-hashmap-hot
    def test_std_hashmap_hot(self) -> None:
        bad = """
        use std::collections::{HashMap, HashSet};
        pub fn m() -> std::collections::HashMap<u32, u32> {
            HashMap::new()
        }
        """
        self.assertEqual(_rules_for("src/event/mod.rs", bad), ["std-hashmap-hot", "std-hashmap-hot"])
        self.assertEqual(_rules_for("src/handlers/http/about.rs", bad), [])

        good = """
        use ahash::AHashMap;
        pub fn m() -> AHashMap<u32, u32> { AHashMap::new() }
        """
        self.assertEqual(_rules_for("src/event/mod.rs", good), [])

    # 13. layout-niche-or-repr-c
    def test_layout_niche_or_repr_c(self) -> None:
        bad_opt_and_bools = """
        pub struct HotEntry {
            id: Option<u64>,
            a: bool,
            b: bool,
            c: bool,
        }
        """
        self.assertEqual(
            _rules_for("crates/parseable-staging/src/lib.rs", bad_opt_and_bools),
            ["layout-niche-or-repr-c", "layout-niche-or-repr-c"],
        )

        bad_repr_c = """
        #[repr(C)]
        pub struct Header {
            tag: u8,
            offset: u64,
        }
        """
        self.assertEqual(
            _rules_for("crates/parseable-staging/src/lib.rs", bad_repr_c),
            ["layout-niche-or-repr-c"],
        )

        good = """
        #[repr(C)]
        pub struct Header {
            offset: u64,
            id: Option<NonZeroU64>,
            tag: u8,
            flag_a: bool,
            flag_b: bool,
        }
        """
        self.assertEqual(_rules_for("crates/parseable-staging/src/lib.rs", good), [])
        self.assertEqual(_rules_for("src/handlers/http/about.rs", bad_repr_c), [])


class TestPerfLintInfrastructure(unittest.TestCase):
    def test_hot_module_paths(self) -> None:
        src = "use std::collections::HashMap;"
        for module in (
            "crates/parseable-otel/src",
            "crates/parseable-json/src",
            "crates/parseable-staging/src",
            "crates/parseable-event-format/src",
            "crates/parseable-connectors/src/kafka",
            "crates/parseable-query-core/src",
            "src/event",
            "src/parseable/streams",
            "src/query",
            "src/storage",
            "src/metastore",
            "src/connectors/kafka",
        ):
            for path in (f"{module}.rs", f"{module}/nested/item.rs"):
                with self.subTest(path=path):
                    self.assertEqual(_rules_for(path, src), ["std-hashmap-hot"])

        for module in ("src/otel", "src/utils/json", "src/parseable/staging", "src/query_data"):
            for path in (f"{module}.rs", f"{module}/item.rs"):
                with self.subTest(path=path):
                    self.assertEqual(_rules_for(path, src), [])

    def test_comment_string_and_lifetime_immunity(self) -> None:
        src = r'''
        // v.remove(0); std::thread::spawn(|| {});
        /* nested /* v.insert(0, 1); */ Builder::new_multi_thread() */
        pub fn lifetimes<'a, 'b>(s: &'a str, _t: &'b str) -> &'a str {
            let _a = "v.remove(0) tokio::sync::Mutex";
            let _b = r#"v.insert(0, 1) std::thread::spawn(|| {})"#;
            let _c = '"';
            let _d = '\'';
            let _e = b'x';
            s
        }
        '''
        self.assertEqual(_rules_for("crates/parseable-otel/src/lib.rs", src), [])

    def test_cfg_test_exclusion_including_mid_file(self) -> None:
        src = """
        pub fn before_prod(v: &mut Vec<u8>) {
            v.remove(0);
        }

        #[cfg(test)]
        mod tests {
            #[test]
            fn fake() {
                let mut v = vec![1, 2];
                v.remove(0);
                std::thread::spawn(|| {});
            }
        }

        #[cfg(test)]
        fn helper_only_for_tests(v: &mut Vec<u8>) {
            v.insert(0, 1);
        }

        #[cfg(not(test))]
        pub fn after_prod(v: &mut Vec<u8>) {
            v.insert(0, 9);
        }
        """
        findings = perf_lint.lint_source("src/app.rs", src)
        self.assertEqual([(f.rule, f.line) for f in findings], [
            ("vec-front-shift", 3),
            ("vec-front-shift", 23),
        ])

    def test_skipped_test_filenames(self) -> None:
        bad = "pub fn f(v: &mut Vec<u8>) { v.remove(0); }\n"
        for skip_path in (
            "src/foo_tests.rs",
            "src/foo_test.rs",
            "src/foo_props.rs",
            "src/promql/tests.rs",
            "crates/parseable-json/src/track_e.rs",
            "src/test_alloc.rs",
            "src/test_http.rs",
            "tests/integration.rs",
        ):
            self.assertEqual(_rules_for(skip_path, bad), [], msg=f"should skip {skip_path}")

    def test_perf_allow_suppression_rules(self) -> None:
        src = """
        pub fn cases(v: &mut Vec<u8>) {
            v.remove(0); // PERF-ALLOW(vec-front-shift): bounded tiny vec (<=4 items)

            // PERF-ALLOW(vec-front-shift): bounded tiny vec
            v.insert(0, 1);

            // PERF-ALLOW(vec-front-shift):
            v.remove(0);

            // PERF-ALLOW(spawn-in-loop): wrong rule name
            v.remove(0);

            let _fake = "// PERF-ALLOW(vec-front-shift): inside string literal";
            v.remove(0);
        }
        """
        findings = perf_lint.lint_source("src/app.rs", src)
        # Only lines 9, 12, and 15 should remain unsuppressed
        self.assertEqual([(f.rule, f.line) for f in findings], [
            ("vec-front-shift", 9),
            ("vec-front-shift", 12),
            ("vec-front-shift", 15),
        ])

    def test_perf_allow_after_string_with_embedded_directive(self) -> None:
        for literal in (
            r'"\" // PERF-ALLOW(vec-front-shift): fake"',
            'r##""# // PERF-ALLOW(vec-front-shift): fake"##',
        ):
            for trailing, expected in (
                ("", ["vec-front-shift"]),
                (" // PERF-ALLOW(vec-front-shift):", ["vec-front-shift"]),
                (" // PERF-ALLOW(vec-front-shift): bounded tiny vec", []),
            ):
                with self.subTest(literal=literal, trailing=trailing):
                    src = f"fn f(v: &mut Vec<&str>) {{\n    v.insert(0, {literal});{trailing}\n}}"
                    self.assertEqual(_rules_for("src/app.rs", src), expected)

    def test_perf_allow_requires_its_own_line_comment_reason(self) -> None:
        src = """
        /* PERF-ALLOW(std-hashmap-hot): example */
        use std::collections::HashMap;
        // Example: PERF-ALLOW(std-hashmap-hot): documented syntax
        use std::collections::HashSet;
        // PERF-ALLOW(std-hashmap-hot):  // PERF-ALLOW(tokio-sync-lock): async guard
        type Cache = tokio::sync::Mutex<std::collections::HashSet<u32>>;
        """
        findings = perf_lint.lint_source("crates/parseable-json/src/lib.rs", src)
        self.assertEqual([(f.rule, f.line) for f in findings], [
            ("std-hashmap-hot", 3),
            ("std-hashmap-hot", 5),
            ("std-hashmap-hot", 7),
        ])

    def test_cli_exit_codes_strict_json_and_list_rules(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src").mkdir()
            warn_file = root / "src" / "warn_only.rs"
            warn_file.write_text("pub fn f() { std::thread::spawn(|| {}); }\n", encoding="utf-8")

            err_file = root / "src" / "err_file.rs"
            err_file.write_text("pub fn g(v: &mut Vec<u8>) { v.remove(0); }\n", encoding="utf-8")

            # WARN only -> exit 0 without --strict
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--root", str(root), "--paths", "src/warn_only.rs"])
            self.assertEqual(rc, 0)

            # WARN only -> exit 1 with --strict
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--root", str(root), "--paths", "src/warn_only.rs", "--strict"])
            self.assertEqual(rc, 1)

            # ERROR -> exit 1 without --strict, valid JSON with --json
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--root", str(root), "--paths", "src/err_file.rs", "--json"])
            self.assertEqual(rc, 1)
            payload = json.loads(buf_out.getvalue())
            self.assertEqual(payload["error_count"], 1)
            self.assertEqual(payload["findings"][0]["rule"], "vec-front-shift")

            # --list-rules -> exit 0 and lists every registered rule
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--list-rules", "--json"])
            self.assertEqual(rc, 0)
            rules_json = json.loads(buf_out.getvalue())
            self.assertEqual(len(rules_json), len(perf_lint.RULES))
            self.assertCountEqual([r["id"] for r in rules_json], perf_lint.RULES.keys())
            sync = next(r for r in rules_json if r["id"] == "ignored-durable-write")
            self.assertEqual((sync["severity"], sync["scope"]), ("WARN", "all-prod"))

            # Nonexistent --root or --paths fails closed with exit 2
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--root", str(root / "does_not_exist"), "--strict", "--json"])
            self.assertEqual(rc, 2)

            buf_out, buf_err = io.StringIO(), io.StringIO()
            with redirect_stdout(buf_out), redirect_stderr(buf_err):
                rc = perf_lint.main(["--root", str(root), "--paths", "src/missing.rs"])
            self.assertEqual(rc, 2)

    def test_cfg_test_struct_field_and_nested_inner_attr_do_not_mask_prod(self) -> None:
        src = """
        pub struct StreamState {
            pub active: bool,
            #[cfg(test)]
            pub test_hook: Option<usize>,
        }

        impl StreamState {
            pub fn prod_method(&mut self, v: &mut Vec<u8>) {
                v.remove(0);
            }
        }

        mod nested_tests {
            #![cfg(test)]
            fn helper(v: &mut Vec<u8>) {
                v.remove(0);
            }
        }

        pub fn after_nested_mod(v: &mut Vec<u8>) {
            v.remove(0);
        }
        """
        findings = perf_lint.lint_source("src/app.rs", src)
        self.assertEqual(
            [(f.rule, f.line) for f in findings],
            [("vec-front-shift", 10), ("vec-front-shift", 22)],
        )

    def test_blocking_io_imported_fs_and_eager_spawn_blocking_arg(self) -> None:
        src = """
        use std::fs;
        use std::fs::remove_file;

        pub async fn bad_imported(p: &std::path::Path) {
            let _ = fs::remove_dir_all(p);
            let _ = remove_file(p);
        }

        pub async fn eager_arg_in_spawn_blocking(p: std::path::PathBuf) {
            let _ = tokio::task::spawn_blocking({
                let data = std::fs::read(&p);
                move || {
                    let _ = std::fs::read(&p);
                    data
                }
            }).await;
        }
        """
        findings = perf_lint.lint_source("src/app.rs", src)
        self.assertEqual(
            [(f.rule, f.line) for f in findings],
            [
                ("blocking-io-in-async", 6),
                ("blocking-io-in-async", 7),
                ("blocking-io-in-async", 12),
            ],
        )

    def test_hot_module_root_files_builder_after_build_and_for_destructure(self) -> None:
        src = """
        pub struct Item { pub v: usize }

        pub fn hot_root(items: &[Item]) {
            for Item { v } in items {
                let _s = v.to_string();
                tokio::spawn(async {});
            }
        }

        pub fn bad_builder_after_build() {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(2);
            let _rt = b.build();
            b.max_blocking_threads(4);
        }
        """
        findings = perf_lint.lint_source("src/parseable/streams.rs", src)
        rules = {(f.rule, f.line) for f in findings}
        self.assertIn(("hot-loop-alloc", 6), rules)
        self.assertIn(("spawn-in-loop", 7), rules)
        self.assertIn(("tokio-builder-uncapped", 12), rules)

    def test_receiver_sensitivity_timer_units_comment_fmt_and_strict_adjacency(self) -> None:
        src = """
        use std::collections::VecDeque;

        pub async fn ok_patterns(mut q: VecDeque<u8>, batch: &RecordBatch) {
            q.remove(0);
            let _sub = batch.slice(0, 10);
            tokio::time::sleep(std::time::Duration::from_micros(2_000_000)).await;
            tracing::info!(/* "{:?}" */ "ok");
        }

        pub fn suppression_edge_cases(v: &mut Vec<u8>) {
            // PERF-ALLOW(vec-front-shift): separated by blank line

            v.remove(0);

            // PERF-ALLOW(vec-front-shift): PERF-ALLOW(spawn-in-loop): real reason
            v.remove(0);
        }
        """
        findings = perf_lint.lint_source("crates/parseable-otel/src/lib.rs", src)
        # Lines 5-8 should have 0 findings; lines 14 and 17 must both still be flagged!
        self.assertEqual(
            [(f.rule, f.line) for f in findings],
            [("vec-front-shift", 14), ("vec-front-shift", 17)],
        )

    def test_recheck_edge_cases_file_open_sleep_alias_builder_chains_deque_scope_and_stacking(
        self,
    ) -> None:
        src = """
        use std::collections::VecDeque;
        use std::fs::File;
        use std::thread::sleep as pause;

        pub async fn imported_file_and_sleep(paths: &[std::path::PathBuf]) {
            let _ = File::open(&paths[0]);
            pause(std::time::Duration::from_secs(1));
            let _ = tokio::task::spawn_blocking({
                let loaded: Vec<_> = paths.iter().map(|p| std::fs::read(p)).collect();
                move || loaded.len()
            }).await;
            let _ = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, std::io::Error> {
                std::fs::read(&paths[0])
            }).await;
        }

        pub fn builder_chains() {
            let mut bad = tokio::runtime::Builder::new_multi_thread();
            let _rt = bad.enable_all().build();
            bad.worker_threads(2);
            bad.max_blocking_threads(2);

            let mut good = tokio::runtime::Builder::new_multi_thread();
            good.worker_threads(2).max_blocking_threads(2);
            let _rt2 = good.build();
        }

        pub fn deque_fn(mut q: VecDeque<u8>) {
            q.remove(0);
        }

        pub fn vec_fn(q: &mut Vec<u8>) {
            q.remove(0);
            // PERF-ALLOW(vec-front-shift): two lines above must not suppress
            // PERF-ALLOW(spawn-in-loop): immediate predecessor is another rule
            q.remove(0);
        }
        """
        findings = perf_lint.lint_source("src/app.rs", src)
        self.assertEqual(
            [(f.rule, f.line) for f in findings],
            [
                ("blocking-io-in-async", 7),
                ("blocking-io-in-async", 8),
                ("blocking-io-in-async", 10),
                ("tokio-builder-uncapped", 19),
                ("vec-front-shift", 34),
                ("vec-front-shift", 37),
            ],
        )

    def test_rustkube_ported_rules_and_ratchet(self) -> None:
        src = """
        #[allow(clippy::indexing_slicing)]
        pub fn bad_index(a: &[u8], b: &[u8]) -> u8 {
            let mut s = 0u8;
            for i in 0..a.len() {
                s = s.wrapping_add(a[i]).wrapping_add(b[i]);
            }
            s
        }

        // BCE: checked length above
        #[allow(clippy::indexing_slicing)]
        pub fn ok_index(a: &[u8]) -> u8 {
            a[0]
        }

        thread_local! {
            static SCRATCH: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::new());
        }

        #[allow(clippy::large_enum_variant)]
        pub enum BigEnum {
            Small(u8),
            Big([u8; 256]),
        }

        pub fn hot_dyn_and_arc(items: &[&dyn std::fmt::Display], shared: &std::sync::Arc<u8>, f: &std::fs::File) {
            for item in items {
                let _d: &dyn std::fmt::Display = *item;
                let _c = std::sync::Arc::clone(shared);
                let _ = f.sync_data();
            }
        }
        """
        findings = perf_lint.lint_source("crates/parseable-json/src/sample.rs", src)
        rules = [f.rule for f in findings]
        self.assertIn("unjustified-indexing-allow", rules)
        self.assertIn("unhoisted-multi-index-loop", rules)
        self.assertIn("unbounded-tls-scratch", rules)
        self.assertIn("large-enum-allow-without-size-assert", rules)
        self.assertIn("dyn-in-hot-loop", rules)
        self.assertIn("arc-clone-in-loop", rules)
        self.assertIn("durable-write-in-loop", rules)
        self.assertEqual(rules.count("unjustified-indexing-allow"), 1)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            baseline = root / "baseline.json"
            baseline.write_text(json.dumps({"warn_baseline": {"parseable-json": {"dyn-in-hot-loop": 0}}}), encoding="utf-8")
            regs, _ = perf_lint.check_ratchet_baseline(findings, baseline)
            self.assertTrue(any("dyn-in-hot-loop" in r for r in regs))


if __name__ == "__main__":
    unittest.main()
