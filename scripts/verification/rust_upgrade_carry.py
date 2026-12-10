"""Carry running Claude sessions through a managed activation with a loopback model.

A private managed installation holds two stamped builds. One Claude session ran a turn
and one never did. `swarm upgrade --activate` must stop both, reap a dead writer marker,
switch the release, restart the daemon on the new build and reopen both sessions with
the same name and tag, the first one on its original conversation.
"""
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from native_fixture_sandbox import guarded, check_guards
from rust_claude_worker_input import Provider, save

TASK = "Reply with a short synthetic test answer."


def private(path, data=None, mode=0o600):
    if data is None:
        path.mkdir(mode=0o700)
        path.chmod(0o700)
    else:
        path.write_bytes(data)
        path.chmod(mode)


def slot(install, binary):
    card_bytes = subprocess.check_output([binary, "release-info"], env={})
    card = json.loads(card_bytes)
    name = f"{card['version']}-{card['source']}"
    directory = install / "releases" / name
    private(directory)
    private(directory / "swarm", Path(binary).read_bytes(), 0o755)
    private(directory / "compat.json", card_bytes, 0o644)
    members = {member: hashlib.sha256((directory / member).read_bytes()).hexdigest()
               for member in ("swarm", "compat.json")}
    private(directory / ".members.json", json.dumps(members).encode())
    return name


def managed(root, old, new):
    install = root / "install"
    for name in ("", "releases", "routes", "inflight", "effects"):
        private(install / name)
    first, second = slot(install, old), slot(install, new)
    for name in ("writers.lock", "admin.lock"):
        private(install / name, b"")
    private(install / ".swarm-managed", b"2\n")
    route = install / "routes" / "route-fixture"
    private(route)
    private(route / "record.json", json.dumps(dict(active=first, previous=None, held=None)).encode())
    (route / "swarm").symlink_to(Path("../..") / "releases" / first / "swarm")
    (install / "current").symlink_to("routes/route-fixture")
    (install / "swarm").symlink_to("current/swarm")
    private(install / "staged.json", json.dumps(dict(
        route="routes/route-fixture", **{"from": first}, to=second, downgrade=False)).encode())
    # A writer killed without cleanup; its PID cannot exist.
    private(install / "inflight" / "2147483647-1", first.encode())
    return install, second


