#!/usr/bin/env python3
"""Check one transcribed follow-up through a real Claude terminal and synthetic DM ledger."""

import argparse
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from native_fixture_sandbox import check_guards, guarded
from rust_claude_worker_input import Provider, save
from stopped_go_state import await_value, daemon, disk, fixture_env, listed, owner

OPENING = "Wait for a request about a notebook."
READY = "Ready for the request."
REPLY = "The blue notebook is ready."
CAPS = ("semantic-target", "semantic-send", "message-origin", "worker-discord-origin-v1")


class Model(Provider):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        body = json.loads(raw)
        if not body.get("stream") or "/messages" not in self.path:
            self.rfile = io.BytesIO(raw)
            return super().do_POST()
        user = [m for m in body["messages"] if m["role"] == "user"][-1]
        prompt = user["content"][-1]["text"]
        self.server.prompts.append(prompt)
        number = len(self.server.prompts)
        answer = REPLY if number == 2 and self.server.transcript in prompt.splitlines() else READY
        usage = dict(input_tokens=1, output_tokens=1)
        events = [
            dict(type="message_start", message=dict(type="message", role="assistant",
                 id=f"msg_spike_{number}", model=body["model"], usage=usage, content=[],
                 stop_reason=None, stop_sequence=None)),
            dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
            dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text=answer)),
            dict(type="content_block_stop", index=0),
            dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None), usage=usage),
            dict(type="message_stop"),
        ]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())


def digest(value):
    # Discord revisions preserve UTF-8 and use Go's HTML escaping.
    body = json.dumps(value, separators=(",", ":"), ensure_ascii=False)
    for char in "&<>":
        body = body.replace(char, f"\\u{ord(char):04x}")
    return hashlib.sha256(body.encode()).hexdigest()


def transcript_rows(path):
    return [json.loads(line) for line in path.read_bytes().rpartition(b"\n")[0].splitlines()]


def check_turn(path, native, work, model):
    rows = transcript_rows(path)
    opening, followup = [row for row in rows if row["type"] == "user"]
    assert opening["message"]["content"] == OPENING
    assert followup["origin"] == dict(kind="plugin", name="swarm-native-input")
    assert followup["pluginPrompt"] == dict(name="swarm-native-input", text=model.transcript)
    assert followup["turnPosition"]["turnIndex"] == 2
    wrapped = followup["message"]["content"]
    assert model.prompts == [OPENING, wrapped] and wrapped.splitlines().count(model.transcript) == 1
    _, api = [row for row in rows if row["type"] == "api-request" and row["querySource"] == "repl_main_thread"]
    _, assistant = [row for row in rows if row["type"] == "assistant"]
    assert api["sessionId"] == native and assistant["requestRef"] == api["id"]
    message = assistant["message"]
    assert message["role"] == "assistant" and message["id"] == "msg_spike_2"
    assert message["content"] == [dict(type="text", text=REPLY)] and message["stop_reason"] == "end_turn"
    # The Stop hook can add a row between the assistant and Claude's native close.
    tail = [row for row in rows[rows.index(followup):] if "uuid" in row]
    assert tail[1] == assistant and tail[-1].get("subtype") == "turn_duration"
    assert all(row["sessionId"] == native and row["cwd"] == str(work) and not row["isSidechain"]
               for row in tail)
    assert all(child["parentUuid"] == parent["uuid"] for parent, child in zip(tail, tail[1:]))
    return dict(turn=followup["turnPosition"]["turnIndex"], streams=len(model.prompts),
                api_request=api["id"], response_id=message["id"],
                native_input=followup["uuid"], native_output=assistant["uuid"],
                reply=message["content"][0]["text"])


