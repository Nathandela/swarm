"""Carry Claude and Codex sessions through a managed activation with loopback models.

A private managed installation holds two stamped builds. A Claude and a Codex session
ran a turn and a Claude session never did. Explicit carry must stop them,
reap a dead writer marker, switch the release, restart the daemon on the new build and
reopen all three with the same name and tag, the first two on their conversations.
After the owner stops one successor and every Swarm process is killed, as in a crash,
`swarm restore` must resume the other two conversations and leave the stopped one alone.

For an outgoing bridge, place signed distributions dist/ and dist-next/ and their
trusted public.pem beside the old fixture binary. Keep signing keys outside the fixture.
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
from parity_codex import model_fixture

TASK = "Reply with a short synthetic test answer."


def require_private_pids():
    host = os.environ.get("SWARM_NATIVE_FIXTURE_HOST_PIDNS", "")
    if (sys.platform != "linux" or not host.isdecimal()
            or os.stat("/proc/self/ns/pid").st_ino == int(host)
            or not os.path.samefile("/proc/1/ns/pid", "/proc/self/ns/pid")):
        raise SystemExit("carry crash test requires provider_native_linux.sh with a private PID namespace")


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


def legacy_slots(install, old, new):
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
    return first, second


def managed(root, old, new):
    install = root / "install"
    source = json.loads(subprocess.check_output([old, "release-info"], env={}))
    carry = []
    if "live_adoption" in source:
        assert source["live_adoption"] == 1
        fixture = Path(old).parent
        subprocess.run([old, "upgrade", "install", "--dist", fixture / "dist",
                        "--public-key", fixture / "public.pem", "--prefix", install],
                       env={}, check=True, timeout=300)
        subprocess.run([install / "swarm", "upgrade", "--stage", "--dist", fixture / "dist-next"],
                       env={}, check=True, timeout=300)
        stage = json.loads((install / "staged.json").read_bytes())
        first, second = stage["from"], stage["to"]
        for name, binary in ((first, old), (second, new)):
            assert (install / "releases" / name / "swarm").read_bytes() == Path(binary).read_bytes()
        carry = ["--carry"]
    else:
        first, second = legacy_slots(install, old, new)
    # A writer killed without cleanup; its PID cannot exist.
    private(install / "inflight" / "2147483647-1", first.encode())
    return install, second, carry


def verify(old, new, installed, codex, root, server):
    home, work, state, tools = [root / name for name in ("home", "work", "s", "bin")]
    for directory in (home, work, state, tools, home / ".claude", home / ".codex"):
        directory.mkdir(mode=0o700)
    for name, binary in (("claude", installed), ("codex", codex)):
        shutil.copyfile(binary, tools / name)
        (tools / name).chmod(0o700)
    codex_model, _ = model_fixture(root, False)
    ports = [server.server_port, codex_model.server_port]
    check_guards(root, ports)
    install, target, carry_args = managed(root, old, new)
    swarm = install / "swarm"
    sock = str(root / "d")
    env = dict(PATH=f"{tools}:/usr/bin:/bin", HOME=str(home), TMPDIR=str(root), TERM="xterm-256color",
               LANG="en_US.UTF-8", ANTHROPIC_API_KEY="synthetic-carry",
               SWARM_DAEMON_STATE=str(state), SWARM_DAEMON_SOCK=sock,
               SWARM_DAEMON_LOCK=str(root / "owner.lock"), SWARM_DAEMON_LOG=str(root / "owner.log"))
    guard = lambda argv: guarded(argv, root, ports)
    version = subprocess.check_output(guard([tools / "claude", "--version"]), env=env, text=True).split()[0]
    save(home / ".claude.json", dict(hasCompletedOnboarding=True, lastOnboardingVersion=version,
         theme="dark", projects={str(work): dict(hasTrustDialogAccepted=True)},
         customApiKeyResponses=dict(approved=[env["ANTHROPIC_API_KEY"]], rejected=[])))
    save(home / ".claude/settings.json", dict(env=dict(
        ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
        CLAUDE_CODE_TMPDIR=str(root), CLAUDE_CODE_MAX_RETRIES="0")))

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

    def answered(sid, reply=b"Synthetic native input processed"):
        display = cli("peek", sid)
        if b"trust the files" in display and b"trust this folder" in display:
            cli("send", sid, "--key", "enter")
        return reply in display

    def rows():
        return {row["id"]: row for row in json.loads(cli("ls", "--json"))}

    def live():
        return {row["name"]: row for row in rows().values() if row["status"]["Process"] == "running"}

    def conversation(sid):
        proof = state / "rust-v1" / sid.split("/")[1] / "observation.json"
        return proof.exists() and json.loads(proof.read_text()).get("conversation_id")

    def crash():
        """Kill every process in this sandbox except this witness and its ancestors."""
        require_private_pids()
        keep, pid = {os.getpid()}, os.getpid()
        while pid > 1:
            pid = int(Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[1])
            keep.add(pid)
        for entry in Path("/proc").iterdir():
            if entry.name.isdigit() and int(entry.name) not in keep:
                try:
                    os.kill(int(entry.name), 9)
                except ProcessLookupError:
                    pass

    subprocess.Popen(guard([swarm, "daemon"]), env=env, cwd=work, stdout=subprocess.DEVNULL,
                     stderr=subprocess.DEVNULL, start_new_session=True)
    eventually(lambda: Path(sock).exists(), "daemon")
    claude = cli("spawn", "--cli", "claude", "--name", "carry claude", "--dir", str(work),
                 "--prompt", TASK).decode().strip()
    eventually(lambda: answered(claude), "Claude loopback turn")
    codex = cli("spawn", "--cli", "codex", "--name", "carry codex", "--dir", str(work),
                "--prompt", TASK, timeout=120).decode().strip()
    eventually(lambda: answered(codex, b"Native loopback reply."), "Codex loopback turn", 60)
    native = {"carry claude": eventually(lambda: conversation(claude), "Claude conversation"),
              "carry codex": eventually(lambda: conversation(codex), "Codex conversation")}
    _, launched = request("launch", launch=dict(agent="claude", name="carry fresh", cwd=str(work),
                                                env=[f"{k}={v}" for k, v in env.items()], cols=100, rows=30,
                                                options={}))
    fresh = launched["session"]["id"]
    tags = {"carry claude": "WIP", "carry codex": "CODEX", "carry fresh": "REVIEW"}
    for sid, name in ((claude, "carry claude"), (codex, "carry codex"), (fresh, "carry fresh")):
        assert request("set_tag", session_id=sid, tag=tags[name])[1]["op"] == "ok"
    before = {"carry claude": claude, "carry codex": codex}

    start = time.monotonic()
    run = subprocess.run(guard([swarm, "upgrade", "--activate", *carry_args]), env=env, cwd=work,
                         capture_output=True, timeout=900)
    print(run.stdout.decode(errors="replace"))
    assert run.returncode == 0, run.stderr.decode(errors="replace")
    print(f"activation with carry took {time.monotonic() - start:.1f}s")
    assert cli("version").decode().split()[1] == target.split("-")[0]
    hello, _ = request("list")
    assert hello["build_version"] == target.split("-")[0], hello
    assert not (install / "inflight" / "2147483647-1").exists(), "dead writer marker was reaped"
    after = live()
    assert set(after) == set(tags), after
    assert all(after[name]["tag"] == tag for name, tag in tags.items()), after
    for name, original in before.items():
        assert after[name]["resumed_from"] == original, after[name]
        eventually(lambda: conversation(after[name]["id"]) == native[name], f"{name} conversation kept", 90)
    carry = json.loads(cli("upgrade", "status"))["carry"]
    assert carry["phase"] == "done" and not carry["activation"], carry
    assert "env" not in json.dumps(carry["sessions"]), "printed manifest omits environments"
    assert {e["name"]: e["outcome"] for e in carry["sessions"]} == {
        "carry claude": "resumed", "carry codex": "resumed", "carry fresh": "fresh"}, carry

    # The owner stops one agent, then the host crashes: every Swarm process dies.
    cli("kill", after["carry fresh"]["id"])
    eventually(lambda: "carry fresh" not in live(), "owner stop")
    crash()
    time.sleep(1)
    plan = cli("restore", "--dry-run").decode()
    print(plan)
    assert "carry manifest recorded" in plan, plan
    restored = subprocess.run(guard([swarm, "restore"]), env=env, cwd=work, capture_output=True, timeout=600)
    print(restored.stdout.decode(errors="replace"))
    assert restored.returncode == 0, restored.stderr.decode(errors="replace")
    report = restored.stdout.decode()
    assert "skipped" in report and "carry fresh" in report, report
    again = live()
    assert set(again) == {"carry claude", "carry codex"}, again
    outcomes = {e["name"]: e for e in json.loads(cli("upgrade", "status"))["carry"]["sessions"]}
    for name in before:
        assert again[name]["tag"] == tags[name] and again[name]["cwd"] == str(work), again[name]
        # A writer killed without an exit record releases its conversation (swarm-dy0.2).
        assert outcomes[name]["outcome"] == "resumed", outcomes[name]
        assert again[name]["resumed_from"] == after[name]["id"], again[name]
        eventually(lambda: conversation(again[name]["id"]) == native[name], f"{name} restored", 90)
    second = subprocess.run(guard([swarm, "restore"]), env=env, cwd=work, capture_output=True, timeout=300)
    assert second.returncode == 0 and set(live()) == set(again), second.stdout
    assert {r["id"] for r in live().values()} == {r["id"] for r in again.values()}, "restore is idempotent"
    print(f"Claude {version} and Codex carried with name, tag and conversation; restore after a crash"
          " resumed both conversations once and left the owner-stopped agent alone")


if __name__ == "__main__":
    require_private_pids()
    old, new, provider, codex = sys.argv[1:5]
    root = Path(tempfile.mkdtemp(prefix="uc-", dir=Path("/tmp").resolve()))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    server.observed = []
    server.sentinel = root / "must-not-exist"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        verify(old, new, provider, codex, root, server)
    finally:
        server.shutdown()
        for log in ("install/carry.log", "owner.log"):
            if (root / log).exists():
                print(f"--- {log}\n" + (root / log).read_text()[-4000:])
