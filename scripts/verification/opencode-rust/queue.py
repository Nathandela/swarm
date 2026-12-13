#!/usr/bin/env python3
"""Put one frozen OpenCode development build through real elapsed soak stages."""

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

from processes import alive, birth, check_host, executable, process_identity
from soak import BUDGETS, atomic_json, file_sha

STAGES = (('1h', 3600, 10), ('24h', 86400, 60), ('72h', 259200, 60))
CORE = ('launch.py', 'loopback.py', 'processes.py', 'soak.py', 'queue.py')


def stage_plan(mixed, names):
    if mixed:
        if names is None:
            names = ['24h']
        if names not in (['24h'], ['72h']):
            raise ValueError('the mixed queue requires a single 24h or 72h stage')
    stages = [(name, duration, 45 if mixed else interval)
              for name, duration, interval in STAGES if not names or name in names]
    # Reserve three daily budgets on a mixed 72h run, without raising the in-run disk cap.
    budgets = sum(duration // 86400 if mixed else 1 for _, duration, _ in stages)
    return stages, budgets * BUDGETS['whole_run_disk_bytes']


def check_heartbeat(age, elapsed, wall):
    assert abs(wall - elapsed) < 180, (
        f'possible host suspension or clock change (wall={wall:.1f}s, monotonic={elapsed:.1f}s)')
    assert -1 <= age < 180, f'stale or future stage heartbeat (age={age:.1f}s)'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path, help='private root created by mktemp')
    parser.add_argument('swarm', type=Path)
    parser.add_argument('source')
    parser.add_argument('--opencode', type=Path, help='absolute path to the native OpenCode executable')
    parser.add_argument('--mixed', action='store_true', help='run the mixed workload (24h by default, or --stage 72h)')
    parser.add_argument('--stage', choices=[name for name, _, _ in STAGES], action='append')
    args = parser.parse_args()
    try:
        stages, needed = stage_plan(args.mixed, args.stage)
    except ValueError as error:
        parser.error(str(error))
    mac = sys.platform == 'darwin'
    root, binary = args.root, args.swarm
    selected = args.opencode
    if selected is None:
        default = shutil.which('opencode') if mac else Path.home() / '.local/bin/opencode'
        if default is None:
            parser.error('OpenCode is missing from PATH')
        selected = Path(default)
    if not selected.is_absolute():
        parser.error('the native OpenCode executable path must be absolute')
    native = selected.resolve(strict=True)
    if not native.is_file() or not os.access(native, os.X_OK):
        parser.error('the native OpenCode binary is not executable')
    fixtures = Path(__file__).resolve().parent
    runner = 'run-macos-loopback.sh' if mac else 'run-linux.sh'
    assert root.is_absolute() and root == root.resolve()
    assert root.parent == Path('/private/tmp' if mac else '/dev/shm') and root.name.startswith('oc.')
    assert root.stat().st_uid == os.getuid() and root.stat().st_mode & 0o777 == 0o700
    assert binary == root / 'swarm' and binary.is_file() and not binary.is_symlink() and os.access(binary, os.X_OK)
    assert binary.stat().st_uid == os.getuid() and binary.stat().st_nlink == 1
    if not mac:
        assert fixtures == root
    extras = (fixtures / 'mixed.py', root / 'bin/codex', root / 'bin/claude') if args.mixed else ()
    preflight = check_host(root, required=needed)
    manifest = {str(path): file_sha(path) for path in
                (binary, native, *(fixtures / name for name in (*CORE, runner)), *extras)}
    assert not (root / 'status.json').exists(), 'queue root already used'

    def metadata(duration, interval):
        flags = ['--duration', str(duration), '--interval', str(interval), '--source', args.source]
        return flags + (['--mixed', '--restart-every', '10'] if args.mixed else [])

    for name, duration, interval in stages:
        subprocess.run([sys.executable, '-B', fixtures / 'loopback.py', root / name, binary,
                        *metadata(duration, interval), '--check-arguments'], check=True)

    queue = {'pid': os.getpid(), 'birth': birth(os.getpid()), 'source_sha': args.source,
             'manifest': manifest, 'completed': [], 'planned': [name for name, _, _ in stages],
             'preflight': preflight, 'mixed': args.mixed, 'started_wall': time.time()}
    stop = False

    def cancelled(_signal, _frame):
        nonlocal stop
        stop = True

    signal.signal(signal.SIGTERM, cancelled)
    signal.signal(signal.SIGINT, cancelled)

    def status(**fields):
        queue.update(fields, updated_wall=time.time())
        atomic_json(root / 'status.json', queue)

    def reap(stage, child, witnessed):
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(90)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(5)
        if mac:
            # The guest can write its own registry. Only reap images witnessed in this fixture.
            registered = owned_processes(stage)
            observe_owned(binary, registered, witnessed)
            for (pid, started), image in witnessed.items():
                try:
                    if alive(pid, started) and executable(pid) == image and alive(pid, started):
                        os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    continue
            until = time.monotonic() + 5
            while any(alive(pid, started) for pid, started in registered | witnessed.keys()):
                assert time.monotonic() < until, 'owned process survived reaper'
                time.sleep(0.1)

    # Keep enough real blocks to publish the terminal status even when other VM jobs fill tmpfs.
    reserve = root / 'failure-report.reserve'
    with reserve.open('xb') as stream:
        stream.write(bytes(128 * 1024))
        stream.flush()
        os.fsync(stream.fileno())
    try:
        for name, duration, interval in stages:
            assert not stop, 'queue stopped by signal'
            check_host(root, required=BUDGETS['whole_run_disk_bytes'])
            assert all(file_sha(Path(path)) == digest for path, digest in manifest.items()), 'frozen input changed'
            stage = root / name
            witnessed = {}
            command = [fixtures / runner, stage, binary] if mac else ['sh', fixtures / runner, root, name]
            status(state='running', stage=name)
            start, wall = time.monotonic(), time.time()
            with (root / (name + '.log')).open('xb') as log:
                child = subprocess.Popen([*command, *metadata(duration, interval)], stdin=subprocess.DEVNULL,
                                         stdout=log, stderr=log, start_new_session=True,
                                         env=dict(os.environ, SWARM_OPENCODE_TEST_EXECUTABLE=str(native)))
                try:
                    status(stage_pid=child.pid, stage_birth=birth(child.pid))
                    while child.poll() is None:
                        check_host(root)
                        if mac:
                            observe_owned(binary, owned_processes(stage), witnessed)
                        if os.fstat(log.fileno()).st_size > 4 * 1024 * 1024:
                            raise RuntimeError('stage log exceeded 4 MiB')
                        assert not stop, 'queue stopped by signal'
                        heartbeat = stage / 'heartbeat.json'
                        freshness = time.time() - heartbeat.stat().st_mtime if heartbeat.exists() else time.monotonic() - start
                        elapsed, real = time.monotonic() - start, time.time() - wall
                        check_heartbeat(freshness, elapsed, real)
                        assert max(elapsed, real) <= duration + 180, 'stage deadline exceeded'
                        time.sleep(2)
                finally:
                    reap(stage, child, witnessed)
            if not (stage / 'result.json').is_file():
                raise RuntimeError(f'{name} exited {child.returncode} without result.json; see {name}.log')
            result = json.loads((stage / 'result.json').read_text())
            assert not stop, 'queue stopped by signal'
            if child.returncode or result.get('state') != 'passed' or result.get('cleanup') != 'passed':
                reason = (result.get('error') or result.get('cleanup_error') or result.get('resource_error')
                          or 'invalid terminal status')
                raise RuntimeError(f'{name} failed (exit {child.returncode}, cleanup {result.get("cleanup")}): {reason}')
            check_host(root)
            assert duration <= time.time() - wall <= duration + 180, 'stage wall time out of bounds'
            assert duration <= time.monotonic() - start <= duration + 180, 'stage elapsed time out of bounds'
            assert result['duration_seconds'] == duration <= result['live_elapsed_seconds']
            assert ('mixed' in result) == args.mixed and result['source_sha'] == args.source
            assert result['resource_samples'] >= duration // 5
            assert file_sha(stage / 'resources.jsonl.gz') == result['resources_sha256']
            assert result['swarm_sha256'] == manifest[str(binary)] and result['opencode_sha256'] == manifest[str(native)]
            queue['completed'].append(name)
            status()
        status(state='passed')
    except BaseException as exc:
        reserve.unlink(missing_ok=True)
        status(state='stopped' if stop else 'failed', error=repr(exc)[:4096])
        raise
    finally:
        reserve.unlink(missing_ok=True)