def verify(root, model, args):
    home, work, state, tools = [root / name for name in ("home", "work", "s", "bin")]
    place = state / "discord"
    for path in (home, home / ".claude", work, state, tools, place):
        path.mkdir(mode=0o700)
    for binary, source in (("swarm", args.swarm), ("claude", args.claude)):
        shutil.copyfile(source, tools / binary)
        (tools / binary).chmod(0o700)
    ports = [model.server_port]
    check_guards(root, ports)
    guard = guarded([], root, ports)
    if sys.platform == "darwin":
        with (root / "fixture.sbpl").open("a") as rules:
            rules.write(f'(deny file-read* (subpath {json.dumps(str(Path.home()))}))\n')
    env = fixture_env(root, state, tools) | dict(
        TMPDIR=str(root), LANG="en_US.UTF-8", TERM="xterm-256color", ANTHROPIC_API_KEY="fixture-worker")
    version = subprocess.check_output([*guard, tools / "claude", "--version"], env=env,
                                      cwd=work, text=True).split()[0]
    save(home / ".claude.json", dict(hasCompletedOnboarding=True, lastOnboardingVersion=version,
         theme="dark", projects={str(work): dict(hasTrustDialogAccepted=True)},
         customApiKeyResponses=dict(approved=[env["ANTHROPIC_API_KEY"]], rejected=[])))
    save(home / ".claude/settings.json", dict(env=dict(
        ANTHROPIC_BASE_URL=f"http://127.0.0.1:{model.server_port}",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
        CLAUDE_CODE_TMPDIR=str(root), CLAUDE_CODE_MAX_RETRIES="0")))
    credential = root / "synthetic-discord"
    credential.write_text("unused synthetic Discord token")
    credential.chmod(0o600)
    socket = env["SWARM_DAEMON_SOCK"]
    save(place / "config.json", dict(version=1, enabled=True, mode="personal",
         installation_id="fixture-only", name="Private fixture", application_id="234",
         owner_id="123", dm_channel_id="456", token_file=str(credential), daemon_socket=socket,
         work_dir=str(work), manager_cli="claude"))
    save(place / ".rust-offline-owner.json", "fixture-only")
    ledger = dict(version=2, identity=["fixture-only", "234", "123", "456", socket],
                  consent_floor="400", history_cursor="420", messages={}, worker_inputs={}, outbox={})
    ledger_path = place / "rust-text-v1.json"
    save(ledger_path, ledger)
    tool = tools / "guarded-swarm"
    launch = shlex.join([*guard, str(tools / "swarm")])
    tool.write_text(f'#!/bin/sh\ncd {shlex.quote(str(work))} || exit 1\nexec {launch} "$@"\n')
    tool.chmod(0o700)

    def run(*argv, expected=0):
        result = subprocess.run([tool, *argv], cwd=work, env=env, capture_output=True,
                                text=True, timeout=105)
        assert result.returncode == expected, (argv, result.stderr)
        return (result.stderr if expected else result.stdout).strip()

    with daemon(tool, env, root / "daemon.log"):
        sid = None
        try:
            operation = run("spawn", "--new-operation-id")
            spawn = ("spawn", "--operation-id", operation, "--cli", "claude",
                     "--name", "Voice fixture", "--dir", str(work), "--prompt", OPENING)
            sid = run(*spawn)
            assert run(*spawn) == sid
            assert "already bound" in run(*spawn[:-1], "Different opening.", expected=1)
            status = json.loads(run("spawn", "--status", operation))
            assert status["state"] == "applied" and status["session_id"] == sid
            assert [row["id"] for row in listed(env)] == [sid]
            session = state / "rust-v1" / sid.split("/")[-1]

            def target():
                screen = run("peek", sid)
                if READY in screen and disk(session / "observation.json")["status"]["Turn"] == "idle":
                    return owner(env, dict(op="semantic_target", session_id=sid),
                                 caps=CAPS).get("semantic_target_instance")

            instance = await_value(target)
            descriptor = disk(session / "claude-input.json")
            assert descriptor["provider_version"] == version
            identity = disk(session / "owner.json")
            native = disk(session / "observation.json")["conversation_id"]
            transcript = await_value(lambda: next((home / ".claude/projects").rglob(f"{native}.jsonl"), None))
            # Stand in for a personal DM producer. Voice calls do not yet own this cutover.
            semantic = f"semantic:{time.time_ns() // 1_000_000}:{secrets.token_hex(16)}"
            source_id = "401"
            source_text = f"{sid} {args.transcript}"
            revision = digest(["123", source_text, "456", "", source_id, None, "", None])
            request_id = "da_" + digest(["fixture-only", source_id])[:32]
            origin = dict(kind="owner_direct", installation_id="fixture-only", request_id=request_id,
                          actor_id="123", requester_id="123", channel_id="456",
                          message_id=source_id, revision=revision)
            composer = dict(session=sid, session_instance=instance, text=args.transcript, origin=origin)
            request = dict(op="semantic_send", session_id=sid, operation_id=semantic,
                           body_version=1, composer_send=composer)
            assert owner(env, request, caps=CAPS)["op"] == "error"
            ledger["messages"][source_id] = dict(operation_id=request_id, revision=revision, text=source_text,
                route=dict(guild_id="", channel_id="456", message_id=source_id),
                author=dict(id="123"), authority="owner_direct", supervisor_socket=socket,
                state="sending", worker_operation=semantic)
            ledger["worker_inputs"][semantic] = dict(source_id=source_id, provider="claude", composer=composer)
            save(ledger_path, ledger)
            changed = request | dict(composer_send=composer | dict(text=args.transcript + "."))
            assert owner(env, changed, caps=CAPS)["op"] == "error"
            for _ in range(2):
                reply = owner(env, request, caps=CAPS, timeout=12)
                assert reply["op"] == "ok" and reply["operation_id"] == semantic, reply
            receipt = json.loads(run("message", sid, "--status", "--operation-id", semantic))
            assert receipt["state"] == "submitted" and receipt["origin"] == origin
            assert receipt["session"] == sid and receipt["session_instance"] == instance
            assert receipt["operation_id"] == semantic and receipt["agent"] == "claude"
            assert receipt["native_session_id"] == native and receipt["native_generation"] == descriptor["generation"]
            await_value(lambda: REPLY in run("peek", sid) and sum(
                row.get("subtype") == "turn_duration" for row in transcript_rows(transcript)) >= 2)
            observed = disk(session / "observation.json")
            assert observed["conversation_id"] == native and observed["token"] == identity["token"]
            assert disk(session / "owner.json") == identity and len(listed(env)) == 1
            assert json.loads(run("message", sid, "--status", "--operation-id", semantic)) == receipt
        except Exception:
            print((root / "daemon.log").read_text()[-1000:], file=sys.stderr)
            if sid:
                print(run("peek", sid), file=sys.stderr)
            raise
        finally:
            for row in listed(env):
                if row["status"]["Process"] != "exited":
                    run("kill", row["id"])
            await_value(lambda: all(row["status"]["Process"] == "exited" for row in listed(env)))
    evidence = check_turn(transcript, native, work, model)
    print(json.dumps(dict(claude=version, launch=status["state"], sessions=1, launch_replay=True,
                          cutover="synthetic personal DM", semantic_replay=True, receipt=receipt["state"],
                          conflicting_launch_refused=True, missing_cutover_refused=True, changed_input_refused=True,
                          inference="loopback", input=args.transcript, native_session=native, **evidence)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("swarm", type=Path)
    parser.add_argument("claude", type=Path)
    parser.add_argument("transcript")
    args = parser.parse_args()
    if not __debug__:
        parser.error("verification requires assertions")
    if not args.transcript.strip() or not args.transcript.isprintable() or len(args.transcript.encode()) > 4096:
        parser.error("supply one nonempty transcript line up to 4096 bytes")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR", "/tmp"), prefix="c") as tmp, \
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        server.prompts = []
        server.transcript = args.transcript
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(Path(tmp).resolve(), server, args)
        finally:
            server.shutdown()
