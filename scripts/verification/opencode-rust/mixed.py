"""Long-lived operator PTY, scheduled work and a private Discord control receiver."""

import errno
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import socketserver
import subprocess
import threading
import time

from launch import owner_request, owner_stream, read_control, read_frame, send_control, write_frame
from processes import alive, child_birth
from soak import atomic_json

SCHEDULE_PROMPT = 'M11 scheduled fixture. Report the synthetic completion.'
DISCORD_BODY = 'Public test fixture reply.\n'
DISCUSSION = 'fixture-discussion'


def fixture_call(path, route, method='GET'):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(3)
        connection.connect(str(path))
        connection.sendall(f'{method} {route} HTTP/1.0\r\nHost: fixture\r\n\r\n'.encode())
        with connection.makefile('rb') as response:
            header, body = response.read(65537).split(b'\r\n\r\n', 1)
    assert b'200 OK' in header and len(body) < 65536, header
    return body


def scheduled_failure(stage, run, runs, probe):
    """Collect read-only evidence for the exact attempt without exposing prompts or tokens."""
    attempt = run['attempts'][0]
    evidence = {'turnStarts': probe.get('turnStarts'), 'receipt': probe.get('receipt')}
    try:
        current = next(r for r in runs() if r['id'] == run['id'])
        evidence.update(run_state=current['state'], completion=bool(current.get('completion')))
        worker = next(a for a in current['attempts'] if a['id'] == attempt['id'])
        evidence.update(attempt_state=worker['state'], prompt_started=worker.get('prompt_started', False),
                        prompt_delivered=worker.get('prompt_delivered', False))
    except (AssertionError, OSError, subprocess.SubprocessError, StopIteration, KeyError, TypeError, ValueError) as exc:
        evidence['history_error'] = type(exc).__name__
    try:
        prompt = json.loads((stage / 'schedule-prompt.json').read_text())
        if prompt['attempt'] != attempt['id'] or prompt['session'] != attempt['session_id']:
            raise ValueError('unrelated scheduled prompt')
        digest = hashlib.sha256(prompt['operation'].encode()).hexdigest()
        receipt = json.loads((stage / 'semantic' / f'{digest}.json').read_text())['receipt']
        if receipt['operation_id'] != prompt['operation'] or receipt['session'] != prompt['session']:
            raise ValueError('unrelated semantic receipt')
        evidence['semantic_state'] = receipt['state']
    except (AttributeError, KeyError, OSError, TypeError, ValueError) as exc:
        evidence['semantic_error'] = type(exc).__name__
    return evidence


