"""Sustained, localhost-only native OpenCode operations and crash recovery."""

from collections import Counter
import errno
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import signal
import socket
import sqlite3
import stat
import statistics
import subprocess
import threading
import time

from launch import history_page
from processes import alive, birth, executable, process_identity, sample, thread_wait_snapshot

MIB = 1024 * 1024
BUDGETS = {'swarm_rss_bytes': 256 * MIB, 'swarm_fds': 128, 'swarm_disk_bytes': 256 * MIB,
           'whole_run_disk_bytes': 512 * MIB, 'dispatch_seconds': 30, 'rejoin_seconds': 15}
OUTCOME_UNKNOWN = 'Native semantic submission outcome is unknown; inspect --status'


def dispatch_prompt(cli, wait, session, operation, text, persisted, begin):
    deadline = begin + BUDGETS['dispatch_seconds']

    def remaining():
        return max(0, deadline - time.monotonic())

    text_hash = hashlib.sha256(text.encode()).hexdigest()

    def recorded():
        try:
            record = json.loads(persisted.read_text())
        except (FileNotFoundError, ValueError):
            return None
        if not isinstance(record, dict):
            return None
        receipt = record.get('receipt')
        if (isinstance(receipt, dict) and isinstance(receipt.get('state'), str)
                and record.get('kind') == 'prompt' and record.get('text_hash') == text_hash
                and receipt.get('session') == session and receipt.get('operation_id') == operation):
            return receipt
        return None

    args = ('message', session, '--operation-id', operation, '--text', text)
    attempt = cli(*args, check=False, timeout=remaining())
    if attempt.returncode == 0:
        initial = json.loads(attempt.stdout)
        if initial['state'] != 'outcome_unknown':
            return initial, False
    else:
        assert (attempt.returncode == 1 and not attempt.stdout
                and attempt.stderr == f'message: operation_id={operation}: {OUTCOME_UNKNOWN}\n'), (
                    args, attempt.stdout, attempt.stderr)
    initial = recorded()
    assert initial is not None, (args, attempt.stdout, attempt.stderr)
    if initial['state'] != 'outcome_unknown':
        return initial, True

    # Read at most once through the live owner, then let the background checkpoint settle.
    timeout = min(5, remaining())
    if timeout > 0:
        try:
            cli('message', session, '--status', '--operation-id', operation, check=False, timeout=timeout)
        except (OSError, subprocess.TimeoutExpired):
            pass

    def resolved():
        receipt = recorded()
        return receipt if receipt and receipt['state'] != 'outcome_unknown' else None

    try:
        return wait(resolved, remaining()), True
    except AssertionError as error:
        raise AssertionError((args, attempt.stdout, attempt.stderr, 'read-only reconciliation deadline')) from error


def file_sha(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(MIB), b''):
            digest.update(block)
    return digest.hexdigest()


def atomic_json(path, body):
    temp = path.with_suffix('.tmp')
    temp.write_text(json.dumps(body, sort_keys=True) + '\n')
    temp.replace(path)


