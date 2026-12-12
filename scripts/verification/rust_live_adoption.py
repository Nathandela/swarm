#!/usr/bin/env python3
"""Exercise an exact signed bridge pair on thirty synthetic Claude PTYs.

Run with --bootstrap SWARM --old-dist DIR --new-dist DIR --public-key PEM
--evidence NEW_FILE. Use --expect-incompatible for an unapproved target.
Both distributions are staged offline. Native provider trials are separate.
"""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time

from parity_runtime import attach, control, fixtures, read_control, read_frame, screen_text, send_frame


WORKERS = 30
CLAUDE = r"""#!/usr/bin/env python3
import json, os, shlex, subprocess, sys, tty
from pathlib import Path

if '--version' in sys.argv:
    print('2.1.100 (Claude Code)')
    sys.exit(0)
index = int(Path.cwd().name)
hooks = json.loads(sys.argv[sys.argv.index('--settings') + 1])['hooks']
def post(event):
    cmd = shlex.split(hooks[event][0]['hooks'][0]['command'])
    assert cmd == [str(Path(__file__).parent.parent / 'install/swarm'), 'hook', event]
    payload = {'session_id': f'00000000-0000-4000-8000-{index:012d}', 'cwd': os.getcwd()}
    subprocess.run(cmd, input=json.dumps(payload).encode(), check=True, timeout=10)
tty.setraw(0)
post('PermissionRequest' if index % 3 == 0 else 'UserPromptSubmit')
with open('received', 'xb', buffering=0) as log:
    if index % 3 == 1:
        os.write(1, b'background output\r\n' * 512)
    os.write(1, b'fixture ready\r\n')
    while line := sys.stdin.buffer.readline():
        with open('terminal', 'a') as terminal:
            print(os.getpid(), os.ttyname(0), os.fstat(0).st_rdev, file=terminal)
        log.write(line)
        if line.startswith(b'after-'):
            post('Stop')
        os.write(1, b'ack ' + line.rstrip() + b'\r\n')
"""


def birth(pid):
    stamp = fixtures.generation(pid)
    assert stamp is not None, "fixture process disappeared"
    return stamp[0] * 1_000_000 + stamp[1] if isinstance(stamp, tuple) else int(stamp)


def holder(root, pid, role, image):
    identity = birth(pid)
    pin = json.loads((root / "install/holders" / f"{pid}-{identity}").read_bytes())
    assert (pin["role"], pin["pid"], pin["birth"], pin["slot"]) == (role, pid, identity, image.parent.name)
    # On Darwin the kernel can report the launcher symlink even after its target changed.
    assert Path(fixtures.executable(pid)) in (image, root / "install/swarm")
    return pin


def census(root, rows, ids, shim):
    assert len(ids) == len(set(ids)) == len(rows)
    assert {row["id"] for row in rows if row["status"]["Process"] == "running"} == set(ids)
    result = {}
    processes = set()
    for index, sid in enumerate(ids):
        slot = root / "state/rust-v1" / sid.split("/")[1]
        owner = json.loads((slot / "owner.json").read_bytes())
        worker = owner["worker_pid"]
        processes.update((owner["pid"], worker))
        assert (birth(owner["pid"]), birth(worker)) == (owner["birth"], owner["worker_birth"])
        pin = holder(root, owner["pid"], "shim", shim)["worker"]
        assert pin["id"] == slot.name
        assert pin["token_sha256"] == hashlib.sha256(owner["token"].encode()).hexdigest()
        if "owner_sha256" in pin:
            encoded = json.dumps(owner, separators=(",", ":"), ensure_ascii=False).encode()
            assert pin["owner_sha256"] == hashlib.sha256(encoded).hexdigest()
        observation = json.loads((slot / "observation.json").read_bytes())
        assert observation["conversation_id"] == f"00000000-0000-4000-8000-{index:012d}"
        assert observation["token"] == owner["token"]
        sock = (slot / "p").lstat()
        assert stat.S_ISSOCK(sock.st_mode)
        result[sid] = (worker, fixtures.hash_file(slot / "owner.json"), os.getpgid(worker),
                       sock.st_dev, sock.st_ino, observation["conversation_id"])
    assert len(processes) == 2 * len(rows)
    return result


def exchange(sock, sid, nonce, prior):
    conn, address, snapshot = attach(sock, sid)
    with conn:
        assert prior in screen_text(snapshot), "previous output was lost"
        send_frame(conn, 3, nonce + b"\n")
        output = bytearray()
        while b"ack " + nonce not in output:
            tag, data = read_frame(conn)
            assert tag == 2 and len(output) < fixtures.LIMIT
            output.extend(data)
        control(conn, "detach", **address)
        while True:
            tag, data = read_frame(conn)
            if tag == 1:
                assert json.loads(data)["op"] == "detach"
                break
            assert tag == 2
    return snapshot["cols"], snapshot["rows"]


