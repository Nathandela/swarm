"""Exercise soak telemetry and ambiguous admission on disposable local fixtures."""
import gzip
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import time
from subprocess import CompletedProcess, TimeoutExpired
from tempfile import TemporaryDirectory
from unittest.mock import Mock, call, patch

from mixed import Mixed
from soak import OUTCOME_UNKNOWN, Resources, atomic_json, disk_usage, dispatch_prompt, file_sha, rss_segments


def verify(root):
    session = 'ep-fixture/exact-session'
    operation = 'semantic:123:0123456789abcdef0123456789abcdef'
    text = 'synthetic prompt'
    persisted = root / 'receipt.json'
    receipt = {'state': 'outcome_unknown', 'session': session, 'operation_id': operation}
    record = {'kind': 'prompt', 'text_hash': hashlib.sha256(text.encode()).hexdigest(), 'receipt': receipt}
    diagnostic = f'message: operation_id={operation}: {OUTCOME_UNKNOWN}\n'
    calls = []
    now = 100.0

    def cli(*args, check, timeout):
        assert check is False
        calls.append((args, timeout))
        if '--text' in args:
            assert timeout == 30
            return CompletedProcess(args, 1, '', diagnostic)
        assert args == ('message', session, '--status', '--operation-id', operation)
        assert timeout == 2
        raise TimeoutExpired(args, timeout)

    def without_status():
        calls.clear()
        try:
            dispatch_prompt(cli, lambda *_: None, session, operation, text, persisted, now)
        except AssertionError as error:
            assert error.args[0][-1] == diagnostic
        else:
            raise AssertionError('a mismatched operation reached reconciliation')
        assert len(calls) == 1 and '--text' in calls[0][0]

    with patch('soak.time.monotonic', side_effect=lambda: now):
        without_status()
        atomic_json(persisted, {**record, 'text_hash': 'different input'})
        without_status()
        atomic_json(persisted, record)
        diagnostic = diagnostic.replace(operation, 'semantic:other')
        without_status()
        diagnostic = f'message: operation_id={operation}: {OUTCOME_UNKNOWN}\n'
        calls.clear()

        def timed_cli(*args, **kwargs):
            nonlocal now
            try:
                return cli(*args, **kwargs)
            finally:
                now += 28 if '--text' in args else 1

        def wait(read, timeout):
            assert timeout == 1 and read() is None
            atomic_json(persisted, {**record, 'receipt': {**receipt, 'state': 'native_accepted'}})
            return read()

        admitted, reconciled_ambiguous = dispatch_prompt(timed_cli, wait, session, operation, text, persisted, now)
        assert admitted['state'] == 'native_accepted' and reconciled_ambiguous
        assert len(calls) == 2 and sum('--text' in args for args, _ in calls) == 1


def verify_pause():
    case = Mock(operator='test/id', stats={'subscriber_pauses': 0})
    now = 0

    def advance(seconds):
        nonlocal now
        now += seconds

    def read(_stream):
        if now == 0:
            return {'op': 'ok'}
        assert now == 30
        return {'op': 'event', 'endpoint_id': 'test', 'session': {'id': 'test/id', 'tag': 'pause-1'}}

    with (
        patch('mixed.time.monotonic', side_effect=lambda: now),
        patch('mixed.time.sleep', side_effect=advance),
        patch('mixed.owner_stream', return_value=nullcontext((object(), {'endpoint_id': 'test'}))),
        patch('mixed.send_control'),
        patch('mixed.read_control', side_effect=read),
        patch('mixed.owner_request', return_value={'op': 'ok'}),
    ):
        Mixed.paused_subscriber(case, 1, lambda: False)
    assert case.stats['subscriber_pauses'] == 1 and case.tick.call_count == 120
    case.interaction.assert_called_once_with(1)


