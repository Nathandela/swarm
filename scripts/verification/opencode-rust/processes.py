"""Kernel process identity and resource measurements on macOS and Linux."""

import ctypes
import os
from pathlib import Path
import resource
import shutil
import subprocess
import sys


if not __debug__:
    raise SystemExit('assertions enforce qualification gates')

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


def executable(pid):
    if sys.platform == 'darwin':
        path = ctypes.create_string_buffer(4096)
        ctypes.set_errno(0)
        if libc.proc_pidpath(pid, path, len(path)) <= 0:
            if ctypes.get_errno() == 3:
                raise ProcessLookupError(pid)
            raise OSError(ctypes.get_errno(), 'proc_pidpath failed')
        return os.fsdecode(path.value)
    try:
        return os.readlink(f'/proc/{pid}/exe')
    except FileNotFoundError as exc:
        raise ProcessLookupError(pid) from exc


def host_counters():
    # Count real UIDs only. Linux charges threads to RLIMIT_NPROC.
    mac = sys.platform == 'darwin'
    rows = subprocess.check_output(
        ['/bin/ps', '-A', '-o', 'ruid=' if mac else 'ruid=,nlwp='],
        text=True, timeout=3, env={'LC_ALL': 'C'}).splitlines()
    processes = [tuple(map(int, line.split())) for line in rows]
    user = sum(1 if mac else row[1] for row in processes if row[0] == os.getuid())
    if mac:
        level, percent, maximum, files, file_limit = map(int, subprocess.check_output(
            ['/usr/sbin/sysctl', '-n', 'kern.memorystatus_vm_pressure_level',
             'kern.memorystatus_level', 'kern.maxproc', 'kern.num_files', 'kern.maxfiles'],
            text=True, timeout=3).split())
        critical = level not in (1, 2)
        tasks = len(processes)
    else:
        info = {line.split(':')[0]: int(line.split()[1])
                for line in Path('/proc/meminfo').read_text().splitlines()}
        percent = 100 * info['MemAvailable'] // info['MemTotal']
        # Stop if the whole system spent at least 10% of the last 10 s stalled on memory.
        psi = Path('/proc/pressure/memory')
        critical = psi.exists() and any(
            line.startswith('full ') and float(line.split()[1].split('=')[1]) >= 10
            for line in psi.read_text().splitlines())
        tasks = sum(row[1] for row in processes)
        maximum = min(int(Path('/proc/sys/kernel', key).read_text())
                      for key in ('threads-max', 'pid_max'))
        files, unused, file_limit = map(int, Path('/proc/sys/fs/file-nr').read_text().split())
        files -= unused
    return dict(available_percent=percent, critical=critical, tasks=tasks,
                task_limit=maximum, files=files, file_limit=file_limit,
                user_tasks=user, user_limit=resource.getrlimit(resource.RLIMIT_NPROC)[0],
                fds=sample(os.getpid())['fds'], fd_limit=resource.getrlimit(resource.RLIMIT_NOFILE)[0])


def check_host(scratch, required=0, extra_processes=0):
    """Check host budgets outside the fixture's PID and mount namespaces."""
    state = host_counters()
    if state['critical'] or not 10 <= state['available_percent'] <= 100:
        raise RuntimeError(f"host memory pressure (available={state['available_percent']}%, "
                           f"critical={state['critical']})")
    for metric, cap, extra in (
        ('tasks', 'task_limit', extra_processes), ('user_tasks', 'user_limit', extra_processes),
        ('files', 'file_limit', 0), ('fds', 'fd_limit', 0),
    ):
        if state[cap] != resource.RLIM_INFINITY and (state[metric] + extra) * 4 >= state[cap] * 3:
            raise RuntimeError(f'host {metric} budget exhausted')
    scratch = Path(scratch)
    for volume, path in [('host', Path('/')), ('scratch', scratch)]:
        disk = shutil.disk_usage(path)
        floor = max(5 << 30, (disk.total + 9) // 10)
        if volume == 'scratch' and path.is_relative_to('/dev/shm') and path.stat().st_dev != Path('/').stat().st_dev:
            floor = 1 << 30
        if disk.free < floor + (required if volume == 'scratch' else 0):
            raise RuntimeError(f'insufficient {volume} capacity')
        state[volume + '_free'] = disk.free
    return state
