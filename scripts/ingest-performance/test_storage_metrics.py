"""Focused checks for paced local-store datasets, counters and persisted-only recovery."""
import argparse
import hashlib
import json
import os
import pathlib
import shutil
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import mixed
import run
import storage_metrics as metrics
import sustained


class StorageTests(unittest.TestCase):
    def test_baselines(self):
        for case in json.loads(pathlib.Path(__file__).with_name('storage-baselines.json').read_text()):
            runner = mixed if case['runner'] == 'mixed.py' else sustained
            argv = [case['runner'], '--baseline', '/bin/true', '--candidate', '/bin/true',
                    '--output', 'unused', *case['arguments']]
            with patch.object(sys, 'argv', argv), patch('builtins.print'), \
                 patch.object(runner, 'run_experiments') as experiment, \
                 patch.object(runner, 'exercise', return_value={}) as exercise:
                runner.main()
                args, action, restart = experiment.call_args.args
                action(1, 2, None)
                workload = exercise.call_args.kwargs
                self.assertEqual(hashlib.sha256(workload['payload']).hexdigest(), case['payload_sha256'])
                self.assertEqual(workload['stream_count'], args.streams)
                with patch.object(sustained, 'verify_requests',
                                  side_effect=lambda port, stream, rows, ids: rows * len(ids)):
                    self.assertEqual(restart(1), case['rows_including_warmup'])

    def test_storage_scope_and_quantiles(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for name, size in [('a/date=1/a.parquet', 30), ('b/b.parquet', 10),
                               ('a/c.parquet', 20), ('other/d.parquet', 100), ('b/.schema', 50)]:
                path = root / 'data' / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(bytes(size))
            result = metrics.storage_summary(root, ['a', 'b'], 10,
                                             dict(read_bytes=10, write_bytes=20, syscw=1),
                                             dict(read_bytes=30, write_bytes=120, syscw=4))
            self.assertEqual(result['disk_write_bytes_per_row'], 10)
            self.assertEqual(result['disk_read_bytes_per_row'], 2)
            self.assertEqual(result['syscw'], 3)
            self.assertEqual(result['parquet_bytes_per_row'], 6)
            self.assertEqual(result['parquet_files'], dict(count=3, total_bytes=60, min_bytes=10,
                             p50_bytes=20, p95_bytes=20, p99_bytes=20, max_bytes=30))

    def test_logs_and_syscalls(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'log'
            group = ('Converted Arrow group stream=a encode_close_ms=12 sync_all_ms=2 '
                     'journal_ms=3 publish_wait_ms=0 groups_converted=1\n')
            path.write_text('writing schema to path - "/tmp/staging/a/.schema"\n'
                            + group * 2 + group.replace('stream=a', 'stream=ab'))
            self.assertEqual(metrics.conversion_summary(path, ['a'])['a'],
                             dict(groups=2, schema_writes=1, encode_close_ms=24, sync_all_ms=4,
                                  journal_ms=6, publish_wait_ms=0))
            path.write_text('calls syscall\n2 fsync\n1 fdatasync\n4 write\n5 writev\n12 total\n')
            result = metrics.syscall_summary(path)
            self.assertEqual((result['sync_calls'], result['write_calls']), (3, 9))
            path.write_text('2 fsync\n')
            with self.assertRaises(ValueError):
                metrics.syscall_summary(path)

    def test_restart_identity(self):
        args = argparse.Namespace(seconds=1, requests_per_second=3, streams=2)
        def rows(i):
            return dict(request_id=f'{i:08d}', n=3, unique_rows=3, lo=0, hi=2)
        even, odd = ([rows(i) for i in range(start, 11, 2)] for start in range(2))
        for change in (None, dict(request_id='00000000'), dict(unique_rows=2), dict(hi=3)):
            second = [dict(odd[0], **(change or {})), *odd[1:]]
            with patch.object(run, 'request', side_effect=[json.dumps(even), json.dumps(second)]) as query:
                if change:
                    with self.assertRaisesRegex(AssertionError, 'identity mismatch'):
                        sustained.verify_restart(1, args, 'bench', 3)
                else:
                    self.assertEqual(sustained.verify_restart(1, args, 'bench', 3), 33)
                for i, call in enumerate(query.call_args_list):
                    self.assertIn(f'FROM bench{i:02d} ', json.loads(call.args[3])['query'])

    @unittest.skipUnless(shutil.which('strace') and hasattr(os, 'pidfd_open'), 'Linux strace required')
    def test_traced_arm_restarts_with_empty_staging(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            binary = root / 'server'
            binary.write_text("""#!/usr/bin/env python3
import os, signal
from http.server import HTTPServer, BaseHTTPRequestHandler
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
signal.signal(signal.SIGINT, lambda *_: exit(0))
with open('data/persisted', 'ab') as f:
    f.write(b'x')
    f.flush()
    os.fsync(f)
HTTPServer(('127.0.0.1', int(os.environ['P_ADDR'].split(':')[1])), Handler).serve_forever()
""")
            binary.chmod(0o700)
            arm = root / 'pair0-baseline'
            def action(port, pid):
                self.assertEqual(pathlib.Path(f'/proc/{pid}/cwd').resolve(), arm)
                (arm / 'staging' / 'sentinel').touch()
                return dict(streams=['a'])
            def restart(port):
                self.assertTrue((arm / 'staging-drained' / 'sentinel').exists())
                self.assertFalse(list((arm / 'staging').iterdir()))
                self.assertEqual((arm / 'data' / 'persisted').read_bytes(), b'xx')
            result = run.run_arm(binary, root, 'baseline', 0, [], '', action, restart, trace_io=True)
            self.assertTrue(result['persisted_only_restart_verified'])
            self.assertEqual(result['syscalls']['sync_calls'], 1)
            self.assertGreater(result['syscalls']['write_calls'], 0)
