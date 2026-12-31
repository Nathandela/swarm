#!/usr/bin/env python3
"""Qualify an installed Claude/Codex hands-off launch on a disposable checkout."""
import argparse
import http.server
import io
import json
import os
import re
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading

sys.dont_write_bytecode = True
from native_fixture_sandbox import check_guards, guarded
from parity_codex import model_fixture
from parity_runtime import control, fixtures, read_control
from rust_claude_worker_input import Provider, save
from codex_relocation import subscription_login as codex_login
from rust_claude_resume import subscription_login as claude_login

SOURCE = "PRIVATE_SOURCE_TURN_FIXTURE_MARKER"
FOLLOWUP = "PRIVATE_SOURCE_FOLLOWUP_FIXTURE_MARKER"


def text_parts(content):
    if isinstance(content, str):
        return [content]
    return [part["text"] for part in content if "text" in part]


class ClaudeModel(Provider):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        request = json.loads(body)
        for message in request.get("messages", []):
            if message.get("role") == "user":
                parts = text_parts(message.get("content", []))
                self.server.prompts.extend(parts)
                # Claude also makes auxiliary requests that flatten newlines.
                # Keep those for the privacy assertions, but verify all five
                # literal pointer lines on the tool-enabled agent request.
                if request.get("stream") and request.get("tools"):
                    self.server.agent_prompts.extend(parts)
        stream, self.rfile = self.rfile, io.BytesIO(body)
        try:
            super().do_POST()
        finally:
            self.rfile = stream


