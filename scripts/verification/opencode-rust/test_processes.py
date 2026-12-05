"""Check child identity and the Linux thread snapshot with disposable processes."""
import os
import signal
import subprocess
import sys
import time

from processes import birth, child_birth, thread_wait_snapshot


def verify_child():
    with subprocess.Popen(['/bin/sleep', '30']) as child:
        try:
            parent = os.getpid()
            started = birth(parent)
            assert child_birth(child.pid, parent, started) == birth(child.pid)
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
    verify_child()
    print('Passed child birth and parent identity fencing')
    if sys.platform == 'linux':
        verify()
        print('Passed stopped thread snapshot and PID birth fencing')
    else:
        print('Skipped Linux procfs thread snapshot')