def disk_usage(root):
    stores = {}
    shared = {}

    def failed(error):
        if not isinstance(error, FileNotFoundError):
            raise error

    for directory, dirs, files, fd in os.fwalk(root, onerror=failed):
        prefix = Path(directory).relative_to(root).parts
        for name in dirs + files:
            try:
                entry = os.stat(name, dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                continue  # An atomic write replaced a temporary during enumeration.
            top = prefix[0] if prefix else name
            if top in ('state', 'daemon.log'):
                store = 'swarm'
            elif top in ('home', 'data', 'xdg-state', 'config'):
                store = 'provider'
            elif top == 'discord':
                store = 'discord'
            elif top in ('metrics.jsonl', 'resources.jsonl.gz', 'heartbeat.json', 'result.json'):
                store = 'evidence'
            else:
                store = 'scratch'
            counts = Counter(inodes=1, files=int(stat.S_ISREG(entry.st_mode)),
                             sockets=int(stat.S_ISSOCK(entry.st_mode)),
                             logical_bytes=entry.st_size, allocated_bytes=entry.st_blocks * 512)
            if entry.st_nlink > 1 and not stat.S_ISDIR(entry.st_mode):
                inode = (entry.st_dev, entry.st_ino)
                if inode in shared:
                    previous, prior_counts = shared[inode]
                    if previous == 'swarm' or store != 'swarm':
                        continue
                    # Cross-store hard links must count against the stricter state budget.
                    stores[previous].subtract(prior_counts)
                shared[inode] = (store, counts)
            if store not in stores:
                stores[store] = Counter()
            stores[store].update(counts)
    return stores


def rss_segments(rows):
    """Keep one RSS series per kernel identity, excluding startup, drain and transient populations."""
    stable = None
    warm = None
    series = {}
    for row in rows:
        roles = row['process']
        if row['event'] == 'native_ready':
            stable = set(roles)
            warm = row['elapsed_seconds'] + 1800
        if row['event'] == 'before_drain':
            stable = None
        if row['event'] != 'sample' or roles.keys() != stable or row['elapsed_seconds'] < warm:
            continue
        for role, stats in roles.items():
            key = role, stats['pid'], stats['birth']
            segment = series.setdefault(key, {'role': role, 'pid': key[1], 'birth': key[2],
                                              'start': row['elapsed_seconds'], 'peak': 0, 'hours': {}})
            segment['span_seconds'] = row['elapsed_seconds'] - segment['start']
            segment['peak'] = max(segment['peak'], stats['rss_bytes'])
            hour = int(segment['span_seconds'] // 3600)
            segment['hours'].setdefault(hour, []).append(stats['rss_bytes'])
    for segment in series.values():
        hours = segment.pop('hours')
        complete = int(segment['span_seconds'] // 3600)
        medians = [statistics.median(hours[i]) if i in hours else None for i in range(complete)]
        segment['hourly_median_bytes'] = medians
        segment['samples'] = sum(map(len, hours.values()))
        segment['bytes_per_hour'] = (statistics.linear_regression(range(complete), medians).slope
                                     if complete >= 2 and None not in medians else None)
    return list(series.values())


class Resources:
    """Sample registered roles on a separate clock, even while the driver waits for a reply."""

    def __init__(self, root, started):
        self.root = root
        self.started = started
        self.path = root / 'resources.jsonl.gz'
        self.roles = {}
        self.count = 0
        self.error = None
        self.done = threading.Event()
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self.periodic, daemon=True)
        self.digest = hashlib.sha256()
        self.maxima = {}

    def periodic(self):
        due = time.monotonic() + 5
        try:
            while not self.done.wait(max(0, due - time.monotonic())):
                self.record('sample')
                due += 5
        except Exception as error:
            self.error = error
            self.done.set()

    def check(self):
        if self.error is not None:
            raise self.error

    def record(self, event, roles=None):
        with self.lock:
            self.check()
            now = time.monotonic()
            assert now - self.last < 10, 'resource sample interval missed'
            if event == 'sample':
                self.last = now
            if roles is not None:
                self.roles = roles.copy()
            health = {}
            for role, (pid, identity, image, parent) in self.roles.items():
                def verify():
                    actual, ppid = process_identity(pid)
                    assert actual == identity and executable(pid) == image, f'{role} changed'
                    if parent:
                        assert ppid == parent[0] and alive(*parent), f'{role} changed parent'
                verify()
                stats = sample(pid)
                soft, _ = (resource.prlimit(pid, resource.RLIMIT_NOFILE) if hasattr(resource, 'prlimit')
                           else resource.getrlimit(resource.RLIMIT_NOFILE))
                verify()
                assert soft == resource.RLIM_INFINITY or stats['fds'] * 4 < soft * 3, f'{role} descriptor pressure'
                if role not in ('provider', 'driver'):
                    assert stats['rss_bytes'] <= BUDGETS['swarm_rss_bytes'], (role, stats)
                    assert stats['fds'] <= BUDGETS['swarm_fds'], (role, stats)
                health[role] = dict(stats, pid=pid, birth=identity)
                previous = self.maxima.setdefault(role, {})
                for key, val in stats.items():
                    previous[key] = max(val, previous.get(key, 0))
            stores = disk_usage(self.root)
            usage = sum(store['allocated_bytes'] for store in stores.values())
            state = stores.get('swarm', {}).get('allocated_bytes', 0)
            assert state <= BUDGETS['swarm_disk_bytes'], state
            assert usage <= BUDGETS['whole_run_disk_bytes'], usage
            record = dict(event=event, elapsed_seconds=round(now - self.started, 3), wall=time.time(),
                          process=health, stores=stores, state_disk_bytes=state, total_disk_bytes=usage,
                          rss_sum_bytes=sum(row['rss_bytes'] for row in health.values()))
            for key in ('state_disk_bytes', 'total_disk_bytes', 'rss_sum_bytes'):
                self.maxima[key] = max(record[key], self.maxima.get(key, 0))
            line = (json.dumps(record, separators=(',', ':')) + '\n').encode()
            self.log.write(line)
            self.digest.update(line)
            self.log.flush()
            self.count += 1
            return record

    def start(self, roles):
        self.last = time.monotonic()
        self.log = gzip.open(self.path, 'xb', compresslevel=1)
        try:
            self.record('before_ramp', roles)
            self.thread.start()
        except BaseException:
            self.log.close()
            raise

    def close(self, result):
        self.done.set()
        if self.thread.ident is not None:
            self.thread.join()
        self.log.close()
        self.check()
        digest = hashlib.sha256()

        def rows(log):
            for line in log:
                digest.update(line)
                yield json.loads(line)

        with gzip.open(self.path, 'rb') as log:
            result['rss_segments'] = rss_segments(rows(log))
        assert self.count and digest.digest() == self.digest.digest(), 'resource log changed'
        result['resource_samples'] = self.count
        result['resources_sha256'] = file_sha(self.path)
        if result.get('live_elapsed_seconds', 0) >= 86400:
            for segment in result['rss_segments']:
                if segment['role'] == 'daemon' and segment['bytes_per_hour'] is not None:
                    assert segment['bytes_per_hour'] <= MIB, 'daemon RSS slope exceeds 1 MiB/hour'


def host_pressure():
    pressure = {}
    for resource in ('cpu', 'io', 'memory'):
        try:
            pressure[resource] = (Path('/proc/pressure') / resource).read_text().splitlines()
        except OSError:
            continue
    return pressure


def run(args, env, cli, output, wait, start, stop, provider, requests):
    root, swarm = args.root, args.swarm
    launcher = Path(shutil.which('opencode', path=env['PATH']))
    native = args.native or launcher
    launcher_sha = file_sha(launcher)
    started = time.monotonic()
    stop_signal = None

    def cancelled(number, _frame):
        nonlocal stop_signal
        stop_signal = signal.Signals(number).name

    signal.signal(signal.SIGTERM, cancelled)
    signal.signal(signal.SIGINT, cancelled)
    config = root / 'config/opencode/opencode.json'
    config_sha = file_sha(config)
    result = {
        'state': 'running', 'pid': os.getpid(), 'target': platform.system(),
        'arch': platform.machine(), 'kernel_release': platform.release(),
        'started_wall': time.time(), 'duration_seconds': args.duration, 'interval_seconds': args.interval,
        'source_sha': args.source, 'swarm_sha256': file_sha(swarm), 'opencode_sha256': file_sha(native),
        'opencode_version': '1.19.3', 'launcher_sha256': launcher_sha, 'fixture_sha256': {
            name: file_sha(Path(__file__).with_name(name))
            for name in ('launch.py', 'loopback.py', 'processes.py', 'soak.py')
        },
        'budgets': BUDGETS, 'inputs': 0, 'restarts': 0, 'cards': 0, 'maxima': {},
    }
    daemon = session = None
    dispatch = None
    owned = {}
    driver = os.getpid()
    driver_identity = (driver, birth(driver))
    tracked = {'driver': (*driver_identity, executable(driver), None)}
    resources = Resources(root, started)
    effect_counts = Counter()
    turn_ids = set()
    mixed = None
    if args.mixed:
        from mixed import Mixed
        mixed = Mixed(root, env, cli, output, wait, owned,
                      lambda event, roles: resources.record(event, tracked | roles), str(swarm.resolve()))
        result['mixed'] = mixed.stats
        result['fixture_sha256']['mixed.py'] = file_sha(Path(__file__).with_name('mixed.py'))
        result['fixture_sha256'].update({name: file_sha(root / 'bin' / name) for name in ('claude', 'codex')})

    def monitor(event):
        record = resources.record(event, tracked)
        result['maxima'] = resources.maxima.copy()
        record.update(input=result['inputs'], host_pressure=host_pressure())
        with (root / 'metrics.jsonl').open('a') as log:
            log.write(json.dumps(record, sort_keys=True) + '\n')
        atomic_json(root / 'heartbeat.json', dict(result, observation=record))

    def row():
        return next((entry for entry in output('ls', '--json') if entry['id'] == session), None)

    def idle():
        current = row()
        return current and current['status']['Process'] == 'running' and current['status']['Turn'] == 'idle'

    def conversation():
        history = history_page(env, session, 4)
        return tuple(history[field] for field in
                     ('native_session_id', 'native_created_at_ms', 'session_instance')), history['history']

    def completed_initial_input():
        key, messages = conversation()
        user = opening['bridge_receipt']['messageID']
        assert key == tuple(opening['identity'][field] for field in
                            ('rootID', 'nativeCreatedAtMS', 'sessionInstance')), key
        assert user
        if not any(m['info']['id'] == user and m['info']['role'] == 'user' for m in messages):
            return None
        if not any(m['info']['role'] == 'assistant' and m['info'].get('parentID') == user
                   and m['info'].get('finish') == 'stop' and m['info'].get('time', {}).get('completed')
                   for m in messages):
            return None
        return key if idle() else None

    resources.start(tracked)
    try:
        daemon = start()
        owned['daemon'] = daemon.pid, birth(daemon.pid)
        atomic_json(root / 'owned.json', owned)
        tracked['daemon'] = (*owned['daemon'], str(swarm.resolve()), driver_identity)
        resources.record('owner_started', tracked)
        cli('spawn', '--cli', 'opencode', '--dir', str(root / 'project'),
            '--model', 'fixture/fixture', '--prompt', 'Fixture initialization. Reply fixture only.')
        rows = output('ls', '--json')
        assert len(rows) == 1, rows
        session = rows[0]['id']
        state = root / 'state/rust-v1' / session.split('/')[-1]
        identity_path = state / 'owner.json'
        registry = json.loads(identity_path.read_text())
        owned['shim'] = registry['pid'], registry['birth']
        owned['provider'] = registry['worker_pid'], registry['worker_birth']
        atomic_json(root / 'owned.json', owned)
        opening = json.loads((state / 'opencode-initial.json').read_text())
        assert opening['state'] == 'native_accepted', opening['state']
        # The launch receipt proves native admission. Roster idle can still predate the initial completion.
        key = wait(completed_initial_input, 30)
        assert all(key), key
        tracked['shim'] = (*owned['shim'], str(swarm.resolve()), None)
        tracked['provider'] = (*owned['provider'], str(native.resolve()), owned['shim'])
        if mixed:
            mixed.start()
            atomic_json(root / 'owned.json', owned)
            tracked['operator_shim'] = (*owned['operator_shim'], str(swarm.resolve()), None)
            tracked['operator_worker'] = (*owned['operator_worker'], executable(owned['operator_worker'][0]),
                                          owned['operator_shim'])
        monitor('native_ready')
        live_started = time.monotonic()
        deadline = live_started + args.duration

        while stop_signal is None and (time.monotonic() < deadline or result['inputs'] == 0):
            index = result['inputs'] + 1
            marker = f'RUST_SOAK_{index:06}'
            text = f'{marker}. Reply fixture only.'
            if index % 5 == 1:
                text += ' RUST_SEMANTIC'
            operation = f'semantic:{time.time_ns() // 1000000}:{index:032x}'
            begin = time.monotonic()
            dispatch = (index, marker, operation)
            persisted = state / 'opencode-receipts' / (hashlib.sha256(operation.encode()).hexdigest() + '.json')
            initial, reconciled_ambiguous = dispatch_prompt(cli, wait, session, operation, text, persisted, begin)
            assert initial['state'] in ('native_accepted', 'completed'), initial
            observed = time.monotonic() - begin
            assert observed <= BUDGETS['dispatch_seconds'], observed
            result['max_dispatch_seconds'] = max(observed, result.get('max_dispatch_seconds', 0))
            if 'RUST_SEMANTIC' in text:
                kinds = set()
                for _ in range(2):
                    cards = wait(lambda: output('requests', session).get('requests'))
                    pending = cards[0]
                    selector = ['--request-id', pending['request_id'],
                                '--native-session-id', pending['native_session_id']]
                    card = output('requests', session, *selector)['request']
                    choice = (['--reply', 'once'] if card['kind'] == 'permission' else
                              ['--reply', 'answer', '--answers', '[["blue"]]'])
                    receipt = output('decide', session, *selector, '--request-hash',
                                     card['request_hash'], *choice)
                    assert receipt['state'] == 'admitted', receipt
                    assert output('decide', session, '--status', '--operation-id',
                                  receipt['operation_id']) == receipt
                    kinds.add(card['kind'])
                    result['cards'] += 1
                assert kinds == {'permission', 'question'}, kinds
            def completed():
                receipt = json.loads(persisted.read_text())['receipt']
                return receipt if receipt['state'] == 'completed' else None

            durable = wait(completed, 30)
            assert durable['outcome_source'] in ('reconciled_message', 'reconciled_snapshot'), durable
            source = durable['outcome_source']
            result.setdefault('outcome_sources', {}).setdefault(source, 0)
            result['outcome_sources'][source] += 1
            assert output('message', session, '--status', '--operation-id', operation) == durable
            if not reconciled_ambiguous:
                assert output('message', session, '--operation-id', operation, '--text', text) == durable
            new_key, messages = conversation()
            assert new_key == key
            mid = durable['native_message_id']
            assert mid not in turn_ids and sum(m['info']['id'] == mid and m['info']['role'] == 'user'
                                             for m in messages) == 1, (mid, messages)
            turn_ids.add(mid)
            assert sum(req['primary'] and req['marker'] == marker for req in requests) == 1, marker
            effect_counts.update(req['marker'] for req in requests if req['marker'] == marker and req['primary'])
            dispatch = None
            result['inputs'] = index
            pause_credit = 0
            if mixed:
                hour = int((begin - live_started) // 3600)
                if mixed.stats['subscriber_pauses'] <= hour < args.duration // 3600:
                    assert mixed.stats['subscriber_pauses'] == hour, 'missed hourly subscriber trial'
                    mixed.paused_subscriber(index, lambda: stop_signal is not None)
                    pause_credit = 30
                else:
                    mixed.interaction(index)
                mixed.tick()
            monitor('completed')

            if index % args.restart_every == 0:
                before = time.monotonic()
                previous = owned['daemon']
                del tracked['daemon']
                resources.record('restarting', tracked)
                assert alive(*previous), 'daemon identity changed before restart'
                daemon.kill()
                daemon.wait(timeout=5)
                assert not alive(*previous)
                daemon = start()
                owned['daemon'] = daemon.pid, birth(daemon.pid)
                tracked['daemon'] = (*owned['daemon'], str(swarm.resolve()), driver_identity)
                atomic_json(root / 'owned.json', owned)
                wait(idle, BUDGETS['rejoin_seconds'])
                assert json.loads(identity_path.read_text()) == registry
                assert conversation()[0] == key
                assert output('message', session, '--status', '--operation-id', operation) == durable
                elapsed = time.monotonic() - before
                assert elapsed <= BUDGETS['rejoin_seconds'], elapsed
                result['max_rejoin_seconds'] = max(elapsed, result.get('max_rejoin_seconds', 0))
                result['restarts'] += 1
                if mixed:
                    mixed.rejoined()
                monitor('rejoined')
            pause_until = min(time.monotonic() + args.interval - pause_credit, deadline)
            while stop_signal is None and time.monotonic() < pause_until:
                resources.check()
                if mixed:
                    mixed.tick()
                time.sleep(min(0.25, max(0, pause_until - time.monotonic())))

        assert stop_signal is None, f'workload stopped by {stop_signal}'
        result['live_elapsed_seconds'] = round(time.monotonic() - live_started, 3)
        assert result['live_elapsed_seconds'] >= args.duration
        assert len(turn_ids) == len(effect_counts) == result['inputs'] and all(n == 1 for n in effect_counts.values())
        assert result['restarts'] == result['inputs'] // args.restart_every
        if args.duration >= 3600:
            assert result['restarts'] > 0 and result['inputs'] >= 25, 'insufficient workload activity'
        if mixed:
            assert mixed.stats['schedule_ticks'] == mixed.stats['scheduled_completions'] > 0
            assert mixed.stats['subscriber_pauses'] == args.duration // 3600
            assert mixed.stats['schedule_ticks'] >= args.duration // 60 - 1
            assert mixed.stats['operator_attaches'] == mixed.stats['discord_publications'] == result['inputs']
        assert file_sha(config) == config_sha, 'provider configuration changed'
        assert file_sha(swarm) == result['swarm_sha256'] and file_sha(native) == result['opencode_sha256']
        assert file_sha(launcher) == launcher_sha
        resources.record('before_drain', tracked)
        result['state'] = 'passed'
    except BaseException as exc:
        result.update(state='failed', error=repr(exc))
        result['host_pressure_at_failure'] = host_pressure()
        if 'shim' in owned:
            result['shim_threads_at_failure'] = thread_wait_snapshot(*owned['shim'])
        if dispatch is not None:
            index, marker, operation = dispatch
            failure = result['dispatch_witness'] = {
                'index': index,
                'operation': operation,
                'elapsed_seconds': time.monotonic() - begin,
                'primary_model_requests': sum(r['marker'] == marker and r['primary'] for r in requests),
            }
            record = {}
            try:
                record = json.loads(persisted.read_text())
                if 'dispatch_observation' in record:
                    failure['dispatch_observation'] = record['dispatch_observation']
            except (OSError, ValueError):
                pass
            try:
                # A status lookup may reconcile the saved receipt. It never reissues input.
                attempt = cli('message', session, '--status', '--operation-id', operation, check=False, timeout=5)
                if attempt.returncode == 0:
                    receipt = json.loads(attempt.stdout)
                    failure['status'] = receipt['state']
                    failure['outcome_source'] = receipt.get('outcome_source')
            except Exception as witness_error:
                failure['witness_error'] = type(witness_error).__name__
            try:
                with sqlite3.connect((root / 'data/opencode/opencode.db').as_uri() + '?mode=ro',
                                     uri=True, timeout=3) as db:
                    failure['native_parts_with_marker'] = db.execute(
                        'SELECT count(*) FROM part WHERE data LIKE ?', (f'%{marker}%',)
                    ).fetchone()[0]
                    if record.get('message_id') and record.get('target'):
                        identity = (record['target'], record['message_id'])
                        failure['exact_native_user_rows'] = db.execute(
                            "SELECT count(*) FROM message WHERE session_id=? AND id=? "
                            "AND json_extract(data,'$.role')='user'", identity
                        ).fetchone()[0]
                        failure['exact_native_text_parts'] = db.execute(
                            "SELECT count(*) FROM part WHERE session_id=? AND message_id=? "
                            "AND json_extract(data,'$.type')='text' AND json_extract(data,'$.text')=?",
                            (*identity, text)
                        ).fetchone()[0]
                        failure['exact_native_assistant_children'] = db.execute(
                            "SELECT count(*) FROM message WHERE session_id=? "
                            "AND json_extract(data,'$.parentID')=? AND json_extract(data,'$.role')='assistant'",
                            identity
                        ).fetchone()[0]
            except Exception as witness_error:
                failure['native_witness_error'] = type(witness_error).__name__
        raise
    finally:
        try:
            with resources.lock:
                resources.roles = {'driver': tracked['driver']}
            if mixed and daemon and daemon.poll() is None:
                mixed.close()
                for entry in output('ls', '--json'):
                    if entry['id'] != session and entry['status']['Process'] == 'running':
                        cli('kill', entry['id'])
                        cli('watch', entry['id'], '--until', 'completed', '--timeout', '8s')
            if session is not None:
                cli('kill', session)
                wait(lambda: row()['status']['Process'] == 'exited', 8)
                wait(lambda: all(not alive(*process) for role, process in owned.items()
                                 if role != 'daemon'), 8)
            if daemon is not None:
                stop(daemon)
            assert all(not alive(*process) for process in owned.values()), 'owned process survived cleanup'
            for path in root.rglob('*.sock'):
                assert path.is_socket(), path
                with socket.socket(socket.AF_UNIX) as check:
                    check.settimeout(0.5)
                    assert check.connect_ex(str(path)) == errno.ECONNREFUSED, path
                path.unlink()
            assert not list(root.rglob('*.sock')), 'owned session socket survived cleanup'
            if result['state'] == 'passed':
                provider.shutdown()
                provider.server_close()
                provider = None
                resources.record('drained')
                until = time.monotonic() + 60
                while stop_signal is None and time.monotonic() < until:
                    resources.check()
                    resources.done.wait(min(0.25, max(0, until - time.monotonic())))
                assert stop_signal is None, 'cancelled during post-drain check'
                assert all(not alive(*process) for process in owned.values())
                resources.record('post_drain')
            result['cleanup'] = 'passed'
        except BaseException as exc:
            result.update(state='failed', cleanup='failed', cleanup_error=repr(exc))
            result['cleanup_live_roles'] = [role for role, process in owned.items() if alive(*process)]
            raise
        finally:
            if daemon is not None and daemon.poll() is None:
                stop(daemon)
            if provider is not None:
                provider.shutdown()
                provider.server_close()
            try:
                resources.close(result)
            except Exception as error:
                result.update(state='failed', resource_error=repr(error))
                raise
            finally:
                result['maxima'] = resources.maxima
                result['local_provider_calls'] = len(requests)
                result['finished_wall'] = time.time()
                atomic_json(root / 'result.json', result)
                print(json.dumps(result, sort_keys=True), flush=True)