class DiscordReceiver(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(4)
        route = self.rfile.readline(1024)
        assert route == self.server.route
        fields = {}
        for _ in range(32):
            line = self.rfile.readline(1024)
            if line == b'\r\n':
                break
            key, value = line.decode().split(':', 1)
            fields[key.lower()] = value.strip()
        size = int(fields['content-length'])
        assert 0 < size <= 4096
        payload = json.loads(self.rfile.read(size))
        assert payload['ref'] == DISCUSSION and payload['body'] == DISCORD_BODY
        publication = payload['id']
        assert publication.startswith('m11-')
        response = self.server.effects.setdefault(publication, {'message_id': str(len(self.server.effects) + 1000)})
        body = json.dumps(response).encode()
        self.wfile.write(f'HTTP/1.0 200 OK\r\nContent-Length: {len(body)}\r\n\r\n'.encode() + body)


class Mixed:
    def __init__(self, root, env, cli, output, wait, owned, record, swarm):
        self.root, self.env, self.cli, self.output, self.wait = root, env, cli, output, wait
        self.owned = owned
        self.record = record
        self.swarm = swarm
        self.operator = self.job = self.discord = None
        self.stats = {'operator_attaches': 0, 'schedule_ticks': 0, 'scheduled_completions': 0,
                      'discord_publications': 0, 'scheduled_peaks': {}, 'subscriber_pauses': 0}
        self.attempts = set()
        self.last_minute = None

    def start(self):
        for name in ('claude', 'codex'):
            fixture = self.root / 'bin' / name
            assert Path(shutil.which(name, path=self.env['PATH'])) == fixture, f'private {name} fixture required'
        self.operator = self.cli('spawn', '--cli', 'claude', '--dir', str(self.root / 'project'),
                                 '--name', 'M11 operator', '--prompt', 'offline fixture').stdout.strip()
        stage = self.root / 'state/rust-v1' / self.operator.split('/')[-1]
        owner = json.loads((stage / 'owner.json').read_text())
        self.owned['operator_shim'] = (owner['pid'], owner['birth'])
        operator_birth = child_birth(owner['worker_pid'], *self.owned['operator_shim'])
        assert owner['worker_birth'] in (None, operator_birth)
        self.owned['operator_worker'] = owner['worker_pid'], operator_birth
        # Fixtures use the shared bin directory but keep their observed effects under this stage.
        self.effects = self.root / 'effects'
        self.wait(lambda: all((self.effects / name).is_file() for name in ('size', 'input')), 8)
        self.operator_input = (self.effects / 'input').read_bytes()
        prompt = self.root / 'schedule-prompt'
        prompt.write_text(SCHEDULE_PROMPT)
        workspace = self.root / 'schedule-project'
        workspace.mkdir(mode=0o700)
        self.job = self.output('schedule', 'create', '--name', 'M11 fixture',
                               '--dir', str(workspace), '--agents', 'codex',
                               '--authority', 'workspace-write', '--workspace', 'directory', '--cron', '* * * * *',
                               '--timezone', 'UTC', '--catch-up', '2m', '--prompt-file', str(prompt))['id']
        self.last_minute = int(time.time()) // 60

        token = self.root / 'discord-token'
        token.write_text('test-only-token\n')
        token.chmod(0o600)
        place = self.root / 'discord'
        enrollment = self.output('discord', 'connect', '--state-dir', str(place), '--name', 'M11 fixture',
                                 '--application-id', '123', '--owner-id', '456', '--token-file', str(token),
                                 '--workdir', str(self.root / 'project'))
        bridge = place / 'bridge.sock'
        self.discord = socketserver.UnixStreamServer(str(bridge), DiscordReceiver)
        bridge.chmod(0o600)
        digest = hashlib.sha256(enrollment['installation_id'].encode()).hexdigest()
        self.discord.route = f'POST /installation-v1/{digest}/reply HTTP/1.0\r\n'.encode()
        self.discord.effects = {}
        threading.Thread(target=self.discord.serve_forever, daemon=True).start()
        self.body = self.root / 'discord-body'
        self.body.write_text(DISCORD_BODY)

    def paused_subscriber(self, ordinal, cancelled):
        """Leave a real owner event unread while a separate client sends exact input."""
        with owner_stream(self.env, ('subscribe',), timeout=5) as (stream, hello):
            send_control(stream, dict(op='subscribe', endpoint_id=hello['endpoint_id']))
            assert read_control(stream)['op'] == 'ok'
            tag = f'pause-{ordinal}'
            assert owner_request(self.env, dict(op='set_tag', session_id=self.operator, tag=tag),
                                 ('subscribe',), timeout=5)['op'] == 'ok'
            deadline = time.monotonic() + 30
            self.interaction(ordinal)
            while time.monotonic() < deadline:
                assert not cancelled(), 'subscriber trial interrupted'
                self.tick()
                time.sleep(0.25)
            for _ in range(64):
                event = read_control(stream)
                assert event['op'] == 'event' and event['endpoint_id'] == hello['endpoint_id']
                if event['session']['id'] == self.operator and event['session'].get('tag') == tag:
                    self.stats['subscriber_pauses'] += 1
                    return
            raise AssertionError('paused subscriber did not recover the tagged event')

    def interaction(self, ordinal):
        marker = f'm11-operator-{ordinal:06}'.encode()
        geometry = 90 + (ordinal % 3), 26 + (ordinal % 2)
        with owner_stream(self.env, ('attach',)) as (stream, hello):
            fields = dict(endpoint_id=hello['endpoint_id'], session_id=self.operator)
            send_control(stream, dict(op='attach', **fields))
            lease = read_control(stream)
            assert lease['op'] == 'lease', lease
            fields['generation'] = lease['generation']
            snapshot = bytearray()
            while len(snapshot) < lease['snapshot_len']:
                tag, body = read_frame(stream)
                assert tag == 4
                snapshot.extend(body)
            assert len(snapshot) == lease['snapshot_len']
            assert json.loads(snapshot)['lines']
            send_control(stream, dict(op='resize', cols=geometry[0], rows=geometry[1], **fields))
            self.wait(lambda: (self.effects / 'size').read_text() == f'{geometry[0]}x{geometry[1]}\n', 5)
            write_frame(stream, 3, marker + b'\r')
            terminal = bytearray()
            while marker not in terminal:
                tag, body = read_frame(stream)
                assert tag == 2, tag
                terminal.extend(body)
                assert len(terminal) <= 32768
            send_control(stream, dict(op='detach', **fields))
            assert read_control(stream)['op'] == 'detach'
        self.operator_input += marker + b'\r'
        assert (self.effects / 'input').read_bytes() == self.operator_input
        self.stats['operator_attaches'] += 1

        publication = f'm11-{ordinal:06}'
        args = ('discord', 'reply', DISCUSSION, '--body-file', str(self.body), '--publication-id', publication)
        first = self.output(*args)
        assert self.output(*args) == first == self.discord.effects[publication]
        self.stats['discord_publications'] += 1
        assert len(self.discord.effects) == self.stats['discord_publications']

    def tick(self):
        minute = int(time.time()) // 60
        if self.last_minute is None or minute == self.last_minute:
            return
        assert minute == self.last_minute + 1, 'fixture missed a real minute tick'
        self.last_minute = minute

        def runs():
            return self.output('schedule', 'history', self.job) or []

        self.cli('schedule', 'tick')
        self.stats['schedule_ticks'] += 1
        def started():
            for run in runs():
                attempts = run.get('attempts') or []
                if run['id'] not in self.attempts and attempts and attempts[-1].get('session_id'):
                    return run
            return None

        try:
            run = self.wait(started, 15)
        except AssertionError as exc:
            raise AssertionError([(r['state'], r.get('detail')) for r in runs()]) from exc
        assert not run['manual'] and len(run['attempts']) == 1, run
        ident = run['attempts'][0]['session_id']
        stage = self.root / 'state/rust-v1' / ident.split('/')[-1]
        app = stage / 'b'

        def native_ready():
            observation = json.loads((stage / 'observation.json').read_text())
            return observation.get('schedule_ready')

        self.wait(native_ready, 12)
        self.cli('schedule', 'tick')
        probe = {}

        def receipted():
            nonlocal probe
            probe = json.loads(fixture_call(app, '/probe'))
            assert probe['turnStarts'] <= 1, 'duplicate scheduled turn'
            return probe if probe['receipt'] else None

        try:
            turn = self.wait(receipted, 12)
            assert turn['turnStarts'] == 1 and SCHEDULE_PROMPT in turn['lastText']
        except AssertionError as exc:
            failure = scheduled_failure(stage, run, runs, probe)
            self.stats['scheduled_failure'] = failure
            raise AssertionError('scheduled turn verification failed', failure) from exc
        assert turn['scheduleProof'] and not turn['scheduleOwner'] and not turn['openai'] and not turn['anthropic']
        attempt = run['attempts'][0]['id']
        prompt = json.loads((stage / 'schedule-prompt.json').read_text())
        assert prompt['session'] == ident and prompt['attempt'] == attempt and prompt['operation']
        owner = json.loads((stage / 'owner.json').read_text())
        assert owner['token'].strip() and prompt['conversation_id'].strip()
        shim = owner['pid'], owner['birth']
        assert shim[1] > 0 and alive(*shim), shim
        self.owned['scheduled_shim'] = shim
        worker_pid = owner['worker_pid']
        worker_birth = child_birth(worker_pid, *shim)
        assert owner['worker_birth'] in (None, worker_birth)
        self.owned['scheduled_worker'] = worker_pid, worker_birth
        scheduled = 'scheduled_shim', 'scheduled_worker'
        registry = self.root / 'owned.json'
        atomic_json(registry, self.owned)
        observation = self.record('scheduled_admission', {
            'scheduled_shim': (*shim, self.swarm, None),
            'scheduled_worker': (worker_pid, worker_birth, str(self.root / 'bin/codex'), shim),
        })
        for role in scheduled:
            observed = observation['process'][role]
            if role == 'scheduled_shim':
                assert observed['rss_bytes'] < 256 * 1024 * 1024 and observed['fds'] < 128
            maximum = self.stats['scheduled_peaks'].setdefault(role, {})
            for key, value in observed.items():
                if key not in ('pid', 'birth'):
                    maximum[key] = max(value, maximum.get(key, 0))
        self.record('scheduled_finishing', {})
        fixture_call(app, '/fixture/schedule-finish', 'POST')
        self.wait(lambda: (stage / 'schedule-finish.json').exists(), 8)
        assert json.loads(fixture_call(app, '/probe'))['turnStarts'] == 1
        self.cli('schedule', 'tick')
        result = next(r for r in runs() if r['id'] == run['id'])
        assert result['state'] == 'ready' and result['completion']['summary'] == 'Fixture assistant result'
        assert len(result['attempts']) == 1 and result['attempts'][0]['id'] == attempt

        def released():
            self.cli('schedule', 'tick')
            receipt = next(r for r in runs() if r['id'] == run['id'])
            return receipt if receipt['released_at'] != '0001-01-01T00:00:00Z' else None

        receipt = self.wait(released, 8)
        assert receipt['completion'] == result['completion'] and receipt['attempts'] == result['attempts']
        finish = json.loads((stage / 'schedule-finish.json').read_text())
        assert finish['token'] == owner['token'] and finish['attempt'] == attempt
        assert finish['operation'] == prompt['operation'] and finish['thread'] == prompt['conversation_id']
        assert finish['outcome'] == 'completed' and finish['text'] == receipt['completion']['summary']
        reap = json.loads((stage / 'schedule-reap.json').read_text())
        expected_reap = dict(token=owner['token'], run=run['id'], attempt=attempt,
                             conversation_id=prompt['conversation_id'])
        assert {field: reap[field] for field in expected_reap} == expected_reap
        assert json.loads((stage / 'exit.json').read_text())['token'] == owner['token']
        assert not any(alive(*self.owned[role]) for role in scheduled), self.owned
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(0.5)
            assert connection.connect_ex(str(app)) in (errno.ENOENT, errno.ECONNREFUSED)
        for role in scheduled:
            del self.owned[role]
        atomic_json(registry, self.owned)

        # Retain the schedule ledger while deleting this proved stopped fixture session.
        deleted = owner_request(self.env, {'op': 'delete', 'session_id': ident})
        assert deleted['op'] == 'ok' and not stage.exists(), deleted
        assert next(r for r in runs() if r['id'] == run['id']) == receipt
        self.attempts.add(run['id'])
        self.stats['scheduled_completions'] += 1

    def rejoined(self):
        assert all(alive(*self.owned[role]) for role in ('operator_shim', 'operator_worker'))
        assert (self.effects / 'input').read_bytes() == self.operator_input

    def close(self):
        if self.job is not None:
            self.cli('schedule', 'pause', self.job)
        if self.operator is not None:
            self.cli('kill', self.operator)
            self.cli('watch', self.operator, '--until', 'completed', '--timeout', '8s')
        if self.discord is not None:
            self.discord.shutdown()
            self.discord.server_close()
            self.cli('discord', 'disconnect')