def check_terminal(work, index, worker):
    assert (work / "received").read_bytes() == f"before-{index}\nafter-{index}\n".encode()
    first, second = (work / "terminal").read_text().splitlines()
    assert first.startswith(f"{worker} ") and first == second


def witness(root, negative):
    env = fixtures.environment(root)
    sock = root / "d.sock"
    install = root / "install"
    binary = install / "swarm"

    def cli(*args, executable=binary, code=0, timeout=240):
        result = subprocess.run([executable, *args], env=env, cwd=root / "work",
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        assert result.returncode == code, (args[0], result.returncode, result.stderr[:512])
        return result.stdout

    def owner():
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(5)
            client.connect(str(sock))
            control(client, "hello", protocol_version=1, capabilities=[])
            reply = read_control(client)
            assert reply["op"] == "hello"
            if sys.platform == "darwin":
                pid = client.getsockopt(0, 2)  # SOL_LOCAL, LOCAL_PEERPID
            else:
                pid, _, _ = struct.unpack("iII", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            holder(root, pid, "daemon", binary.resolve(strict=True))
            return reply["endpoint_id"], reply["build_version"], pid, birth(pid)

    def spawn(index):
        work = root / "work" / str(index)
        work.mkdir(mode=0o700)
        sid = cli("spawn", "--cli", "claude", "--name", f"fixture-{index:02}",
                  "--dir", work, "--prompt", "offline").decode().strip()
        fixtures.wait_for(lambda: b"fixture ready" in cli("peek", sid), "worker readiness", 20)
        return sid

    def snapshot(ids):
        return census(root, json.loads(cli("ls", "--json")), ids, old)

    def refuse():
        reply = json.loads(cli("upgrade", "--activate", "--json", code=2))
        assert reply["outcome"].startswith("deferred") and reply["detail"]
        assert not retired.is_set() and owner() == original
        assert binary.resolve(strict=True) == old and snapshot(ids) == before
        assert not (install / "handoff.json").exists()
        assert not (install / "carry.json").exists()

    receipt = json.loads(cli("upgrade", "install", "--dist", root / "old",
                             "--public-key", root / "key", "--prefix", install,
                             executable=root / "bin/bootstrap", timeout=900))
    assert receipt["outcome"] == "installed"
    old = binary.resolve(strict=True)
    source = json.loads(cli("release-info"))
    assert source["live_adoption"] == 1, "outgoing installation is not a bridge"
    stage = json.loads(cli("upgrade", "--stage", "--dist", root / "new", "--json", timeout=900))
    assert stage["outcome"] == "staged"
    target = install / "releases" / stage["detail"]
    incoming = json.loads((target / "compat.json").read_bytes())
    assert (source["source"] in incoming.get("forward_sources", [])) != negative
    print("Verified and staged", source["version"], "→", incoming["version"], flush=True)
    # A successful handoff must need only the authenticated proof retained at install.
    for name in ("old", "new"):
        (root / name).rename(root / (name + "-offline"))

    daemon = subprocess.Popen([binary, "daemon"], cwd=root / "work", env=env,
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL)
    # Reap the child during activation so its PID cannot linger as a zombie.
    retired = threading.Event()
    threading.Thread(target=lambda: (daemon.wait(), retired.set()), daemon=True).start()
    fixtures.wait_for(lambda: (root / "state/daemon.env").exists() and sock.exists(),
                      "owner readiness", 15)
    original = owner()
    assert original[1] == source["version"] and original[2] == daemon.pid
    ids = [spawn(index) for index in range(WORKERS)]
    before = snapshot(ids)
    sizes = [exchange(sock, sid, f"before-{i}".encode(), "fixture ready")
             for i, sid in enumerate(ids)]
    print(f"Verified {len(ids)} synthetic PTYs and generation pins", flush=True)
    with (install / "admin.lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            held = json.loads(cli("upgrade", "--activate", "--json", code=2))
            assert held["outcome"].startswith("deferred")
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)
    assert not retired.is_set() and snapshot(ids) == before
    conn, address, _ = attach(sock, ids[0])
    with conn:
        refuse()
        control(conn, "detach", **address)
        assert read_control(conn)["op"] == "detach"
    print("Competing administrator and attachment deferrals passed", flush=True)
    started = time.monotonic()
    if negative:
        refuse()
    else:
        reply = json.loads(cli("upgrade", "--activate", "--json"))
        assert reply["outcome"] == "activated" and reply["detail"] == target.name
        assert retired.is_set() and binary.resolve(strict=True) == target / "swarm"
        current = owner()
        assert current[:2] == (original[0], incoming["version"]) and current[2:] != original[2:]
        assert not (install / "handoff.json").exists() and not (install / "carry.json").exists()
        assert (install / "effects" / target.name).is_file()
    elapsed = time.monotonic() - started
    print("Incompatible target deferred" if negative else "New supervisor verified", flush=True)
    assert snapshot(ids) == before
    for i, sid in enumerate(ids):
        assert exchange(sock, sid, f"after-{i}".encode(), f"ack before-{i}") == sizes[i]
        check_terminal(root / "work" / str(i), i, before[sid][0])
    assert snapshot(ids) == before
    if not negative:
        extra = spawn(WORKERS)
        slot = root / "state/rust-v1" / extra.split("/")[1]
        pid = json.loads((slot / "owner.json").read_bytes())["pid"]
        holder(root, pid, "shim", target / "swarm")
        ids.append(extra)
    living = {}
    for sid in ids:
        slot = root / "state/rust-v1" / sid.split("/")[1]
        record = json.loads((slot / "owner.json").read_bytes())
        for pid in (record["pid"], record["worker_pid"]):
            living[pid] = fixtures.generation(pid)
        cli("kill", sid)
    fixtures.wait_for(lambda: not any((install / "inflight").iterdir()) and
                      all(fixtures.generation(pid) != stamp for pid, stamp in living.items()),
                      "shim and provider exit before external cleanup", 30)
    return {"from": source["source"], "to": incoming["source"], "workers": WORKERS,
            "provider": "synthetic-claude", "activated": not negative,
            "unchanged_identities": len(before), "exact_nonces": WORKERS * 2,
            "activation_command_seconds": elapsed, "source_digest": fixtures.hash_file(old),
            "target_digest": fixtures.hash_file(target / "swarm")}


def run(args):
    root = Path(tempfile.mkdtemp(prefix="la-", dir=Path(tempfile.gettempdir()).resolve()))
    child = driver = None
    previous = {}
    try:
        for name in ("bin", "home", "tmp", "state", "runtime", "work", "bin/parity"):
            (root / name).mkdir(mode=0o700)
        for source, dest in [(args.old_dist, "old"), (args.new_dist, "new")]:
            folder = root / dest
            folder.mkdir(mode=0o700)
            names = ["checksums.txt", "checksums.txt.sig", "release-signers.json",
                     "rust-native-preview.json", "swarm-rust-install.py", "swarm-rust-install.md"]
            suffix = "darwin_all" if sys.platform == "darwin" else (
                "linux_arm64" if os.uname().machine == "aarch64" else "linux_amd64")
            names.extend(path.name for path in source.glob(f"swarm-rust_*_{suffix}.tar.gz"))
            for name in names:
                path = source / name
                if path.is_file() and not path.is_symlink():
                    shutil.copyfile(path, folder / name)
        shutil.copyfile(args.public_key, root / "key")
        for name in ("rust_live_adoption.py", "parity_ipc.py", "parity_runtime.py", "parity/swarm-parity"):
            shutil.copyfile(Path(__file__).parent / name, root / "bin" / name)
        shutil.copyfile(args.bootstrap, root / "bin/bootstrap")
        (root / "bin/bootstrap").chmod(0o700)
        (root / "bin/claude").write_text(CLAUDE)
        (root / "bin/claude").chmod(0o700)
        fixtures.table()
        command = [*fixtures.guard(root), sys.executable, "-B", root / "bin/rust_live_adoption.py",
                   "_inside", str(int(args.expect_incompatible))]
        child = subprocess.Popen(command, cwd=root / "work", env=fixtures.environment(root),
                                 start_new_session=True)
        driver = (child.pid, fixtures.generation(child.pid))
        deadline = time.monotonic() + 2400
        while child.poll() is None:
            fixtures.owned(root, driver, previous)
            if time.monotonic() >= deadline:
                raise TimeoutError("adoption witness exceeded its outer deadline")
            time.sleep(0.25)
        assert child.returncode == 0, "adoption witness failed"
        receipt = json.loads((root / "receipt.json").read_bytes())
    finally:
        cleanup = fixtures.reap(root, driver, previous)
        if cleanup["remaining"]:
            raise RuntimeError(f"fixture cleanup needs attention at {root}")
        if child is not None:
            child.wait(timeout=5)
        shutil.rmtree(root)
    fixtures.write_json(args.evidence, {**receipt, "cleanup": cleanup}, replace=False)
    print(f"Adoption trial passed. Receipt {args.evidence}")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("enable Python assertions for qualification")
    if sys.argv[1:2] == ["_inside"]:
        root = Path(__file__).resolve().parent.parent
        assert Path.cwd() == root / "work" and os.environ["HOME"] == str(root / "home")
        try:
            receipt = witness(root, bool(int(sys.argv[2])))
        except Exception:
            journal = root / "install/handoff.json"
            if journal.exists():
                route = root / "install/current/record.json"
                print("Failure", json.loads(journal.read_bytes())["phase"],
                      json.loads(route.read_bytes())["active"], flush=True)
            raise
        fixtures.write_json(root / "receipt.json", receipt, replace=False)
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        for name in ("bootstrap", "old-dist", "new-dist", "public-key", "evidence"):
            parser.add_argument("--" + name, required=True, type=Path)
        parser.add_argument("--expect-incompatible", action="store_true")
        run(parser.parse_args())
