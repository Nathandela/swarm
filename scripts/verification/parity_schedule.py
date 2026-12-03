#!/usr/bin/env python3
"""Exercise an isolated native scheduler via rendered timer and fixture App Server."""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import plistlib
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from parity_runtime import attach, control, fixtures, read_control

LAUNCHCTL = """#!/bin/sh
state="$HOME/active-timer"
case "$1" in
  print)
    if [ -f "$state" ]; then
      printf 'path = %s\n' "$(cat "$state")"
    else
      printf 'Could not find service "com.swarm.schedule" in domain\n'
      exit 1
    fi ;;
  bootstrap) printf '%s' "$3" > "$state" ;;
  bootout) rm -f "$state" ;;
  *) exit 99 ;;
esac
"""

SYSTEMCTL = """#!/bin/sh
[ "$1" = "--user" ] || exit 99
state="$HOME/active-timer"
enable="$HOME/enabled-timer"
dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
case "$2" in
  show)
    path="$dir/$4"
    if [ ! -f "$path" ]; then
      printf 'LoadState=not-found\nActiveState=inactive\nFragmentPath=\nDropInPaths=\n'
      exit 4
    fi
    activity=inactive
    enabled=disabled
    [ -f "$state" ] && activity=active
    [ -f "$enable" ] && enabled=enabled
    printf 'LoadState=loaded\nActiveState=%s\nUnitFileState=%s\nFragmentPath=%s\nDropInPaths=\n' "$activity" "$enabled" "$path" ;;
  daemon-reload) : ;;
  enable) touch "$enable" ;;
  disable) rm -f "$enable" ;;
  start) touch "$state" ;;
  stop) rm -f "$state" ;;
  *) exit 99 ;;
esac
"""


PROBE_TIMEOUT = """#!/bin/sh
root="$HOME/.."
if [ "$1" = "--version" ] && [ -f "$root/effects/probe-fault" ]; then
    mode=$(cat "$root/effects/probe-fault")
    printf '%s\n' "$mode" >> "$root/effects/probe-attempts"
    case "$mode" in
      once) printf 'recover\n' > "$root/effects/probe-fault"; kill -STOP "$$" ;;
      recover) rm "$root/effects/probe-fault" ;;
      always) kill -STOP "$$" ;;
      *) exit 98 ;;
    esac
fi
exec "$root/bin/codex-fixture" "$@"
"""


def render_invocation(root):
    if sys.platform == "darwin":
        path = root / "home/Library/LaunchAgents/com.swarm.schedule.plist"
        data = plistlib.loads(path.read_bytes())
        assert len(data["StartCalendarInterval"]) == 60
        return data["ProgramArguments"], data["EnvironmentVariables"]

    directory = root / "home/.config/systemd/user"
    service = (directory / "swarm-schedule.service").read_text()
    timer = (directory / "swarm-schedule.timer").read_text()
    assert "OnCalendar=*-*-* *:*:00" in timer and "Persistent=true" in timer
    args = next(line.removeprefix("ExecStart=:") for line in service.splitlines() if line.startswith("ExecStart=:"))
    env = [shlex.split(line.removeprefix("Environment="))[0] for line in service.splitlines() if line.startswith("Environment=")]
    return shlex.split(args), dict(item.split("=", 1) for item in env)


def call_fixture(app, path, method="GET"):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(3)
        conn.connect(str(app))
        conn.sendall(f"{method} {path} HTTP/1.0\r\nHost: fixture\r\n\r\n".encode())
        with conn.makefile("rb") as reply:
            header, body = reply.read().split(b"\r\n\r\n", 1)
    assert b"200 OK" in header, header
    return body


def owner_request(path, session, op, **fields):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(4)
        conn.connect(str(path))
        control(conn, "hello", endpoint_id="", protocol_version=1, capabilities=[])
        hello = read_control(conn)
        assert hello["op"] == "hello", hello
        control(conn, op, endpoint_id=hello["endpoint_id"], session_id=session, **fields)
        return read_control(conn)


