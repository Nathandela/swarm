"""Kernel process identity and resource measurements on macOS and Linux."""

import ctypes
import os
from pathlib import Path
import sys


if sys.platform == 'darwin':
    libc = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True)
    timebase = (ctypes.c_uint32 * 2)()
    assert ctypes.CDLL(None).mach_timebase_info(timebase) == 0 and all(timebase)
    seconds_per_tick = timebase[0] / timebase[1] * 1e-9
    libc.proc_pidinfo.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.c_uint64,
                                 ctypes.c_void_p, ctypes.c_int)
    libc.proc_pid_rusage.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.c_void_p)

    def proc_info(pid, flavor, buffer):
        ctypes.set_errno(0)
        size = libc.proc_pidinfo(pid, flavor, 0, buffer, ctypes.sizeof(buffer))
        if size <= 0:
            code = ctypes.get_errno()
            if code == 3:
                raise ProcessLookupError(pid)
            raise OSError(code, f'proc_pidinfo({pid}, {flavor}) failed')
        return size

    def process_identity(pid):
        # proc_bsdinfo begins with uint32_t fields and ends with aligned uint64_t timestamps.
        data = (ctypes.c_uint64 * 17)()
        assert proc_info(pid, 3, data) == ctypes.sizeof(data), 'unexpected proc_bsdinfo size'
        parent = ctypes.cast(data, ctypes.POINTER(ctypes.c_uint32))[4]
        return data[15] * 1000000 + data[16], parent

    def sample(pid):
        # struct proc_taskinfo starts with six uint64_t fields and twelve int32_t fields.
        data = (ctypes.c_uint64 * 12)()
        assert proc_info(pid, 4, data) == ctypes.sizeof(data), 'unexpected proc_taskinfo size'
        descriptors = (ctypes.c_uint64 * 16384)()
        fd_bytes = proc_info(pid, 1, descriptors)
        assert fd_bytes < ctypes.sizeof(descriptors) and fd_bytes % 8 == 0
        usage = (ctypes.c_uint64 * 20)()
        assert libc.proc_pid_rusage(pid, 2, usage) == 0, 'proc_pid_rusage failed'
        return {'read_bytes': usage[18], 'written_bytes': usage[19],
                'rss_bytes': data[1], 'cpu_seconds': (data[2] + data[3]) * seconds_per_tick,
                'fds': fd_bytes // 8, 'threads': data[10] >> 32}
else:
    def proc_stat(pid):
        try:
            return Path(f'/proc/{pid}/stat').read_text().rsplit(') ', 1)[1].split()
        except FileNotFoundError as exc:
            raise ProcessLookupError(pid) from exc

    def process_identity(pid):
        fields = proc_stat(pid)
        return int(fields[19]), int(fields[1])

    def sample(pid):
        fields = proc_stat(pid)
        ticks = os.sysconf('SC_CLK_TCK')
        usage = dict(row.split(': ', 1) for row in Path(f'/proc/{pid}/io').read_text().splitlines())
        return {'read_bytes': int(usage['read_bytes']), 'written_bytes': int(usage['write_bytes']),
                'rss_bytes': int(fields[21]) * os.sysconf('SC_PAGE_SIZE'),
                'cpu_seconds': (int(fields[11]) + int(fields[12])) / ticks,
                'fds': len(os.listdir(f'/proc/{pid}/fd')), 'threads': int(fields[17])}


def birth(pid):
    return process_identity(pid)[0]


def alive(pid, started):
    try:
        return birth(pid) == started
    except ProcessLookupError:
        return False


def child_birth(pid, parent, parent_started):
    assert alive(parent, parent_started), 'claimed parent birth changed before child observation'
    started, observed_parent = process_identity(pid)
    assert observed_parent == parent and started > 0, (pid, parent, observed_parent, started)
    assert alive(parent, parent_started), 'claimed parent birth changed during child observation'
    return started


def thread_wait_snapshot(pid, started):
    """Sample Linux thread states and cumulative scheduler counters for a verified process."""
    if sys.platform != 'linux':
        return None
    tasks = Path(f'/proc/{pid}/task')
    try:
        if not alive(pid, started):
            return None
        task_ids = sorted(int(task.name) for task in tasks.iterdir())
    except OSError:
        return None
    threads = []
    for tid in task_ids[:32]:
        task = tasks / str(tid)
        try:
            stat = (task / 'stat').read_text().rsplit(') ', 1)[1].split()
            channel = (task / 'wchan').read_text().strip()
            wait = (task / 'schedstat').read_text().split()
            threads.append({'tid': tid, 'state': stat[0], 'major_faults': int(stat[9]),
                            'wait_channel': channel, 'run_ns': int(wait[0]),
                            'run_queue_ns': int(wait[1])})
        except (OSError, IndexError, ValueError):
            continue
    try:
        if alive(pid, started):
            return {'total_threads': len(task_ids), 'threads': threads}
    except OSError:
        return None
    return None
