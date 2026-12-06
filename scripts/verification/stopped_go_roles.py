#!/usr/bin/env python3
"""Exercise retained Go Codex roles through the public inspector and owner socket."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile

from stopped_go_state import daemon, fixture_env, listed, owner, private


def record(root, sid, kind, parent):
    path = root / sid
    path.mkdir(mode=0o700)
    moment = "2026-11-03T19:00:00Z"
    identity = {"path": "/fixture/codex", "version": "0.167.0", "fingerprint": "1" * 64}
    meta = {"schema_version": 1, "id": sid, "name": kind, "tag": "", "agent_type": "codex",
            "cwd": "/fixture", "created_at": moment, "last_activity": moment, "shim_wire_version": 2,
            "status": {"Process": "exited", "Turn": "idle", "Interaction": "none"}, "exit_code": 0,
            "shim_pid": 2147483646, "shim_start_time": 1234, "cli_identity": identity}
    if kind == "manager":
        meta.update(role="manager", manager_native_cli=True, manager_conversation_id="discussion",
                    manager_replay_id="f" * 32)
    elif kind == "resumed":
        meta["resumed_from"] = parent
    else:
        meta.update(spawned_from=parent, spawn_intent=kind)
    if kind == "delegate":
        meta.update(agent_cwd="/fixture/worktree", launch_options={"worktree": "true"})
    cwd = meta.get("agent_cwd", meta["cwd"])
    address = "unix://" + str(path / "codex.sock")
    launch = {"session_id": sid, "session_dir": str(path), "cwd": cwd, "backend_cwd": cwd,
              "socket_path": str(path / "shim.sock"), "backend_socket_path": str(path / "codex.sock"),
              "native_provider": "codex", "cli_identity": identity, "argv": [identity["path"], "old prompt"],
              "backend_program": identity["path"], "backend_args": ["app-server", "--listen", address],
              "backend_agent_args": ["--remote", address]}
    native = {"schema_version": 3, "generation": "1" * 32, "shim_pid": meta["shim_pid"],
              "shim_start_time": meta["shim_start_time"], "backend_pid": 2147483645, "backend_start_time": 222,
              "pid": 2147483644, "pgid": 2147483644, "start_time": 333, "provider": "codex",
              "runtime": {"provider": "", "epoch": 0, "identity": "", "home": ""}}
    files = {"meta.json": meta, "shim-launch.json": launch, "native-process.json": native,
             "native-writers-stopped.json": {"schema_version": 3, "native": native, "writers_stopped": True},
             "exit.json": {"finished_at": moment, "exit_code": 0, "backend_exit": 0}}
    for name, value in files.items():
        private(path / name, value)
    return path, files


def exercise(binary, base):
    root = base / "state"
    root.mkdir(mode=0o700)
    (base / "home").mkdir(mode=0o700)
    (root / "daemon.lock").touch(mode=0o600)
    env = fixture_env(base, root, base, compat=True)
    kinds = ["manager", "delegate", "handoff", "resumed"]
    sessions = [record(root, f"session-{kind}", kind, "session-manager") for kind in kinds]

    def inspect():
        return subprocess.run([binary, "daemon", "inspect-stopped-go"], env=env, capture_output=True,
                              text=True, timeout=10)

    baseline = {f: (f.read_bytes(), f.stat().st_ino) for path, _ in sessions for f in path.iterdir()}
    inspection = inspect()
    assert inspection.returncode == 0, inspection.stderr
    reports = json.loads(inspection.stdout)["sessions"]
    assert sorted(row["retained_go_kind"] for row in reports) == sorted(kinds)
    assert all(row["resume"] == "requires_original_go_owner" for row in reports)
    path, files = sessions[0]
    for filename, change, reason in [
        ("meta.json", {"status":{"Process":"running"}}, "stopped session"),
        ("meta.json", {"status":{"Process":"lost"}}, "stopped session"),
        ("meta.json", {"account_binding":{"provider":"codex"}}, "custody"),
        ("shim-launch.json", {"backend_socket_path":"/foreign"}, "backend identity"),
        ("native-writers-stopped.json", {"writers_stopped":False}, "stop proof"),
        ("exit.json", {"exit_code":9}, "exit evidence"),
    ]:
        target = path / filename
        private(target, files[filename] | change)
        failed = inspect()
        assert failed.returncode == 1 and reason in failed.stderr, failed
        private(target, files[filename])
    assert inspect().returncode == 0

    with daemon(binary, env, base / "owner.log"):
        rows = listed(env)
        assert len(rows) == len(kinds)
        for row in rows:
            assert row["retained_go_kind"] == row["name"] and row["status"]["Process"] == "exited"
            for req in [{"op": "rename", "session_id": row["id"], "name": "changed"},
                        {"op": "launch", "launch": {"agent":"codex", "cwd":"/fixture",
                                                    "options":{"resume_from":row["id"]}}}]:
                reply = owner(env, req)
                assert "read-only" in reply.get("error", ""), reply
    assert all((f.read_bytes(), f.stat().st_ino) == saved for f, saved in baseline.items())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sw-role-", dir="/tmp") as temporary:
        exercise(str(Path(sys.argv[1]).resolve()), Path(temporary).resolve())
    print("PASS retained manager, delegate, handoff and resumed sessions, read-only owner, custody refusals")
