"""Exercise queue selection and watchdog failures without native workers or a full disk."""
import contextlib
import errno
from importlib.util import module_from_spec, spec_from_file_location
import io
import json
from pathlib import Path
import sys
import tempfile
from unittest.mock import patch

from processes import alive

spec = spec_from_file_location("soak_queue", Path(__file__).with_name("queue.py"))
queue = module_from_spec(spec)
spec.loader.exec_module(queue)


def verify_plan():
    queue.check_heartbeat(10, 60, 60)
    for age, elapsed, wall, reason in ((601, 5, 601, 'suspension'), (180, 200, 200, 'stale')):
        try:
            queue.check_heartbeat(age, elapsed, wall)
        except AssertionError as error:
            assert reason in str(error)
        else:
            raise AssertionError('invalid clock or heartbeat accepted')
    cap = queue.BUDGETS['whole_run_disk_bytes']
    assert queue.stage_plan(False, None) == (list(queue.STAGES), 3 * cap)
    assert queue.stage_plan(True, None) == queue.stage_plan(True, ['24h']) == ([('24h', 86400, 45)], cap)
    assert queue.stage_plan(True, ['72h']) == ([('72h', 259200, 45)], 3 * cap)
    for bad in (['1h'], ['24h', '72h'], ['72h', '72h']):
        args = ['queue.py', '/invalid', '/invalid/swarm', 'a' * 40, '--mixed']
        for stage in bad:
            args.extend(['--stage', stage])
        with patch.object(sys, 'argv', args), patch.object(queue.subprocess, 'Popen') as spawn, \
                contextlib.redirect_stderr(io.StringIO()) as stderr:
            try:
                queue.main()
            except SystemExit as error:
                assert error.code == 2 and 'single 24h or 72h' in stderr.getvalue()
            else:
                raise AssertionError('invalid mixed stages accepted')
            spawn.assert_not_called()


def verify_ancestry():
    identities = {10: (110, 1), 20: (120, 10), 30: (130, 1), 40: (141, 10)}
    images = {10: '/private/swarm', 20: '/shared/native', 30: '/shared/native'}
    with (
        patch.object(queue, 'process_identity', side_effect=identities.__getitem__),
        patch.object(queue, 'birth', side_effect=lambda pid: identities[pid][0]),
        patch.object(queue, 'executable', side_effect=images.__getitem__),
    ):
        observed = {}
        queue.observe_owned(Path('/private/swarm'), {(pid, pid + 100) for pid in identities}, observed)
        assert observed == {(10, 110): '/private/swarm', (20, 120): '/shared/native'}


def verify(root, pressure=False, early=None):
    app = root / "swarm"
    native = root / ".local/bin/opencode"
    native.parent.mkdir(parents=True)
    native.touch(mode=0o700)
    app.touch(mode=0o700)
    for fixture in queue.CORE:
        (root / fixture).touch()
    runner = root / ("run-macos-loopback.sh" if sys.platform == "darwin" else "run-linux.sh")
    runner.write_text("#!/bin/sh\nexec /bin/sleep 60\n")
    if early:
        stage = root / '1h'
        stage.mkdir()
        (stage / 'result.json').write_text(json.dumps({
            'state': 'failed', early: 'fixture failure', 'cleanup': 'passed',
        }))
        runner.write_text("#!/bin/sh\nexit 1\n")
    runner.chmod(0o700)
    atomic = queue.atomic_json

    def full_at_registration(path, status):
        if not (pressure or early) and status.get("stage_pid") and status["state"] == "running":
            assert (root / "failure-report.reserve").stat().st_size >= 4096
            raise OSError(errno.ENOSPC, "injected storage exhaustion")
        if status["state"] == "failed":
            assert not (root / "failure-report.reserve").exists()
        atomic(path, status)

    with (
        patch.object(queue, "__file__", str(root / "queue.py")),
        patch.object(queue, "BUDGETS", {"whole_run_disk_bytes": 1}),
        patch.object(queue, "check_host", side_effect=None if early else [{}, {}, RuntimeError('host memory pressure')], return_value={}),
        patch.object(queue, "atomic_json", side_effect=full_at_registration),
        patch.object(sys, "argv", ["queue.py", str(root), str(app), "a"*40,
                                   "--stage", "1h", "--opencode", str(native)]),
    ):
        try:
            queue.main()
        except OSError as error:
            assert not pressure and error.errno == errno.ENOSPC
        except RuntimeError as error:
            if early:
                assert 'fixture failure' in str(error), error
            else:
                assert pressure and str(error) == 'host memory pressure'
        else:
            raise AssertionError("stage registration unexpectedly succeeded")

    status = json.loads((root / "status.json").read_text())
    assert status["state"] == "failed" and status["completed"] == []
    if early:
        assert 'fixture failure' in status['error']
    assert status["manifest"][str(native)] == queue.file_sha(native)
    assert not alive(status["stage_pid"], status["stage_birth"])


if __name__ == "__main__":
    verify_plan()
    verify_ancestry()
    parent = "/private/tmp" if sys.platform == "darwin" else "/dev/shm"
    for pressure in (False, True):
        with tempfile.TemporaryDirectory(prefix="oc.", dir=parent) as tmp:
            verify(Path(tmp), pressure)
    for reason in ('error', 'resource_error'):
        with tempfile.TemporaryDirectory(prefix="oc.", dir=parent) as tmp:
            verify(Path(tmp), early=reason)
    print("Passed mixed cadence, ancestry, ENOSPC, host pressure, terminal status and child cleanup")