def owned_processes(stage):
    processes = set()
    registry = stage / 'owned.json'
    if registry.is_file():
        processes.update(tuple(pair) for pair in json.loads(registry.read_text()).values())
    for record in (stage / 'state/rust-v1').glob('*/owner.json'):
        try:
            owner = json.loads(record.read_text())
        except FileNotFoundError:
            # A settled minute worker can disappear between enumeration and open.
            continue
        processes.add((owner['pid'], owner['birth']))
        if owner.get('worker_birth'):
            processes.add((owner['worker_pid'], owner['worker_birth']))
    return processes


def observe_owned(binary, registered, witnessed):
    # A detached provider can lose its parent when a stage fails. Remember verified ancestry.
    for identity in list(witnessed):
        if not alive(*identity):
            del witnessed[identity]
    for pid, started in registered:
        if type(pid) is not int or pid <= 1 or type(started) is not int or started <= 0:
            raise ValueError('invalid process registration')
        try:
            actual, parent = process_identity(pid)
            if actual != started:
                continue
            image = executable(pid)
            if image != str(binary):
                if parent <= 1 or (parent, birth(parent)) not in registered or executable(parent) != str(binary):
                    continue
            if process_identity(pid) == (started, parent):
                witnessed[pid, started] = image
        except ProcessLookupError:
            continue


if __name__ == '__main__':
    main()
