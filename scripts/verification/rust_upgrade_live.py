#!/usr/bin/env python3
"""Two-generation isolated witness for compatible live-switch activation.

Builds signed local release distributions (using delegated Ed25519 signing) from
stamped Rust Swarm binaries:
  - OLD_SWARM (outgoing bridge, e.g. 1.0.20)
  - NEW_SWARM (incoming qualified target, e.g. 1.0.21, authorizing OLD_SWARM's source)
  - optional THIRD_SWARM (e.g. 1.0.22, authorizing NEW_SWARM's source, for second-hop check)

Verifies end-to-end in a private scratch directory with synthetic Claude PTY sessions:
  1. `swarm upgrade install` creates `admission.lock`, `pins/`, and `proofs/<old>/`.
  2. Launching live PTY sessions publishes verified `shim` pins and `daemon` pin.
  3. Staging `NEW_SWARM` persists `proofs/<new>/`; deleting `dist_new` proves offline verification.
  4. Negative deferral trials (all exit 2, zero session stops, daemon PID & route unchanged):
     - open `attach` client (input stays uninterrupted during deferral)
     - live `admission.lock` holder (connector/schedule/pilot blocker)
     - `--rollback` while writers live (cold custody only)
  5. Tampered on-disk slot member fails offline proof BEFORE target execution, leaving route intact.
  6. Positive live-switch activation (`swarm upgrade --activate --json`) switches `OLD -> NEW`:
     - daemon upgrades to NEW_SWARM
     - every live session keeps its EXACT session ID, shim PID, shim birth, worker PID, and PTY
     - post-switch `swarm send` / `swarm peek` reaches the adopted old-slot shim
     - running old-slot Claude worker fires its hook through the stable launcher (`<install>/swarm`),
       which now resolves to NEW_SWARM and succeeds
     - launching a new session under NEW_SWARM pins it to `new_slot`
  7. Second-hop check (when THIRD_SWARM is supplied): while an `old_slot` shim is still alive,
     activating `NEW -> THIRD` defers with exit 2 (no transitive trust).
  8. Interrupted `committed` live-switch recovery: killing daemon after route commit, verifying
     ordinary CLI defers and `doctor` warns, then re-running `swarm upgrade --activate` recovers
     idempotently and re-adopts all live shims with their exact PIDs unchanged.

Usage:
    python3 scripts/verification/rust_upgrade_live.py OLD_SWARM NEW_SWARM [THIRD_SWARM]
"""
import base64
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True

RELEASE_PY = Path(__file__).resolve().parents[1] / "release-rust.py"
spec = importlib.util.spec_from_file_location("release_rust", RELEASE_PY)
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)

FAKE_CLAUDE = r"""#!/usr/bin/env python3
import json, os, subprocess, sys

args = sys.argv[1:]
if "--version" in args:
    print("2.1.340 (Claude Code)")
    sys.exit(0)

stop_hook = None
for idx, arg in enumerate(args):
    if arg == "--settings" and idx + 1 < len(args):
        try:
            hooks = json.loads(args[idx + 1]).get("hooks", {})
            stop_hook = hooks.get("Stop", [{}])[0]["hooks"][0]["command"]
        except Exception:
            pass

sys.stdout.write("LIVE_READY_MARKER\n")
sys.stdout.flush()

for line in sys.stdin:
    text = line.strip()
    if text == "TRIGGER_HOOK" and stop_hook:
        res = subprocess.run(
            ["/bin/sh", "-c", stop_hook],
            input=b'{"session_id":"synth-conv-1"}\n',
            capture_output=True,
        )
        sys.stdout.write(f"HOOK_RC:{res.returncode}\n")
        sys.stdout.flush()
    elif text == "EXIT_CLEAN":
        sys.stdout.write("BYE\n")
        sys.stdout.flush()
        sys.exit(0)
    elif text:
        sys.stdout.write(f"ECHO:{text}\n")
        sys.stdout.flush()
"""


