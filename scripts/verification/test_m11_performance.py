"""Check measurement evidence without creating real owners or timing a busy machine."""
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import m11_performance as perf
import m11_post_dial


class Measurements(unittest.TestCase):
    def test_nearest_rank_and_incomplete_trials(self):
        samples = list(range(25, 0, -1))
        stats = perf.describe(samples, 25)
        self.assertEqual([stats[k] for k in ('p50', 'p95', 'p99', 'max')], [13, 24, 25, 25])
        self.assertEqual(stats['samples'], samples)
        for values in ([], [1], [1, -1], [1, float('nan')], [1, float('inf')]):
            with self.assertRaises(ValueError):
                perf.describe(values, 2)

    def test_metadata_layout_is_explicit(self):
        with tempfile.TemporaryDirectory() as root:
            for decoder, expected in [('go', 12), ('rust', 34)]:
                arm = perf.Arm(decoder, root)
                for name, data in [('demo/meta.json', {'shim_pid': 12}), ('rust-v1/demo/owner.json', {'pid': 34})]:
                    path = arm.root / 'state' / name
                    path.parent.mkdir(parents=True)
                    path.write_text(json.dumps(data))
                self.assertEqual(arm.owner('owner/demo'), expected)

    def test_scratch_requires_clean_reap(self):
        with tempfile.TemporaryDirectory() as root, patch.object(perf.fixtures, 'reap') as reap:
            arm = perf.Arm('rust', root)
            reap.return_value = {'remaining': [123]}
            with self.assertRaises(AssertionError):
                arm.close()
            self.assertTrue(arm.root.exists())
            reap.return_value = {'remaining': []}
            arm.close()
            self.assertFalse(arm.root.exists())

    def test_post_dial_rejects_mismatched_pin_before_launch(self):
        with tempfile.TemporaryDirectory() as root, patch.object(perf, 'Arm') as make:
            out = Path(root) / 'post.json'
            args = ['m11_post_dial', '--candidate', sys.executable, '--candidate-source', 'a' * 40,
                    '--test', sys.executable, '--test-sha256', '0' * 64, '--out', str(out)]
            with patch.object(sys, 'argv', args), self.assertRaisesRegex(ValueError, 'SHA-256'):
                m11_post_dial.main()
            make.assert_not_called()
            self.assertEqual(json.loads(out.read_text())['result'], 'failed')

    def test_gates_and_alternating_order(self):
        binary = Path(sys.executable).resolve()
        digest = perf.fixtures.hash_file(binary)
        with tempfile.TemporaryDirectory() as root, patch.object(perf, 'Arm') as make, \
                patch.object(perf.fixtures, 'table'), patch.object(perf, 'time') as clock:
            clock.monotonic.side_effect = range(0, 1200, 60)
            arm = make.return_value
            arm.echo.side_effect = lambda count: [1] * count
            arm.cycles.return_value = {}
            arm.processes.return_value = {'daemon': (1, 1, {'cpu_seconds': 0})}
            arm.close.return_value = {'remaining': []}
            arm.paint.return_value = 1

            def run(*args):
                out = Path(root) / f'{make.call_count}.json'
                argv = ['m11_performance', '--reference', str(binary), '--reference-source', 'a' * 40,
                        '--candidate', str(binary), '--candidate-source', 'b' * 40, '--out', str(out),
                        '--quiet-host', *args]
                with patch.object(sys, 'argv', argv):
                    perf.main()
                return json.loads(out.read_text())

            unpinned = run()
            self.assertEqual(unpinned['result'], 'calibrated')
            self.assertEqual(unpinned['arm']['reference']['decoder'], 'go')
            pins = ['--reference-sha256', digest, '--candidate-sha256', digest]
            receipt = run(*pins, '--candidate-first', '--reference-kind', 'rust')
            self.assertEqual(receipt['result'], 'passed')
            self.assertEqual(receipt['arm']['reference']['decoder'], 'rust')
            self.assertEqual(receipt['order']['echo'], ['candidate', 'reference'])
            self.assertEqual(receipt['order']['idle'], ['reference', 'candidate'])
            self.assertEqual(receipt['order']['paint_first'][:3], ['candidate', 'reference', 'candidate'])
            self.assertEqual(run(*pins, '--smoke')['result'], 'calibrated')
            arm.paint.return_value = perf.BUDGETS['paint_ms']
            self.assertEqual(run(*pins)['result'], 'failed')
            with self.assertRaisesRegex(ValueError, 'SHA-256'):
                run('--reference-sha256', '0' * 64)


if __name__ == '__main__':
    unittest.main()
