"""Check child identity and the Linux thread snapshot with disposable processes."""
import os
import signal
import subprocess
import sys
import time
from unittest.mock import patch

import processes
from processes import birth, child_birth, thread_wait_snapshot


def verify_budget():
    gib = 1 << 30
    counts = dict(critical=False, available_percent=10, tasks=74, task_limit=100, user_tasks=65,
                  user_limit=100, files=74, file_limit=100, fds=74, fd_limit=100)
    disk = processes.shutil.disk_usage('/')
    with patch.object(processes, 'host_counters', side_effect=lambda: counts.copy()), \
            patch.object(processes.shutil, 'disk_usage', return_value=disk._replace(total=60*gib, free=7*gib)):
        assert processes.check_host('/', gib)['available_percent'] == 10
        for change, required, extra in (
            ({'critical': True}, 0, 0), ({'available_percent': 9}, 0, 0),
            ({'files': 75}, 0, 0), ({'fds': 75}, 0, 0), ({'user_tasks': 75}, 0, 0),
            ({}, 0, 1), ({}, gib + 1, 0),
        ):
            with patch.dict(counts, change):
                try:
                    processes.check_host('/', required, extra)
                except RuntimeError as exc:
                    if 'critical' in change or 'available_percent' in change:
                        assert f"available={counts['available_percent']}%" in str(exc)
                        assert f"critical={counts['critical']}" in str(exc)
                    continue
                raise AssertionError('unsafe budget accepted')


def verify_child():
    with subprocess.Popen(['/bin/sleep', '30']) as child:
        try:
            parent = os.getpid()
            started = birth(parent)
            assert child_birth(child.pid, parent, started) == birth(child.pid)
            assert os.path.samefile(processes.executable(child.pid), '/bin/sleep')
            for wrong in ((parent, started + 1), (child.pid, birth(child.pid))):
                try:
                    child_birth(child.pid, *wrong)
                except AssertionError:
                    continue
                raise AssertionError(f'wrong parent identity accepted: {wrong}')
        finally:
            child.kill()


def verify():
    with subprocess.Popen(['/bin/sleep', '30']) as child:
        try:
            started = birth(child.pid)
            child.send_signal(signal.SIGSTOP)
            deadline = time.monotonic() + 3
            snapshot = None
            while time.monotonic() < deadline:
                snapshot = thread_wait_snapshot(child.pid, started)
                if snapshot and any(task['state'] == 'T' for task in snapshot['threads']):
                    break
                time.sleep(0.01)
            else:
                raise AssertionError(f'child stop not observed: {snapshot!r}')
            assert thread_wait_snapshot(child.pid, started + 1) is None
        finally:
            child.kill()
    assert thread_wait_snapshot(child.pid, started) is None


if __name__ == '__main__':
    verify_budget()
    verify_child()
    print('Passed child birth and parent identity fencing')
    if sys.platform == 'linux':
        verify()
        print('Passed stopped thread snapshot and PID birth fencing')
    else:
        print('Skipped Linux procfs thread snapshot')
