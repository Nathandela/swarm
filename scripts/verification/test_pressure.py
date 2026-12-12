"""Offline pressure guard and measurement controls."""

import os
from pathlib import Path
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import pressure


class PressureTests(unittest.TestCase):
    def test_proc_denial_must_resolve_for_the_same_process(self):
        with patch.object(pressure.sys, 'platform', 'linux'), \
                patch.object(pressure.processes, 'birth', return_value=12), \
                patch.object(pressure.processes, 'alive', side_effect=[True, True, False]), \
                patch.object(pressure.processes, 'sample', side_effect=[
                    PermissionError(), {'fds': 1}, PermissionError(), PermissionError(), PermissionError()
                ]):
            self.assertEqual(pressure.metrics(100, 12)['fds'], 1)
            with self.assertRaises(PermissionError):
                pressure.metrics(100, 12)
            with self.assertRaises(ProcessLookupError):
                pressure.metrics(100, 12)

    def test_refuses_unpinned_full_run(self):
        compile(pressure.WORKER, 'private-claude', 'exec')
        args = ['pressure.py', '--candidate', sys.executable, '--sessions', '64',
                '--out', '/tmp/unused-pressure-receipt']
        with patch('sys.argv', args), patch('sys.stderr'), patch.object(pressure, 'run') as run:
            with self.assertRaises(SystemExit):
                pressure.main()
            run.assert_not_called()

    def test_owner_limits(self):
        self.assertEqual(set(pressure.POPULATIONS), {10, 50, 64, 100, 250})
        for total, (owners, size) in pressure.POPULATIONS.items():
            self.assertLessEqual(size, 64)
            self.assertEqual(owners * size, total)
            if total > 64:
                self.assertEqual(size, 50)

    def test_rejects_changed_birth_and_fd_pressure(self):
        with patch.object(pressure.processes, 'sample', return_value={'fds': 3}), \
                patch.object(pressure.resource, 'getrlimit', return_value=(4, 4)), \
                patch.object(pressure.processes, 'birth', side_effect=[12, 13, 12, 12]):
            with self.assertRaisesRegex(RuntimeError, 'identity changed'):
                pressure.metrics(100, 12)
            with self.assertRaisesRegex(RuntimeError, 'descriptor'):
                pressure.metrics(100, 12)

    def test_rejects_busy_host_before_starting_any_driver(self):
        args = SimpleNamespace(sessions=250, smoke=False, candidate=Path(__file__), scratch=Path('/tmp'))
        with patch.object(pressure.processes, 'check_host', return_value={}) as preflight, \
                patch.object(os, 'getloadavg', return_value=(10_000, 0, 0)), \
                patch.object(pressure, 'stage') as stage:
            with self.assertRaisesRegex(RuntimeError, 'busy host'):
                pressure.run(args, {})
            self.assertGreaterEqual(preflight.call_args.kwargs['extra_processes'], 500)
            stage.assert_not_called()

    def test_disk_usage_counts_only_unique_inodes_and_skips_symlink_targets(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            (path / 'file').write_bytes(b'x' * 1200)
            os.link(path / 'file', path / 'alias')
            (path / 'loop').symlink_to(path)
            observed = pressure.usage(path)
            self.assertEqual(observed['inodes'], 2)
            self.assertEqual(observed['logical'], 1200 + (path / 'loop').lstat().st_size)

    def test_one_failed_cleanup_does_not_strand_other_owners(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = SimpleNamespace(sessions=100, smoke=False, candidate=Path(__file__), scratch=Path(tmp))
            with patch.object(pressure.processes, 'check_host', return_value={}), \
                    patch.object(os, 'getloadavg', return_value=(0, 0, 0)), \
                    patch.object(pressure.fixtures, 'generation', return_value=7), \
                    patch.object(pressure, 'stage', side_effect=[SimpleNamespace(pid=1), OSError()]), \
                    patch.object(pressure, 'cleanup', side_effect=[RuntimeError(), None]) as cleanup:
                with self.assertRaises(RuntimeError):
                    pressure.run(args, {'owners': [], 'sha256': ''})
                self.assertEqual(cleanup.call_count, 2)


if __name__ == '__main__':
    unittest.main()