def host_group_and_platform():
    plat = release.host_platform()
    for group, plats in release.GROUPS.items():
        if plat in plats:
            return group, plat
    raise RuntimeError(f"unsupported platform {plat}")


def synthetic_media_pins():
    _, plat = host_group_and_platform()
    native = release.NODE_ARCHIVES[plat][0] + ("-gnu" if plat.startswith("linux-") else "")
    media_members = {
        name: f"synthetic-{name}".encode()
        for name in (*release.MEDIA, "node", "NODE-LICENSE", f"node_modules/@snazzah/davey-{native}/package.json")
    }
    pins = {p: {} for p in release.TARGETS}
    pins[plat] = {name: release.digest(data) for name, data in media_members.items()}
    return plat, media_members, release.json_bytes(pins)


def make_signed_dist(dist: Path, binary: Path, root_priv: Path, delegate_priv: Path | None = None,
                     auth_file: Path | None = None):
    dist.mkdir(parents=True, mode=0o700)
    card_bytes = subprocess.check_output([str(binary), "release-info"], env={})
    card = json.loads(card_bytes)
    group, _ = host_group_and_platform()
    plat, media_members, pins_bytes = synthetic_media_pins()
    if card.get("media_pins_sha256") != release.digest(pins_bytes):
        raise RuntimeError(
            "binary media_pins_sha256 does not match synthetic_media_pins(); "
            "build test binaries with SWARM_BUILD_MEDIA_PINS pointing to synthetic media-pins.json"
        )
    files = {f"media/{plat}/{name}": data for name, data in media_members.items()}
    files.update({
        "swarm": binary.read_bytes(),
        "LICENSE": b"synthetic license\n",
        "media-pins.json": pins_bytes,
        "compat.json": card_bytes,
        "notices/cargo.json": b"{}\n",
        "notices/toolchain/COPYRIGHT-library.html": b"synthetic\n",
        "notices/davey/LICENSE": b"synthetic\n",
        "notices/davey/Cargo.lock": b"synthetic\n",
        "notices/davey/source.json": b"{}\n",
    })
    files["files.json"] = release.json_bytes({name: release.digest(data) for name, data in files.items()})
    archive_name = f"swarm-rust_{card['version']}_{group}.tar.gz"
    release.archive(dist / archive_name, files)
    artifacts = [archive_name]
    for g in release.GROUPS:
        if g != group:
            other = f"swarm-rust_{card['version']}_{g}.tar.gz"
            (dist / other).write_bytes(b"other-arch-placeholder")
            artifacts.append(other)
    for name in ("swarm-rust-install.py", "swarm-rust-install.md"):
        (dist / name).write_bytes(b"# synthetic installer\n")
        artifacts.append(name)
    channel = {key: card[key] for key in ("channel", "version", "source")}
    (dist / release.NATIVE_CHANNEL).write_bytes(release.json_bytes(channel))
    artifacts.append(release.NATIVE_CHANNEL)
    checksums = "".join(f"{release.file_hash(dist / name)}  {name}\n" for name in sorted(artifacts)).encode()
    (dist / "checksums.txt").write_bytes(checksums)
    signer = delegate_priv or root_priv
    sig = release.sign_ed25519(signer, checksums)
    (dist / "checksums.txt.sig").write_bytes(base64.b64encode(sig) + b"\n")
    if auth_file is not None:
        shutil.copyfile(auth_file, dist / release.RELEASE_SIGNERS)
    return card, f"{card['version']}-{card['source']}"


def send_frame(peer, tag, payload):
    peer.sendall(struct.pack(">I", len(payload) + 1) + bytes([tag]) + payload)


def recv_frame(peer):
    def exact(n):
        buf = b""
        while len(buf) < n:
            chunk = peer.recv(n - len(buf))
            if not chunk:
                raise EOFError("daemon closed connection")
            buf += chunk
        return buf

    body = exact(struct.unpack(">I", exact(4))[0])
    return body[0], body[1:]