def verify(root, candidate, claude, codex, anthropic, source_agent, subscription=False, supervised=False):
    for name in ("bin", "home", "home/.claude", "home/.codex", "runtime", "tmp", "work", "state"):
        (root / name).mkdir(mode=0o700)
    source = Path(__file__).resolve().parent
    for name, path in (("swarm", candidate), ("claude", claude), ("codex", codex),
                       ("driver", source / "parity/swarm-parity")):
        dest = root / "bin" / name
        shutil.copyfile(path, dest)
        dest.chmod(0o700)
    work = root / "work"
    home = root / "home"
    env = fixtures.environment(root)
    env.pop("CLAUDE_CONFIG_DIR")
    env["ANTHROPIC_API_KEY"] = "synthetic-resume"
    codex_prompts = []
    target_agent = "codex" if source_agent == "claude" else "claude"
    prompts = {"codex": codex_prompts, "claude": anthropic.prompts}
    received = prompts[target_agent]
    responses = {"codex": b"Synthetic Codex answer.", "claude": b"Synthetic native input processed"}

    def respond(items):
        codex_prompts.extend(part for item in items if item.get("role") == "user"
                             for part in text_parts(item.get("content", [])))
        return responses["codex"].decode()

    openai, _ = model_fixture(root, False, answer_for_input=respond)
    ports = [anthropic.server_port, openai.server_port]
    command = guarded([root / "bin/swarm"], root, ports)
    mac_guard = None
    if sys.platform == "darwin":
        from macos_codex_fixture import Guard, RUST_ID

        endpoint = root / "state/rust-v1" / RUST_ID / "b"
        mac_guard = Guard(root, root / "state", ports[0], False,
                          endpoints=[endpoint], extra_ports=ports[1:])
        command = [mac_guard.wrap(root / "bin/swarm", "guarded-swarm")]
        env["SWARM_FIXTURE_CODEX_ID"] = RUST_ID

    def invoke(*args):
        result = subprocess.run([*command, *args], env=env, cwd=work,
                                capture_output=True, timeout=10, check=True)
        return result.stdout

    def launch(request, caps=()):
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(12)
            peer.connect(env["SWARM_DAEMON_SOCK"])
            control(peer, "hello", endpoint_id="", protocol_version=1, capabilities=caps)
            hello = read_control(peer)
            assert all(cap in hello["capabilities"] for cap in caps), hello
            control(peer, "launch", endpoint_id=hello["endpoint_id"], launch=request)
            return read_control(peer)

    def rows():
        return json.loads(invoke("ls", "--json"))

    daemon = board = None
    try:
        check_guards(root, ports)
        version = subprocess.check_output(guarded([root / "bin/claude", "--version"], root, ports),
                                          env=env, text=True).split()[0]
        save(home / ".claude.json", dict(hasCompletedOnboarding=True, lastOnboardingVersion=version,
             theme="dark", projects={str(work): dict(hasTrustDialogAccepted=True)},
             customApiKeyResponses=dict(approved=[env["ANTHROPIC_API_KEY"]], rejected=[])))
        save(home / ".claude/settings.json", dict(env=dict(
            ANTHROPIC_BASE_URL=f"http://127.0.0.1:{anthropic.server_port}",
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
            CLAUDE_CODE_TMPDIR=str(root), CLAUDE_CODE_MAX_RETRIES="0")))

        def subscribe(account):
            """Log the source CLI in by subscription; the loopback models never check it."""
            if source_agent == "codex":
                codex_login(home / ".codex/auth.json", account)
            else:
                claude_login(home, account, f"organization-{account}")

        if subscription:
            if source_agent == "codex":
                config = home / ".codex/config.toml"
                config.write_text(config.read_text() + "\n[features]\nplugins=false\napps=false\n")
            else:
                env.pop("ANTHROPIC_API_KEY")
            subscribe("before")
        with (root / "daemon-output.log").open("wb") as log:
            daemon = subprocess.Popen([*command, "daemon"], env=env, cwd=work, stdout=log, stderr=log)
            fixtures.wait_for(lambda: Path(env["SWARM_DAEMON_SOCK"]).exists(), "fixture owner")
            sid = invoke("spawn", "--cli", source_agent, "--name", "CrossSource",
                         "--dir", str(work), "--prompt", SOURCE).decode().strip()
            local = sid.split("/")[-1]
            source_dir = root / "state/rust-v1" / local
            observation = source_dir / "observation.json"

            def replied(sid, agent):
                try:
                    screen = invoke("peek", sid)
                except subprocess.CalledProcessError as error:
                    row = next(row for row in rows() if row["id"] == sid)
                    if row["status"]["Process"] == "exited":
                        raise RuntimeError(error.stderr.decode(errors="replace")) from error
                    return False
                (root / f"{agent}-screen.txt").write_bytes(screen)
                if b"Do you want to use this API key?" in screen and b"No (recommended)" in screen:
                    invoke("send", sid, "--key", "up")
                    invoke("send", sid, "--key", "enter")
                if b"I am using this for local development" in screen:
                    invoke("send", sid, "--key", "down")
                    invoke("send", sid, "--key", "enter")
                if b"trust the files" in screen and b"trust this folder" in screen:
                    invoke("send", sid, "--key", "enter")
                return responses[agent] in screen

            fixtures.wait_for(lambda: replied(sid, source_agent) and observation.exists(),
                              "authenticated native source turn", timeout=25)
            native = json.loads(observation.read_text())["conversation_id"]

            def native_transcript(agent, cid, marker):
                directory = home / (".claude/projects" if agent == "claude" else ".codex/sessions")
                prefix = "" if agent == "claude" else "*-"
                return next((path for path in directory.rglob(f"{prefix}{cid}.jsonl")
                             if marker.encode() in path.read_bytes()), None)

            transcript = fixtures.wait_for(lambda: native_transcript(source_agent, native, SOURCE),
                                           "native source persisted the original turn")

            def user_turns():
                return [row for row in map(json.loads, transcript.read_text().splitlines())
                        if row["type"] == "user" or
                        (row["type"] == "event_msg" and row["payload"]["type"] == "user_message")]

            baseline = user_turns()
            original_owner = (source_dir / "owner.json").read_bytes()
            request = dict(agent=target_agent, cwd=str(root), initial_prompt="CLIENT_FORGED_PROMPT",
                           options={"handoff_from": sid})
            caps = ("hands-off-handoff",)
            assert launch(request)["op"] == "error"
            lost = launch(request | {"options": {"handoff_from": sid + "missing"}}, caps)
            assert lost["op"] == "error", lost
            backup = transcript.with_suffix(".parked")
            transcript.rename(backup)
            try:
                transcript.symlink_to(backup)
                refused = launch(request, caps)
                assert refused["op"] == "error", refused
            finally:
                transcript.unlink()
                backup.rename(transcript)
            moved = work.with_name("moved")
            work.rename(moved)
            try:
                work.mkdir()
                refused = launch(request, caps)
                assert refused["op"] == "error" and "checkout identity changed" in refused["error"], refused
            finally:
                work.rmdir()
                moved.rename(work)
            assert [row["id"] for row in rows()] == [sid] and not received
            if subscription:
                subscribe("after")
                print(f"{source_agent} source changed subscription account before the hands-off")

            board = fixtures.Board(command, root, env)
            board.resize(118, 30)
            board.wait_bytes(b"CrossSource")
            board.send(b"h")

            def handoff_frame():
                board.drain()
                latest = board.capture[board.capture.rfind(b"\x1b[H\x1b[2J"):]
                return re.sub(rb"\x1b\[[0-9;]*m", b"", latest).decode(errors="replace")

            def target_selected(agent):
                return f"◂ {agent} ▸" in handoff_frame()

            def detected():
                return next((agent for agent in ("claude", "codex") if target_selected(agent)), None)

            selected = fixtures.wait_for(detected, "installed handoff targets", timeout=25)
            if selected != target_agent:
                board.send(b"\x1b[C" if target_agent == "codex" else b"\x1b[D")
                fixtures.wait_for(lambda: target_selected(target_agent), "selected target " + target_agent)

            def landed(child):
                board.drain()
                screen = re.sub(rb"\x1b\[[0-9;?<>=]*[A-Za-z]", b" ", bytes(board.capture[-6000:]))
                return f"{child['name']}".encode() in screen and b"ctrl+q returns to swarm" in screen

            def successor():
                return next((row for row in rows() if row.get("spawned_from") == local), None)

            if supervised:
                fixtures.wait_for(lambda: next(row for row in rows() if row["id"] == sid)
                                  ["status"].get("Turn") == "idle", "idle source", timeout=25)
                if "◂ hands-off ▸" in handoff_frame():
                    board.send(b"\t\t\t\x1b[D")
                fixtures.wait_for(lambda: "◂ supervised ▸" in handoff_frame(), "supervised method")
                board.send(b"\r")
                fixtures.wait_for(lambda: any("handoff --cli" in text for text in prompts[source_agent]),
                                  "source received the supervised handoff instruction", timeout=25)
                assert [row["id"] for row in rows()] == [sid]
                # The loopback model cannot run tools: run the instructed command as the source would.
                context = work / "handoff-context.md"
                context.write_text("Goal: synthetic supervised handoff. Next step: none.\n")
                subprocess.run([*command, "handoff", "--cli", target_agent, "--supervision", "none",
                                "--context-file", str(context)], env=dict(env, SWARM_SESSION_ID=local),
                               cwd=work, capture_output=True, timeout=60, check=True)
                child = fixtures.wait_for(successor, "supervised successor", timeout=20)
                assert child["agent"] == target_agent and child["spawn_intent"] == "handoff", child
                fixtures.wait_for(lambda: landed(child), "board landed in the supervised successor")
                print(f"{source_agent} → {target_agent}: supervised handoff landed the board in its successor")
                for row in rows():
                    invoke("kill", row["id"])
                return
            if "◂ supervised ▸" in handoff_frame():
                board.send(b"\t\t\t\x1b[C")
            fixtures.wait_for(lambda: "◂ hands-off ▸" in handoff_frame(), "hands-off method")
            board.send(b"\r")
            disclosure = (f"cross-CLI handoff: {target_agent} will be told to read a transcript written by "
                          f"{source_agent} - y confirm, n cancel")
            fixtures.wait_for(lambda: disclosure in handoff_frame(), "cross-CLI transcript disclosure")
            assert [row["id"] for row in rows()] == [sid] and not received
            board.send(b"n")
            fixtures.wait_for(lambda: (frame := handoff_frame()) and "◂ hands-off ▸" in frame
                              and disclosure not in frame, "cancelled disclosure")
            assert [row["id"] for row in rows()] == [sid] and not received
            board.send(b"\r")
            fixtures.wait_for(lambda: disclosure in handoff_frame(), "renewed disclosure")
            board.send(b"y")
            child = fixtures.wait_for(successor, "confirmed native successor", timeout=20)
            assert child["agent"] == target_agent and child["cwd"] == str(work), child
            fixtures.wait_for(lambda: landed(child), "board landed in the hands-off successor")
            assert child["spawn_intent"] == "handoff" and not child.get("supervision"), child

            def pointer():
                replied(child["id"], target_agent)
                agent_prompts = anthropic.agent_prompts if target_agent == "claude" else received
                return next((text for text in agent_prompts if f"conversation uid: {native}" in text), None)

            prompt = fixtures.wait_for(pointer, "native destination loopback opening prompt", timeout=25)
            pointers = "\n".join(("<pointers>", f"conversation uid: {native}",
                                  f"transcript file: {transcript}", f"working directory: {work}",
                                  f"source agent: {source_agent}", f"source swarm session: {local}", "</pointers>"))
            assert pointers in prompt
            fixtures.wait_for(lambda: replied(child["id"], target_agent),
                              "native destination displayed the synthetic answer", timeout=15)
            child_dir = root / "state/rust-v1" / child["id"].split("/")[-1]
            if target_agent == "claude":
                observed = child_dir / "observation.json"
                def destination_project():
                    if not observed.exists():
                        return False
                    cid = json.loads(observed.read_text())["conversation_id"]
                    assert cid != native
                    path = native_transcript("claude", cid, f"conversation uid: {native}")
                    if path is None:
                        return False
                    return any(row.get("cwd") == str(work) and row.get("sessionId") == cid
                               and row["type"] == "user"
                               and any(pointers in text for text in text_parts(row["message"]["content"]))
                               for row in map(json.loads, path.read_text().splitlines()))

                fixtures.wait_for(destination_project, "native Claude wrote the pointer in the source project")
            assert user_turns() == baseline
            assert (source_dir / "owner.json").read_bytes() == original_owner
            assert next(row for row in rows() if row["id"] == sid)["status"]["Process"] == "running"
            invoke("send", sid, "--text", FOLLOWUP)
            fixtures.wait_for(lambda: FOLLOWUP.encode() in transcript.read_bytes()
                              and any(FOLLOWUP in text for text in prompts[source_agent]),
                              "original provider continued in its unchanged transcript")
            private_text = (SOURCE, responses[source_agent].decode())
            assert not any(original in text for text in received for original in private_text)
            assert len(rows()) == 2
            origin = json.loads((source_dir / "session.json").read_text())["provider"]
            target = json.loads((child_dir / "session.json").read_text())["provider"]
            print(f"{source_agent} {origin['version']} → {target_agent} {target['version']}: "
                  "board cancellation and "
                  "confirmation, native pointer-only prompt, refusal and original continuation passed")
            for row in rows():
                invoke("kill", row["id"])
    except Exception:
        if board:
            print(repr(bytes(board.capture[-2400:])), file=sys.stderr)
        raise
    finally:
        try:
            if board:
                os.close(board.master)
                os.close(board.slave)
                if board.child.poll() is None:
                    board.child.kill()
                board.child.wait(timeout=10)
        finally:
            if daemon and daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=10)
            openai.shutdown()
            openai.server_close()
            if mac_guard:
                cleanup = fixtures.reap(root, None, {})
                assert not cleanup["remaining"], cleanup
                mac_guard.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=fixtures.binary_path)
    parser.add_argument("claude", type=fixtures.binary_path)
    parser.add_argument("codex", type=fixtures.binary_path)
    parser.add_argument("--source", choices=("claude", "codex"), default="claude")
    parser.add_argument("--subscription", action="store_true",
                        help="log the source in by subscription and change account before the hands-off")
    parser.add_argument("--supervised", action="store_true",
                        help="use the supervised method and require the board to land in the successor")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="ch-", dir=Path("/tmp").resolve()))
    model = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ClaudeModel)
    model.daemon_threads = True
    model.observed = []
    model.prompts = []
    model.agent_prompts = []
    model.sentinel = root / "must-not-exist"
    threading.Thread(target=model.serve_forever, daemon=True).start()
    success = False
    try:
        verify(root, args.candidate, args.claude, args.codex, model, args.source, args.subscription,
               args.supervised)
        assert not model.sentinel.exists()
        success = True
    finally:
        model.shutdown()
        model.server_close()
        cleanup = fixtures.reap(root, None, {})
        print("cleanup", cleanup)
        assert not cleanup["remaining"], cleanup
        if success:
            shutil.rmtree(root)
        else:
            print(f"retained private fixture at {root}", file=sys.stderr)