def verify(candidate, provider, probe_timeout=False, reap_recovery=False):
    root = Path(tempfile.mkdtemp(prefix="sr-", dir=Path("/tmp").resolve()))
    daemon = None
    previous = {}
    try:
        for name in ("bin", "home", "runtime", "tmp", "work", "state", "effects"):
            (root / name).mkdir(mode=0o700)
        for source, name in ((candidate, "swarm"), (provider, "codex")):
            dest = root / "bin" / name
            shutil.copyfile(source, dest)
            dest.chmod(0o700)
        fault = root / "effects/probe-fault"
        attempts = root / "effects/probe-attempts"
        if probe_timeout:
            wrapper = root / "bin/codex"
            wrapper.rename(wrapper.with_name("codex-fixture"))
            wrapper.write_text(PROBE_TIMEOUT)
            wrapper.chmod(0o700)
        fake = root / "bin" / ("launchctl" if sys.platform == "darwin" else "systemctl")
        fake.write_text(LAUNCHCTL if sys.platform == "darwin" else SYSTEMCTL)
        fake.chmod(0o700)

        if sys.platform.startswith("linux") and os.environ.get("SWARM_NATIVE_FIXTURE_OS_ISOLATED") == "1":
            import native_fixture_sandbox

            # A single namespace lets the shim survive killing only the supervisor.
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                native_fixture_sandbox.check_guards(root, [listener.getsockname()[1]])
            guard = []
        else:
            guard = fixtures.guard(root)
        env = fixtures.environment(root)
        executable = root / "bin/swarm"
        owner = Path(env["SWARM_DAEMON_SOCK"])
        env.pop("XDG_CONFIG_HOME", None)

        def invoke(*args, expected=0, stdin=None, effective=None):
            command = [*guard, executable, *args]
            result = subprocess.run(command, cwd=root / "work", env=effective or env,
                                    input=stdin, capture_output=True, text=True, timeout=15)
            assert result.returncode == expected, (args, result.returncode, result.stdout, result.stderr)
            return result.stdout

        def schedule(*args, **kwargs):
            return invoke("schedule", *args, **kwargs)

        def rows():
            return json.loads(invoke("ls", "--json"))

        def history():
            return json.loads(schedule("history", job["id"])) or []

        with (root / "interactive.stderr").open("w") as log:
            daemon = subprocess.Popen([*guard, executable, "daemon"], env=env,
                                      cwd=root / "work", stderr=log)
            fixtures.wait_for(lambda: Path(env["SWARM_DAEMON_SOCK"]).exists(), "fixture owner socket")
            fixtures.wait_for(lambda: (root / "state/daemon.env").exists(), "saved native environment")
            prompt = "--scheduled fixture\nExact 東京\n" + "x" * 8192
            job = json.loads(schedule(
                "create", "--name", "Cold schedule", "--dir", str(root / "work"),
                "--agents", "codex", "--authority", "workspace-write", "--workspace", "directory",
                "--cron", "0 0 31 12 *" if probe_timeout or reap_recovery else "* * * * *", "--timezone", "UTC", "--catch-up", "2m", "--prompt-file", "-",
                stdin=prompt,
            ))
            if probe_timeout:
                fault.write_text("once\n")
                run_args = ("schedule", "run", job["id"], "--operation-id", job["id"])
                with subprocess.Popen([*guard, executable, *run_args], cwd=root / "work",
                                      env=env, text=True, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE) as first_call:
                    fixtures.wait_for(attempts.exists, "paused first version probe")
                    replay = invoke(*run_args).strip()
                    output, error = first_call.communicate(timeout=15)
                    assert first_call.returncode == 0 and output.strip() == replay, error
                first, = history()
                assert first["manual"] and first["state"] == "working", first
                assert len(first["attempts"]) == 1 and first["attempts"][0]["session_id"], first
                # Retrying the same durable invocation cannot start a second worker.
                schedule("run", job["id"], "--operation-id", job["id"])
                again, = history()
                assert again["attempts"] == first["attempts"]
                assert attempts.read_text().splitlines() == ["once", "recover"]
            elif reap_recovery:
                schedule("run", job["id"], "--operation-id", job["id"])
                first, = history()
                assert first["state"] == "working", first
            else:
                schedule("timer", "install")
                assert schedule("timer", "status").strip() == "installed, active"
                tick_argv, tick_env = render_invocation(root)
                assert tick_argv[-3:] == [str(executable), "schedule", "tick"]
                assert tick_env["SWARM_DAEMON_STATE"] == str(root / "state")

                daemon.kill()
                daemon.wait(timeout=5)
                now = datetime.now(timezone.utc)
                # Python 3.10 requires microseconds even when the catalog keeps nanoseconds.
                created = datetime.fromisoformat(re.sub(
                    r"(\.\d{6})\d+", r"\1", job["created_at"].replace("Z", "+00:00")
                ))
                until_due = (int(created.timestamp()) // 60 + 1) * 60 - now.timestamp()
                if until_due > 0:
                    time.sleep(until_due + 0.1)
                # Invoke exactly the installed unit with no fixture provider on the timer's PATH.
                cold = {"PATH": "/usr/bin:/bin", "HOME": str(root / "none"), **tick_env}
                completed = subprocess.run([*guard, *tick_argv], cwd=root / "work", env=cold,
                                           text=True, capture_output=True, timeout=15)
                assert completed.returncode == 0, completed.stderr
                first, = history()
                assert first["state"] == "working" and not first["manual"], first
            worker, = rows()
            session = worker["id"]
            session_dir = root / "state/rust-v1" / session.split("/")[1]
            obs_path = session_dir / "observation.json"

            def bound():
                return obs_path.exists() and json.loads(obs_path.read_text()).get("schedule_ready")

            fixtures.wait_for(bound, "exact idle native App Server thread", timeout=8)
            schedule("tick")
            app = session_dir / "b"

            def probe():
                return json.loads(call_fixture(app, "/probe"))

            scope = fixtures.wait_for(lambda: probe() if probe()["receipt"] else None, "accepted scoped worker receipt")
            assert scope["turnStarts"] == 1 and prompt in scope["lastText"]
            assert scope["scheduleProof"] and not scope["scheduleOwner"]
            assert not scope["openai"] and not scope["anthropic"]
            assert "sandbox_mode=\"workspace-write\"" in scope["appArgs"]
            assert scope["turnPolicy"] == {"approval": "never", "sandbox": {
                "type": "workspaceWrite", "networkAccess": False, "writableRoots": [],
                "excludeSlashTmp": True, "excludeTmpdirEnvVar": True,
            }}
            state = json.loads((session_dir / "session.json").read_text())
            assert state["schedule"]["authority"] == "workspace-write"
            assert not any(k in state["schedule"] for k in ("proof", "token"))
            receipt, = history()
            assert receipt["state"] == "working" and receipt["completion"]["summary"] == "Fixture assistant result"
            # Keep only this occurrence while repeating ticks (including at the next real minute).
            if not probe_timeout:
                schedule("pause", job["id"])
            if reap_recovery:
                retained = owner_request(owner, session, "delete")
                assert "still owns its reservation" in retained.get("error", ""), retained
                marker = root / "work/report.md"
                marker.write_text("fixture artifact")
                viewer, _, _ = attach(owner, session)
            try:
                call_fixture(app, "/fixture/schedule-finish", "POST")
                finish = session_dir / "schedule-finish.json"
                fixtures.wait_for(finish.exists, "independent final assistant message")
                assert probe()["turnStarts"] == 1
                schedule("tick")
                ready, = history()
                assert ready["state"] == "ready" and ready["id"] == first["id"]
                assert ready["attempts"][0]["id"] == first["attempts"][0]["id"]
                assert rows()[0]["tag"] == "automation" and rows()[0]["scheduled_completed"]
                if reap_recovery:
                    assert ready["released_at"] == "0001-01-01T00:00:00Z"
                    assert not (session_dir / "schedule-reap.json").exists()
            finally:
                if reap_recovery:
                    viewer.close()
            if reap_recovery:
                # Crash the supervisor, then seed the recoverable pre-signal intent.
                daemon.kill()
                daemon.wait(timeout=5)
                observation = json.loads(obs_path.read_text())
                binding = state["schedule"]
                intent = session_dir / "schedule-reap.json"
                fd = os.open(intent, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(fd, "w") as out:
                    json.dump({"token": state["token"], "run": binding["run_id"],
                              "attempt": binding["attempt_id"],
                              "conversation_id": observation["conversation_id"]}, out)
                    out.flush()
                    os.fsync(out.fileno())
                fd = os.open(session_dir, os.O_RDONLY)
                try:
                    os.fsync(fd)
                finally:
                    os.close(fd)
                finish.unlink()
                owner.unlink(missing_ok=True)
                daemon = subprocess.Popen([*guard, executable, "daemon"], env=env,
                                          cwd=root / "work", stderr=log)
                fixtures.wait_for(owner.exists, "reopened owner socket")

                def fence_restored():
                    try:
                        reply = owner_request(owner, session, "send_input", send_input={"key": "enter"})
                    except (OSError, EOFError):
                        return False
                    return "scheduled worker is stopping" in reply.get("error", "")

                fixtures.wait_for(fence_restored, "durable direct input fence")
                retained = owner_request(owner, session, "delete")
                assert "still owns its reservation" in retained.get("error", ""), retained
                assert not (session_dir / "exit.json").exists()
                assert history()[0]["released_at"] == "0001-01-01T00:00:00Z"

            def workspace_released():
                schedule("tick")
                return history()[0]["released_at"] != "0001-01-01T00:00:00Z"

            fixtures.wait_for(workspace_released, "verified shim exit and workspace release")
            assert (session_dir / "schedule-reap.json").exists()
            assert (session_dir / "exit.json").exists()
            invoke("watch", session, "--until", "completed", "--timeout", "6s")
            if reap_recovery:
                assert marker.read_text() == "fixture artifact"
                assert owner_request(owner, session, "delete")["op"] == "ok"
                assert marker.read_text() == "fixture artifact"
                assert history()[0]["completion"] == ready["completion"]
                print("Recovered the durable stop intent after restart, fenced attached and direct input, and deleted only after verified release.")
                return
            if probe_timeout:
                fault.write_text("always\n")
                schedule("run", job["id"])
                failed, prior = history()
                assert prior["id"] == first["id"] and prior["state"] == "ready", prior
                assert failed["state"] == "exhausted" and len(failed["attempts"]) == 1, failed
                refused, = failed["attempts"]
                assert refused["state"] == "rejected" and refused["detail"] == "provider command timed out", refused
                assert "session_id" not in refused and not refused.get("prompt_started"), refused
                assert len(rows()) == 1 and rows()[0]["id"] == session
                assert attempts.read_text().splitlines() == ["once", "recover", "always", "always"]
                print("One controlled version timeout recovered with one durable occurrence and native turn. Two timeouts refused before native reservation.")
            else:
                schedule("timer", "uninstall")
                assert schedule("timer", "status").strip() == "not installed, inactive"
                print("Cold generated timer restored private PATH, admitted one exact worker, scoped receipt, verified final assistant item and released workspace.")
    finally:
        if daemon and daemon.poll() is None:
            daemon.terminate()
            daemon.wait(timeout=5)
        cleanup = fixtures.reap(root, None, previous)
        print("cleanup", cleanup)
        if cleanup["remaining"]:
            raise RuntimeError(f"fixture processes survived cleanup at {root}")
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=fixtures.binary_path)
    parser.add_argument("--provider", required=True, type=fixtures.binary_path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--probe-timeout", action="store_true")
    modes.add_argument("--reap-recovery", action="store_true")
    args = parser.parse_args()
    verify(args.candidate, args.provider, args.probe_timeout, args.reap_recovery)