def dial_hello(sock: str, caps=None):
    peer = socket.socket(socket.AF_UNIX)
    peer.settimeout(15)
    peer.connect(sock)
    send_frame(peer, 1, json.dumps(dict(op="hello", endpoint_id="", protocol_version=1, capabilities=caps or [])).encode())
    tag, payload = recv_frame(peer)
    assert tag == 1
    return peer, json.loads(payload)


def rpc(sock: str, op: str, caps=None, **fields):
    peer, hello = dial_hello(sock, caps)
    try:
        send_frame(peer, 1, json.dumps(dict(op=op, endpoint_id=hello["endpoint_id"], **fields)).encode())
        while True:
            tag, payload = recv_frame(peer)
            if tag == 1:
                reply = json.loads(payload)
                if reply["op"] in (op, "ok", "error"):
                    return hello, reply
    finally:
        peer.close()


def wait_for(predicate, label, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = predicate()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {label}")


def owner_record(state: Path, full_id: str):
    local = full_id.split("/")[1]
    return json.loads((state / "rust-v1" / local / "owner.json").read_text())


def peer_pid_of(sock: str):
    peer = socket.socket(socket.AF_UNIX)
    try:
        peer.connect(sock)
        creds = peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        pid, _, _ = struct.unpack("3i", creds)
        return pid
    finally:
        peer.close()


def main():
    if len(sys.argv) not in (3, 4):
        raise SystemExit(f"usage: {sys.argv[0]} OLD_SWARM NEW_SWARM [THIRD_SWARM]")
    old_bin = Path(sys.argv[1]).resolve()
    new_bin = Path(sys.argv[2]).resolve()
    third_bin = Path(sys.argv[3]).resolve() if len(sys.argv) == 4 else None

    root = Path(tempfile.mkdtemp(prefix="ul-", dir=Path("/tmp").resolve()))
    env = None
    launcher = None
    try:
        keys = root / "keys"
        keys.mkdir(mode=0o700)
        root_priv, root_pub = keys / "root.pem", keys / "root.pub.pem"
        del_priv, del_pub = keys / "del.pem", keys / "del.pub.pem"
        release.openssl("genpkey", "-algorithm", "Ed25519", "-out", root_priv)
        release.openssl("pkey", "-in", root_priv, "-pubout", "-out", root_pub)
        release.openssl("genpkey", "-algorithm", "Ed25519", "-out", del_priv)
        release.openssl("pkey", "-in", del_priv, "-pubout", "-out", del_pub)
        auth_file = keys / release.RELEASE_SIGNERS
        subprocess.run(
            [sys.executable, str(RELEASE_PY), "authorize-signers",
             "--private-key", str(root_priv), "--public-key", str(del_pub),
             "--expires", "2099-01-01", "--output", str(auth_file)],
            check=True,
        )

        dist_old = root / "dist-old"
        dist_new = root / "dist-new"
        old_card, old_slot = make_signed_dist(dist_old, old_bin, root_priv)
        new_card, new_slot = make_signed_dist(dist_new, new_bin, root_priv, del_priv, auth_file)
        assert old_card["source"] in new_card.get("forward_adoption_sources", []), (
            "NEW_SWARM must list OLD_SWARM source in forward_adoption_sources"
        )

        install = root / "install"
        state = root / "state"
        home = root / "home"
        work = root / "work"
        tools = root / "bin"
        for d in (state, home, home / ".claude", work, tools):
            d.mkdir(mode=0o700)
        claude_path = tools / "claude"
        claude_path.write_text(FAKE_CLAUDE)
        claude_path.chmod(0o700)
        (home / ".claude.json").write_text(json.dumps({
            "hasCompletedOnboarding": True,
            "projects": {str(work): {"hasTrustDialogAccepted": True}},
        }))
        (home / ".claude" / "settings.json").write_text(json.dumps({"env": {}}))

        sock = str(root / "d.sock")
        env = {
            "PATH": f"{tools}:/usr/bin:/bin",
            "HOME": str(home),
            "TMPDIR": str(root),
            "TERM": "xterm-256color",
            "LANG": "en_US.UTF-8",
            "ANTHROPIC_API_KEY": "synthetic-live-switch-key",
            "SWARM_DAEMON_STATE": str(state),
            "SWARM_DAEMON_SOCK": sock,
            "SWARM_DAEMON_LOCK": str(state / "daemon.lock"),
            "SWARM_DAEMON_LOG": str(state / "daemon.log"),
        }

        def cli(*args, check=True):
            res = subprocess.run([str(launcher), *args], env=env, cwd=work, capture_output=True, text=True, timeout=30)
            if check:
                assert res.returncode == 0, (args, res.returncode, res.stdout, res.stderr)
            return res

        # 1. Bootstrap managed installation on OLD_SWARM.
        subprocess.run(
            [str(old_bin), "upgrade", "install", "--dist", str(dist_old),
             "--public-key", str(root_pub), "--prefix", str(install)],
            env=env, check=True,
        )
        shutil.rmtree(dist_old)
        launcher = install / "swarm"
        assert (install / "admission.lock").is_file()
        assert (install / "pins").is_dir()
        assert (install / "proofs" / old_slot / "checksums.txt").is_file()

        subprocess.Popen(
            [str(launcher), "daemon"], env=env, cwd=work,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
        )
        wait_for(lambda: Path(sock).exists(), "old daemon socket")
        hello_before, _ = rpc(sock, "list")
        assert hello_before["build_version"] == old_card["version"], hello_before
        old_daemon_pid = peer_pid_of(sock)

        # 2. Launch two real live Claude PTY sessions on OLD_SWARM.
        session_env = [f"{k}={v}" for k, v in env.items()]
        ids = {}
        for name in ("alpha", "beta"):
            _, launched = rpc(sock, "launch", launch=dict(
                agent="claude", name=name, cwd=str(work), env=session_env, cols=100, rows=30, options={},
            ))
            assert launched["op"] == "launch", launched
            sid = launched["session"]["id"]
            ids[name] = sid
            wait_for(lambda s=sid: "LIVE_READY_MARKER" in cli("peek", s).stdout, f"{name} ready")

        # Verify daemon + 2 shim pins exist in `swarm upgrade status` (read-only).
        st = json.loads(cli("upgrade", "status").stdout)
        pin_roles = sorted(p["role"] for p in st["pins"])
        assert pin_roles == ["daemon", "shim", "shim"], st["pins"]
        before_owners = {name: owner_record(state, sid) for name, sid in ids.items()}

        # 3. Stage NEW_SWARM (delegated-signed!) and DELETE dist_new to prove offline proof!
        staged = json.loads(cli("upgrade", "--stage", "--dist", str(dist_new), "--json").stdout)
        assert staged["outcome"] == "staged", staged
        assert (install / "proofs" / new_slot / release.RELEASE_SIGNERS).is_file()
        shutil.rmtree(dist_new)

        # 4a. Negative trial: open attachment blocks activation (exit 2) while input works!
        attach_peer, attach_hello = dial_hello(sock, ["attach"])
        try:
            send_frame(attach_peer, 1, json.dumps(dict(
                op="attach", endpoint_id=attach_hello["endpoint_id"], session_id=ids["alpha"],
            )).encode())
            tag, payload = recv_frame(attach_peer)
            assert tag == 1
            lease = json.loads(payload)
            assert lease["op"] == "lease", lease
            # Drain snapshot frames.
            remaining = lease["snapshot_len"]
            while remaining > 0:
                t, data = recv_frame(attach_peer)
                assert t == 4
                remaining -= len(data)
            blocked = cli("upgrade", "--activate", "--json", check=False)
            assert blocked.returncode == 2, (blocked.returncode, blocked.stdout, blocked.stderr)
            body = json.loads(blocked.stdout)
            assert body["outcome"] == "deferred-live-switch" and "attached client" in body["detail"], body
            # Input stays uninterrupted over the open attachment!
            send_frame(attach_peer, 3, b"ATTACH_STILL_ALIVE\n")
            wait_for(lambda: "ECHO:ATTACH_STILL_ALIVE" in cli("peek", ids["alpha"]).stdout, "attach input")
            send_frame(attach_peer, 1, json.dumps(dict(
                op="detach", endpoint_id=attach_hello["endpoint_id"],
                session_id=ids["alpha"], generation=lease["generation"],
            )).encode())
        finally:
            attach_peer.close()
        wait_for(lambda: True, "detach")
        time.sleep(0.2)

        # 4b. Negative trial: admission.lock SH blocker (connector/schedule/pilot) -> exit 2!
        with open(install / "admission.lock", "rb") as blocker:
            fcntl.flock(blocker.fileno(), fcntl.LOCK_SH | fcntl.LOCK_NB)
            blocked = cli("upgrade", "--activate", "--json", check=False)
            assert blocked.returncode == 2, (blocked.returncode, blocked.stdout, blocked.stderr)
            assert json.loads(blocked.stdout)["outcome"] == "deferred-live-switch"

        # 4c. Negative trial: --rollback refuses while writers are live (exit 2).
        rb = cli("upgrade", "--rollback", "--json", check=False)
        assert rb.returncode == 2, (rb.returncode, rb.stdout, rb.stderr)

        # 4d. Negative trial: tampered on-disk slot member fails offline proof BEFORE execution!
        lic = install / "releases" / new_slot / "LICENSE"
        orig_lic = lic.read_bytes()
        lic.write_bytes(b"TAMPERED\n")
        try:
            tampered = cli("upgrade", "--activate", "--json", check=False)
            assert tampered.returncode == 1, (tampered.returncode, tampered.stdout, tampered.stderr)
            assert "signed proof" in tampered.stderr, tampered.stderr
            assert json.loads(cli("upgrade", "status").stdout)["active"] == old_slot
        finally:
            lic.write_bytes(orig_lic)
            lic.chmod(0o644)

        # Confirm daemon & shims were NEVER disturbed by any negative trial.
        assert peer_pid_of(sock) == old_daemon_pid

        # 5. Positive trial: compatible live-switch activation OLD -> NEW (zero session stops!).
        activated = cli("upgrade", "--activate", "--json")
        assert json.loads(activated.stdout)["outcome"] == "activated", activated.stdout
        assert cli("version").stdout.split()[1] == new_card["version"]
        hello_after, _ = rpc(sock, "list")
        assert hello_after["build_version"] == new_card["version"], hello_after
        new_daemon_pid = peer_pid_of(sock)
        assert new_daemon_pid != old_daemon_pid

        # Verify BOTH live sessions kept exact same ID, shim PID, birth, and worker PID!
        after_owners = {name: owner_record(state, sid) for name, sid in ids.items()}
        for name in ("alpha", "beta"):
            assert after_owners[name]["pid"] == before_owners[name]["pid"], (name, before_owners, after_owners)
            assert after_owners[name]["birth"] == before_owners[name]["birth"]
            assert after_owners[name]["worker_pid"] == before_owners[name]["worker_pid"]

        # Post-switch input & hook through stable launcher on adopted old-slot shim!
        cli("send", ids["alpha"], "--text", "POST_SWITCH_NONCE")
        wait_for(lambda: "ECHO:POST_SWITCH_NONCE" in cli("peek", ids["alpha"]).stdout, "post-switch PTY input")
        cli("send", ids["alpha"], "--text", "TRIGGER_HOOK")
        wait_for(lambda: "HOOK_RC:0" in cli("peek", ids["alpha"]).stdout, "post-switch stable launcher hook")

        # New session launched under NEW_SWARM gets pinned to new_slot.
        _, gamma = rpc(sock, "launch", launch=dict(
            agent="claude", name="gamma", cwd=str(work), env=session_env, cols=100, rows=30, options={},
        ))
        gamma_id = gamma["session"]["id"]
        wait_for(lambda: "LIVE_READY_MARKER" in cli("peek", gamma_id).stdout, "gamma ready")
        st_after = json.loads(cli("upgrade", "status").stdout)
        gamma_pin = [p for p in st_after["pins"] if p.get("session_id") == gamma_id.split("/")[1]]
        assert len(gamma_pin) == 1 and gamma_pin[0]["slot"] == new_slot, st_after["pins"]

        # 6. Second-hop check (no transitive trust while old_slot shims are still alive!).
        if third_bin is not None:
            dist_third = root / "dist-third"
            _, third_slot = make_signed_dist(dist_third, third_bin, root_priv)
            st3 = json.loads(cli("upgrade", "--stage", "--dist", str(dist_third), "--json").stdout)
            assert st3["outcome"] == "staged", st3
            shutil.rmtree(dist_third)
            hop2 = cli("upgrade", "--activate", "--json", check=False)
            assert hop2.returncode == 2, (hop2.returncode, hop2.stdout, hop2.stderr)
            body2 = json.loads(hop2.stdout)
            assert body2["outcome"] == "deferred-live-switch" and "previous generation" in body2["detail"], body2
            assert json.loads(cli("upgrade", "status").stdout)["active"] == new_slot

        # 7. Crash recovery at `committed` phase (route on new_slot, daemon killed, shims alive!).
        os.kill(new_daemon_pid, signal.SIGKILL)
        wait_for(lambda: not Path(f"/proc/{new_daemon_pid}").exists() or "Z" in Path(f"/proc/{new_daemon_pid}/stat").read_text().rsplit(") ", 1)[1][:2], "killed daemon")
        journal_path = install / "live-switch.json"
        journal = json.loads(journal_path.read_text())
        journal["phase"] = "committed"
        journal["finished_at"] = ""
        journal_path.write_text(json.dumps(journal))
        # Ordinary CLI defers while interrupted live switch is pending!
        blocked_ls = cli("ls", check=False)
        assert blocked_ls.returncode != 0 and "interrupted live switch" in blocked_ls.stderr, blocked_ls.stderr
        # Doctor stays read-only and reports recovery guidance!
        doc = json.loads(cli("doctor", "--json").stdout)
        auto = [f for f in doc if f["check"] == "auto-update"][0]
        assert auto["status"] == "warn" and "committed" in auto["detail"], auto
        # Re-running `swarm upgrade --activate` finishes target recovery idempotently!
        recovered = cli("upgrade", "--activate", "--json")
        assert json.loads(recovered.stdout)["outcome"] == "activated", recovered.stdout
        recovered_owners = {name: owner_record(state, sid) for name, sid in ids.items()}
        for name in ("alpha", "beta"):
            assert recovered_owners[name]["pid"] == before_owners[name]["pid"]
            assert recovered_owners[name]["birth"] == before_owners[name]["birth"]

        print(f"PASS: live-switched {old_slot} -> {new_slot} with 2 adopted PTY shims, hooks, blockers, and crash recovery")
    finally:
        # Cleanly kill test sessions and daemon so zero fixture processes remain.
        if launcher is not None and env is not None:
            try:
                rows = json.loads(subprocess.check_output([str(launcher), "ls", "--json"], env=env, timeout=5))
                for row in rows:
                    if row["status"]["Process"] == "running":
                        subprocess.run([str(launcher), "kill", row["id"]], env=env, timeout=5)
            except Exception:
                pass
            try:
                os.kill(peer_pid_of(env["SWARM_DAEMON_SOCK"]), signal.SIGTERM)
            except Exception:
                pass
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
