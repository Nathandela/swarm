#!/usr/bin/env python3
"""Exercise bounded, offline Rust PTY populations under an independent watchdog."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import re
import resource
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time

from parity_runtime import attach, control, fixtures, read_control, screen_text, send_frame

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / 'opencode-rust'))
import processes

POPULATIONS = {10: (1, 10), 50: (1, 50), 64: (1, 64), 100: (2, 50), 250: (5, 50)}
WORKER = r'''#!/usr/bin/env python3
import os, sys, tty
from pathlib import Path

if '--version' in sys.argv:
    print('2.1.100 (Claude Code)')
    sys.exit(0)
tty.setraw(0)
prefix = Path(__file__).parent.parent / 'effects' / str(os.getpid())
with prefix.open('xb', buffering=0) as log:
    os.write(1, b'fixture ready\r\n')
    for line in sys.stdin.buffer:
        log.write(line)
        if line == b'burst\n':
            block = ('\x1b[1m年e\u0301\x1b[0m\r\n' * 4096).encode()
            for index in range(16):
                sys.stdout.buffer.write(str(index).encode() + block)
        sys.stdout.buffer.write(b'ack ' + line)
        sys.stdout.buffer.flush()
'''


def usage(root):
    seen = set()
    logical = allocated = sockets = 0
    for path in root.rglob('*'):
        try:
            meta = path.lstat()
        except FileNotFoundError:
            continue
        key = meta.st_dev, meta.st_ino
        if key in seen:
            continue
        seen.add(key)
        logical += meta.st_size
        allocated += meta.st_blocks * 512
        sockets += stat.S_ISSOCK(meta.st_mode)
    return dict(logical=logical, allocated=allocated, sockets=sockets, inodes=len(seen))


def metrics(pid, expected):
    if processes.birth(pid) != expected:
        raise RuntimeError('process identity changed before sample')
    try:
        values = processes.sample(pid)
    except PermissionError:
        if sys.platform != 'linux':
            raise
        # Linux can deny /proc/PID/io briefly during exec or exit.
        time.sleep(0.01)
        if not processes.alive(pid, expected):
            raise ProcessLookupError(pid) from None
        values = processes.sample(pid)
    if processes.birth(pid) != expected:
        raise RuntimeError('process identity changed during sample')
    limit = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    if limit > 0 and values['fds'] * 4 >= limit * 3:
        raise RuntimeError('fixture descriptor limit approached')
    return dict(pid=pid, birth=expected, **values)


def drive(root, size, smoke, crash):
    binary, sock = root / 'bin/swarm', root / 'd.sock'
    sessions = {}
    result = {}

    def cli(*args, refuse=False):
        reply = subprocess.run([binary, *args], timeout=15, capture_output=True)
        if refuse:
            assert reply.returncode and b'session limit reached' in reply.stderr
        else:
            assert reply.returncode == 0, args[0]
        return reply.stdout

    def start():
        child = subprocess.Popen([binary, 'daemon'], stdin=subprocess.DEVNULL)
        started = processes.birth(child.pid)

        def hello():
            assert child.poll() is None
            try:
                with socket.socket(socket.AF_UNIX) as conn:
                    conn.settimeout(4)
                    conn.connect(str(sock))
                    control(conn, 'hello', endpoint_id='', protocol_version=1)
                    return read_control(conn)['endpoint_id']
            except (ConnectionRefusedError, FileNotFoundError):
                return None
        endpoint = fixtures.wait_for(hello, 'owner handshake', timeout=15)
        assert endpoint and fixtures.executable(child.pid) == str(binary)
        return child, started, endpoint

    def launch(index, refuse=False):
        ident = cli('spawn', '--cli', 'claude', '--name', f'worker-{index}', '--dir',
                    str(root / 'work'), '--prompt', 'offline', refuse=refuse).decode().strip()
        if refuse:
            return
        namespace, local = ident.split('/')
        assert namespace == endpoint and ident not in sessions
        owner = json.loads((root / 'state/rust-v1' / local / 'owner.json').read_text())
        worker = owner['worker_pid']
        fixtures.wait_for(lambda: (root / 'effects' / str(worker)).exists(), 'worker terminal')
        assert processes.child_birth(worker, owner['pid'], owner['birth']) == owner['worker_birth']
        sessions[ident] = owner
        return ident

    def stop(ident):
        cli('kill', ident)
        assert json.loads(cli('watch', ident, '--until', 'completed', '--timeout', '8s'))['group'] == 'completed'
        owner = sessions.pop(ident)
        for key in ('', 'worker_'):
            fixtures.wait_for(lambda: not processes.alive(owner[key + 'pid'], owner[key + 'birth']),
                              'stopped process reaped', timeout=8)

    def roster():
        rows = json.loads(cli('ls', '--json'))
        return {r['id'] for r in rows if r['status']['Process'] == 'running'}

    def census():
        assert roster() == sessions.keys()
        time.sleep(0.3)  # Allow the roster request handler to release its thread and socket.
        observed = {'daemon': metrics(daemon.pid, started)}
        for i, owner in enumerate(sessions.values()):
            assert fixtures.executable(owner['pid']) == str(binary)
            assert processes.child_birth(owner['worker_pid'], owner['pid'], owner['birth']) == owner['worker_birth']
            for key, role in [('', 'shim'), ('worker_', 'provider')]:
                observed[f'{role}-{i}'] = metrics(owner[key + 'pid'], owner[key + 'birth'])
        return observed

    release = json.loads(cli('release-info'))
    result['source'] = release['source']
    result['version'] = release['version']
    daemon, started, endpoint = start()
    assert json.loads(cli('ls', '--json')) == []
    result['endpoint'] = endpoint
    for n in range(size):
        launch(n)
    if size == 64:
        before = set((root / 'effects').iterdir())
        launch(size, refuse=True)
        assert before == set((root / 'effects').iterdir()) and roster() == sessions.keys()
        stop(next(reversed(sessions)))
        launch(size + 1)
        result['refused_excess_and_reused_slot'] = True

    result['full'] = census()
    fixtures.write_json(root / 'ready', result)
    fixtures.wait_for((root / 'go').exists, 'concurrent population', timeout=600)
    if crash:
        os._exit(17)

    first, second = list(sessions)[:2]
    blocked, _, _ = attach(sock, first)
    with blocked:
        blocked.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        send_frame(blocked, 3, b'burst\n')
        healthy, fields, _ = attach(sock, second)
        with healthy:
            for index in range(4):
                control(healthy, 'resize', cols=90 + index, rows=24, **fields)
                send_frame(healthy, 3, f'ping-{index}\n'.encode())
            fixtures.wait_for(lambda: b'ack ping-3' in cli('peek', second), 'independent output')
            control(healthy, 'detach', **fields)
        time.sleep(1 if smoke else 30)
    fixtures.wait_for(lambda: b'ack burst' in cli('peek', first), 'output drained', timeout=20)
    if (daemon.poll() is not None or processes.birth(daemon.pid) != started
            or fixtures.executable(daemon.pid) != str(binary)):
        raise RuntimeError('refusing to signal unverified owner')
    daemon.kill()
    daemon.wait(timeout=5)
    daemon, started, next_endpoint = start()
    assert endpoint == next_endpoint
    result['restored'] = census()
    for ident, expected in [(first, b'burst\n'), (second, b'ping-0\nping-1\nping-2\nping-3\n')]:
        receipt = root / 'effects' / str(sessions[ident]['worker_pid'])
        assert receipt.read_bytes() == expected
        conn, fields, snapshot = attach(sock, ident)
        with conn:
            assert 'ack ' + expected.decode().splitlines()[-1] in screen_text(snapshot)
            control(conn, 'detach', **fields)

    for ident in list(sessions)[1:]:
        stop(ident)

    def cycle(index):
        conn, fields, _ = attach(sock, first)
        with conn:
            control(conn, 'detach', **fields)
            assert read_control(conn)['op'] == 'detach'
        stop(launch(index))

    cycle(1000)
    time.sleep(1 if smoke else 60)
    result['warm'] = census()
    result['cycles'] = 2 if smoke else 100
    for index in range(result['cycles']):
        cycle(1001 + index)
    time.sleep(1 if smoke else 60)
    result['drained'] = census()
    fixtures.write_json(root / 'result', result)
    if not smoke:
        for role, row in result['drained'].items():
            for field in ('pid', 'birth', 'threads', 'fds'):
                assert row[field] == result['warm'][role][field], (role, field)
    stop(first)
    assert daemon.poll() is None and processes.birth(daemon.pid) == started
    assert fixtures.executable(daemon.pid) == str(binary)
    daemon.terminate()
    daemon.wait(timeout=8)


def stage(root, args, size, digest):
    for name in ('bin', 'bin/parity', 'bin/opencode-rust', 'home', 'runtime', 'tmp', 'work', 'state', 'effects'):
        (root / name).mkdir(mode=0o700)
    for name in ('pressure.py', 'parity_runtime.py', 'parity_ipc.py', 'parity/swarm-parity', 'opencode-rust/processes.py'):
        shutil.copyfile(HERE / name, root / 'bin' / name)
    binary = root / 'bin/swarm'
    shutil.copyfile(args.candidate, binary)
    binary.chmod(0o700)
    assert fixtures.hash_file(binary) == digest
    agent = root / 'bin/claude'
    agent.write_text(WORKER)
    agent.chmod(0o700)
    # Shims must share a PID namespace with the replacement daemon on Linux.
    command = [*fixtures.guard(root), sys.executable, '-B', '-c',
               'import pressure,sys; pressure.drive(pressure.HERE.parent,int(sys.argv[1]),sys.argv[2]=="1",sys.argv[3]=="1")',
               str(size), str(int(args.smoke)), str(int(args.driver_exit))]
    with (root / 'driver.log').open('wb') as log:
        return subprocess.Popen(command, cwd=root / 'bin', env=fixtures.environment(root),
                                stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)


def cleanup(root, arm, previous):
    child = arm.pop('driver', None)
    if child is not None:
        child.poll()
        arm['cleanup'] = fixtures.reap(root, arm.pop('identity'), previous)
        child.wait(timeout=5)
        if child.returncode and child.returncode != 17:
            with (root / 'driver.log').open('rb') as log:
                log.seek(max(0, os.fstat(log.fileno()).st_size - 4096))
                errors = log.read().decode(errors='replace')
            arm['failed_at'] = re.findall(r'pressure.py", line (\d+)', errors)
            arm['exception'] = re.findall(r'^([a-zA-Z]*Error):', errors, re.M)
        measurement = root / ('ready' if child.returncode == 17 else 'result')
        if measurement.exists():
            arm['measurements'] = json.loads(measurement.read_text())
        if arm['cleanup']['remaining']:
            raise RuntimeError('fixture processes survived')
    shutil.rmtree(root)


def run(args, result):
    count, size = POPULATIONS[args.sessions] if args.sessions else (1, 2)
    arms = []
    deadline = time.monotonic() + (120 + 4 * size if args.smoke else 3600)
    result['preflight'] = processes.check_host(args.scratch, required=count * args.candidate.stat().st_size,
                                                extra_processes=count * (2 * size + 5))
    if (not args.smoke or size >= 50) and os.getloadavg()[0] > (os.cpu_count() or 1):
        raise RuntimeError('busy host')
    with ExitStack() as cleanups:
        for _ in range(count):
            root = Path(tempfile.mkdtemp(prefix='pr-', dir=args.scratch))
            arm = dict(samples=[])
            result['owners'].append(arm)
            arms.append((root, arm, {}))
            cleanups.callback(cleanup, *arms[-1])
            child = stage(root, args, size, result['sha256'])
            arm['driver'] = child
            arm['identity'] = (child.pid, fixtures.generation(child.pid))
            assert arm['identity'][1] is not None
        released = False
        next_sample = 0
        while True:
            if time.monotonic() > deadline:
                raise TimeoutError('pressure watchdog')
            now = time.monotonic()
            if now >= next_sample:
                host = processes.check_host(args.scratch)
                for root, arm, previous in arms:
                    rows = {}
                    for pid, generation in fixtures.owned(root, arm['identity'], previous).items():
                        try:
                            if generation and fixtures.generation(pid) == generation:
                                birth = (int(generation) if sys.platform == 'linux'
                                         else generation[0] * 1_000_000 + generation[1])
                                observed = metrics(pid, birth)
                                if fixtures.generation(pid) == generation:
                                    rows[pid] = observed
                        except (ProcessLookupError, FileNotFoundError):
                            continue
                    arm['samples'].append(dict(time=now, host=host, processes=rows, disk=usage(root),
                                               load=os.getloadavg()))
                next_sample = now + 5
            if not released and all((root / 'ready').exists() for root, _, _ in arms):
                endpoints = {json.loads((root / 'ready').read_text())['endpoint'] for root, _, _ in arms}
                assert len(endpoints) == count
                released = True
                for root, _, _ in arms:
                    (root / 'go').touch()
            exits = [arm['driver'].poll() for _, arm, _ in arms]
            if any(code not in (None, 17 if args.driver_exit else 0) for code in exits):
                raise RuntimeError('pressure driver failed')
            if None not in exits:
                assert released
                break
            time.sleep(0.2)
    assert all('measurements' in arm for arm in result['owners'])
    if not args.driver_exit and any(arm['cleanup']['reaped'] for arm in result['owners']):
        raise RuntimeError('normal exit left processes for the watchdog')
    result['result'] = 'calibrated' if args.smoke else 'passed'


def main():
    if not __debug__:
        raise RuntimeError('pressure assertions must be enabled')
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--candidate', required=True, type=fixtures.binary_path)
    parser.add_argument('--candidate-sha256', help='trusted executable digest, required for full trials')
    parser.add_argument('--out', required=True, type=Path)
    parser.add_argument('--scratch', type=Path, default=Path('/tmp').resolve())
    parser.add_argument('--driver-exit', action='store_true', help='exercise watchdog reaping after an abrupt driver exit')
    parser.add_argument('--smoke', action='store_true', help='short calibration with 2, 10 or 50 sessions')
    parser.add_argument('--sessions', type=int, choices=POPULATIONS)
    args = parser.parse_args()
    if not args.smoke and not args.sessions:
        parser.error('provide --sessions or --smoke')
    if args.smoke and args.sessions not in (None, 10, 50):
        parser.error('calibration supports one owner with up to 50 workers')
    args.scratch = args.scratch.resolve(strict=True)
    if args.out.exists() or not args.out.parent.is_dir() or len(os.fsencode(args.scratch)) > 30:
        parser.error('require a fresh evidence path and a short private scratch parent')
    digest = fixtures.hash_file(args.candidate)
    if (not args.smoke or args.candidate_sha256 is not None) and digest != args.candidate_sha256:
        parser.error('require a matching --candidate-sha256')
    result = dict(result='incomplete', smoke=args.smoke, driver_exit=args.driver_exit, sessions=args.sessions or 2,
                  sha256=digest, platform=platform.platform(), owners=[])

    def interrupt(number, frame):
        raise InterruptedError('pressure watchdog interrupted')

    signal.signal(signal.SIGTERM, interrupt)
    try:
        run(args, result)
    except BaseException as error:
        result.update(error=type(error).__name__)
        raise
    finally:
        fixtures.write_json(args.out, result, replace=False)


if __name__ == '__main__':
    main()