def verify(old, new, installed, root, server):
    home, work, state, tools = [root / name for name in ("home", "work", "s", "bin")]
    for directory in (home, work, state, tools, home / ".claude"):
        directory.mkdir(mode=0o700)
    shutil.copyfile(installed, tools / "claude")
    (tools / "claude").chmod(0o700)
    install, target = managed(root, old, new)
    swarm = install / "swarm"
    sock = str(root / "d")
    env = dict(PATH=f"{tools}:/usr/bin:/bin", HOME=str(home), TMPDIR=str(root), TERM="xterm-256color",
               LANG="en_US.UTF-8", ANTHROPIC_API_KEY="synthetic-carry",
               SWARM_DAEMON_STATE=str(state), SWARM_DAEMON_SOCK=sock,
               SWARM_DAEMON_LOCK=str(root / "owner.lock"), SWARM_DAEMON_LOG=str(root / "owner.log"))
    guard = lambda argv: guarded(argv, root, [server.server_port])
    version = subprocess.check_output(guard([tools / "claude", "--version"]), env=env, text=True).split()[0]
    save(home / ".claude.json", dict(hasCompletedOnboarding=True, lastOnboardingVersion=version,
         theme="dark", projects={str(work): dict(hasTrustDialogAccepted=True)},
         customApiKeyResponses=dict(approved=[env["ANTHROPIC_API_KEY"]], rejected=[])))
    save(home / ".claude/settings.json", dict(env=dict(
        ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
        CLAUDE_CODE_TMPDIR=str(root), CLAUDE_CODE_MAX_RETRIES="0")))
    check_guards(root, [server.server_port])

    def cli(*args, timeout=15):
        run = subprocess.run(guard([swarm, *args]), env=env, cwd=work, capture_output=True, timeout=timeout)
        assert run.returncode == 0, (args, run.stdout.decode(errors="replace"), run.stderr.decode(errors="replace"))
        return run.stdout

    def request(op, **fields):
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(60)
            peer.connect(sock)
            def send(message):
                payload = json.dumps(message).encode()
                peer.sendall(struct.pack(">I", len(payload) + 1) + b"\x01" + payload)
            def exact(size):
                data = b""
                while len(data) < size:
                    chunk = peer.recv(size - len(data))
                    assert chunk, "daemon closed the connection"
                    data += chunk
                return data
            def receive():
                while True:
                    body = exact(struct.unpack(">I", exact(4))[0])
                    if body[:1] == b"\x01":
                        return json.loads(body[1:])
            send(dict(op="hello", endpoint_id="", protocol_version=1, capabilities=[]))
            hello = receive()
            send(dict(op=op, endpoint_id=hello["endpoint_id"], **fields))
            while (reply := receive())["op"] not in (op, "ok", "error"):
                pass
            return hello, reply

    def eventually(test, label, timeout=30):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if value := test():
                return value
            time.sleep(.2)
        raise AssertionError(label)

    def answered(sid):
        display = cli("peek", sid)
        if b"trust the files" in display and b"trust this folder" in display:
            cli("send", sid, "--key", "enter")
        return b"Synthetic native input processed" in display

    def rows():
        return {row["id"]: row for row in json.loads(cli("ls", "--json"))}

    def conversation(sid):
        proof = state / "rust-v1" / sid.split("/")[1] / "observation.json"
        return proof.exists() and json.loads(proof.read_text()).get("conversation_id")

    subprocess.Popen(guard([swarm, "daemon"]), env=env, cwd=work, stdout=subprocess.DEVNULL,
                     stderr=subprocess.DEVNULL, start_new_session=True)
    eventually(lambda: Path(sock).exists(), "daemon")
    resumed = cli("spawn", "--cli", "claude", "--name", "carry resumed", "--dir", str(work),
                  "--prompt", TASK).decode().strip()
    eventually(lambda: answered(resumed), "original loopback turn")
    native = eventually(lambda: conversation(resumed), "original conversation id")
    _, launched = request("launch", launch=dict(agent="claude", name="carry fresh", cwd=str(work),
                                                env=[f"{k}={v}" for k, v in env.items()], cols=100, rows=30,
                                                options={}))
    fresh = launched["session"]["id"]
    for sid, tag in ((resumed, "WIP"), (fresh, "REVIEW")):
        assert request("set_tag", session_id=sid, tag=tag)[1]["op"] == "ok"

    start = time.monotonic()
    run = subprocess.run(guard([swarm, "upgrade", "--activate"]), env=env, cwd=work,
                         capture_output=True, timeout=600)
    print(run.stdout.decode(errors="replace"))
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    print(f"activation with carry took {time.monotonic() - start:.1f}s")
    assert cli("version").decode().split()[1] == target.split("-")[0]
    hello, _ = request("list")
    assert hello["build_version"] == target.split("-")[0], hello
    assert not (install / "inflight" / "2147483647-1").exists(), "dead writer marker was reaped"
    after = {row["name"]: row for row in rows().values() if row["status"]["Process"] == "running"}
    assert set(after) == {"carry resumed", "carry fresh"}, after
    assert after["carry resumed"]["tag"] == "WIP" and after["carry fresh"]["tag"] == "REVIEW"
    assert after["carry resumed"]["resumed_from"] == resumed, after["carry resumed"]
    successor = after["carry resumed"]["id"]
    eventually(lambda: conversation(successor) == native, "resumed on the original conversation", 60)
    carry = json.loads(cli("upgrade", "status"))["carry"]
    assert carry["phase"] == "done" and not carry["activation"], carry
    assert {e["name"]: e["outcome"] for e in carry["sessions"]} == {
        "carry resumed": "resumed", "carry fresh": "fresh"}, carry
    # A crash after the carry: the resumed agent is gone, restore brings it back once.
    cli("kill", successor)
    eventually(lambda: rows()[successor]["status"]["Process"] != "running", "stopped successor")
    plan = cli("restore", "--dry-run").decode()
    print(plan)
    assert f"resume   carry resumed from {successor}" in plan and "running  carry fresh" in plan, plan
    print(cli("restore", timeout=200).decode())
    again = {row["name"]: row for row in rows().values() if row["status"]["Process"] == "running"}
    assert again["carry resumed"]["resumed_from"] == successor and again["carry resumed"]["tag"] == "WIP"
    assert again["carry fresh"]["id"] == after["carry fresh"]["id"], "running agent was not relaunched"
    eventually(lambda: conversation(again["carry resumed"]["id"]) == native, "restored conversation", 60)
    print(f"Claude {version}: activation carried a resumed and a fresh session with name and tag;"
          f" conversation {native} kept")


if __name__ == "__main__":
    old, new, provider = sys.argv[1:4]
    root = Path(tempfile.mkdtemp(prefix="uc-", dir=Path("/tmp").resolve()))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    server.observed = []
    server.sentinel = root / "must-not-exist"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        verify(old, new, provider, root, server)
    finally:
        server.shutdown()
        for log in ("install/carry.log", "owner.log"):
            if (root / log).exists():
                print(f"--- {log}\n" + (root / log).read_text()[-4000:])