def verify_scheduled_failure(root):
    stage = root / 'state/rust-v1/worker'
    (stage / 'semantic').mkdir(parents=True)
    atomic_json(stage / 'observation.json', {'schedule_ready': True})
    operation = 'private-operation'
    atomic_json(stage / 'schedule-prompt.json', {'attempt': 'a', 'session': 'ep/worker', 'operation': operation})
    path = stage / 'semantic' / (hashlib.sha256(operation.encode()).hexdigest() + '.json')
    attempt = {'id': 'a', 'session_id': 'ep/worker', 'state': 'unknown', 'prompt_started': True}
    run = {'id': 'r', 'manual': False, 'state': 'attention', 'attempts': [attempt]}

    def wait(read, timeout):
        value = read()
        assert value, 'condition timed out'
        return value

    for starts in (0, 1, 2):
        state = 'native_accepted' if starts else 'outcome_unknown'
        atomic_json(path, {'receipt': {'session': 'ep/worker', 'state': state,
                                       'operation_id': 'other' if starts == 2 else operation}})
        history = Mock(side_effect=[[{**run, 'state': 'working'}], TimeoutExpired('history', 1) if starts == 2 else [run]])
        case = Mixed(root, {}, Mock(), history, wait, {}, None, None)
        case.last_minute = 0
        probe = {'turnStarts': starts, 'receipt': False, 'lastText': 'private-prompt'}
        expected = {'turnStarts': starts, 'receipt': False}
        if starts == 2:
            expected.update(history_error='TimeoutExpired', semantic_error='ValueError')
        else:
            expected.update(run_state='attention', attempt_state='unknown', completion=False,
                            prompt_started=True, prompt_delivered=False, semantic_state=state)
        with (
            patch('mixed.time.time', return_value=60),
            patch('mixed.fixture_call', return_value=json.dumps(probe)) as read,
        ):
            try:
                case.tick()
            except AssertionError as error:
                assert error.args == ('scheduled turn verification failed', expected)
                assert str(error.__cause__) == ('duplicate scheduled turn' if starts == 2 else 'condition timed out')
                assert case.stats['scheduled_failure'] == expected
            else:
                raise AssertionError('unverified scheduled turn accepted')
            read.assert_called_once_with(stage / 'b', '/probe')
        assert case.cli.call_args_list == [call('schedule', 'tick')] * 2
        assert history.call_args_list == [call('schedule', 'history', case.job)] * 2


def verify_resources(root):
    state = root / 'state'
    state.mkdir()
    payload = state / 'payload'
    payload.write_bytes(b'x' * 8192)
    os.link(payload, root / 'another-name')
    (root / 'link').symlink_to(state)
    before = disk_usage(root)
    assert before['swarm']['logical_bytes'] == state.stat().st_size + 8192
    assert before['swarm']['allocated_bytes'] == sum(p.stat().st_blocks * 512 for p in [state, payload])
    assert before['swarm']['files'] == 1 and before['swarm']['inodes'] == 2
    assert before['scratch']['inodes'] == 1 and before['scratch']['files'] == 0

    sampler = Resources(root, time.monotonic())
    result = {}
    with (patch.object(sampler.thread, 'start'),
          patch('soak.process_identity', return_value=(10, 1)) as identity,
          patch('soak.executable', return_value='fixture'),
          patch('soak.sample', return_value={'fds': 3, 'rss_bytes': 2048})):
        roles = {'daemon': (os.getpid(), 10, 'fixture', None)}
        sampler.start(roles)
        try:
            sampler.record('restarting', {})
            sampler.record('rejoined', roles)
            identity.side_effect = [(10, 1), (20, 1)]
            try:
                sampler.record('sample')
            except AssertionError as error:
                assert 'daemon changed' in str(error)
            else:
                raise AssertionError('PID reused during sample')
            sampler.last -= 11
            try:
                sampler.record('sample')
            except AssertionError as error:
                assert 'interval missed' in str(error)
            else:
                raise AssertionError('sampler accepted lost interval')
        finally:
            sampler.close(result)
    assert result['resource_samples'] == 3 and result['resources_sha256'] == file_sha(sampler.path)
    with gzip.open(sampler.path, 'rb') as log:
        rows = [json.loads(line) for line in log]
    assert [row['rss_sum_bytes'] for row in rows] == [2048, 0, 2048]
    assert rows[-1]['process']['daemon']['birth'] == 10

    def series():
        yield {'event': 'native_ready', 'elapsed_seconds': 0, 'process': {'daemon': {}}}
        for t in range(0, 16210, 5):
            stats = {'pid': 1, 'birth': 1 if t < 9100 else 2, 'rss_bytes': t}
            yield {'event': 'sample', 'elapsed_seconds': t, 'process': {'daemon': stats}}

    earlier, later = rss_segments(series())
    assert earlier['start'] == 1800 and earlier['bytes_per_hour'] == 3600
    assert later['start'] == 9100 and later['bytes_per_hour'] is None


if __name__ == '__main__':
    verify_pause()
    print('Passed paused subscriber, concurrent interaction and continued tick polling')
    with TemporaryDirectory(prefix='oc-receipt-') as tmp:
        verify_resources(Path(tmp))
        verify(Path(tmp))
        verify_scheduled_failure(Path(tmp))
    print('Passed scheduled failure diagnostics and no replay')
    print('Passed store accounting, PID reuse, lifecycle and missing telemetry checks')
    print('Passed exact durable reconciliation, no-effect refusal, remaining budget, and no repost')
