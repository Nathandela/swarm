#!/usr/bin/env python3
"""Rehearse a self-managed Mac cutover with real, disposable launchd jobs."""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from parity_agy_acp import FIXTURE as AGY
from parity_runtime import fixtures
from stopped_go_state import NATIVE_ID, SENTINEL, await_value, listed, owner


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def launchctl(*args):
    return subprocess.run(["/bin/launchctl", *args], capture_output=True, text=True, timeout=15)


class Job:
    def __init__(self, agents, suffix, command, env, *, keep_alive=False, timer=False):
        self.label = "org.swarm.cutover-fixture." + agents.parents[1].name + "." + suffix
        self.domain = f"gui/{os.getuid()}"
        self.target = f"{self.domain}/{self.label}"
        self.path = agents / f"{self.label}.plist"
        self.program = str(command[0])
        self.identity = None
        self.log = agents.parents[1] / f"{suffix}.log"
        self.log.touch(mode=0o600, exist_ok=False)
        fields = {
            "Label": self.label,
            "ProgramArguments": [str(x) for x in command],
            "EnvironmentVariables": env,
            "WorkingDirectory": env["HOME"],
            "RunAtLoad": not timer,
            "KeepAlive": keep_alive,
            "StandardOutPath": str(self.log),
            "StandardErrorPath": str(self.log),
        }
        if timer:
            fields["StartCalendarInterval"] = {"Hour": (datetime.datetime.now().hour + 2) % 24, "Minute": 0}
        with self.path.open("xb") as f:
            plistlib.dump(fields, f)
        self.path.chmod(0o600)
        self.definition = (self.path.stat().st_ino, digest(self.path))

    def status(self):
        status = launchctl("print", self.target)
        if status.returncode == 113:
            return None
        assert status.returncode == 0, status.stderr
        assert re.search(r"^\tpath = " + re.escape(str(self.path)) + "$", status.stdout, re.M)
        assert re.search(r"^\tprogram = " + re.escape(self.program) + "$", status.stdout, re.M)
        return status.stdout

    def start(self):
        assert self.status() is None and self.definition == (self.path.stat().st_ino, digest(self.path))
        result = launchctl("bootstrap", self.domain, self.path)
        assert result.returncode == 0, result.stderr
        await_value(lambda: self.status())

    def remember_process(self, image):
        def capture():
            status = self.status() or ""
            pid = re.search(r"^\tpid = (\d+)$", status, re.M)
            if not pid:
                return None
            pid = int(pid[1])
            birth = fixtures.generation(pid)
            if birth is None:
                return None
            mapped = subprocess.run(["/usr/sbin/lsof", "-a", "-p", str(pid), "-d", "txt", "-Fn"],
                                    capture_output=True, text=True, timeout=5)
            return (pid, birth) if f"n{image}" in mapped.stdout.splitlines() else None
        self.identity = await_value(capture)
        return self.identity[0]

    def describe(self):
        status = self.status()
        assert status is not None, self.label
        return {
            "definition_sha256": self.definition[1],
            "registered": True,
            "running": bool(re.search(r"^\tpid = \d+$", status, re.M)),
        }

    def stop(self):
        if self.status() is not None:
            result = launchctl("bootout", self.target)
            assert result.returncode == 0, result.stderr
            await_value(lambda: self.status() is None)
        if self.identity:
            pid, birth = self.identity
            await_value(lambda: fixtures.generation(pid) != birth)

    def move(self, directory):
        assert self.status() is None and self.definition == (self.path.stat().st_ino, digest(self.path))
        archived = directory / self.path.name
        assert not archived.exists()
        self.path.rename(archived)

    def restore(self, directory):
        assert self.status() is None and not self.path.exists()
        archived = directory / self.path.name
        assert self.definition == (archived.stat().st_ino, digest(archived))
        archived.rename(self.path)
        self.start()


def verify(args, root):
    bins, agents, state, park, work, tmp = (
        root / n for n in ("bin", "Library/LaunchAgents", "state", "retired", "work", "tmp")
    )
    for path in (bins, agents, state, park, work, tmp, root / "sidecar"):
        path.mkdir(mode=0o700, parents=True)
    public, remote = bins / "swarm", bins / "swarm-remote"
    for src, dest in ((args.go, public), (args.remote, remote)):
        shutil.copyfile(src, dest)
        dest.chmod(0o700)
    go_original = public.stat().st_ino, digest(public)
    remote_original = remote.stat().st_ino, digest(remote)
    claude = bins / "claude"
    claude.write_text('#!/bin/sh\nif [ "$1" = --version ]; then echo "2.1.250 (Claude Code)"; exit; fi\n'
                      f"printf 'Session {NATIVE_ID}\\n'\nexec /bin/sleep 300\n")
    claude.chmod(0o700)
    agy = bins / "agy"
    agy.write_text(f"#!{sys.executable}\n" + AGY)
    agy.chmod(0o700)
    agy.with_suffix(".version").write_text("1.5.12")
    env = {
        "HOME": str(root), "PATH": f"{bins}:/usr/bin:/bin", "TMPDIR": str(tmp),
        "SHELL": "/bin/sh", "TERM": "xterm-256color", "LANG": "en_US.UTF-8",
        "SWARM_DAEMON_STATE": str(state), "SWARM_DAEMON_SOCK": str(state / "daemon.sock"),
        "SWARM_DAEMON_LOCK": str(state / "daemon.lock"), "SWARM_DAEMON_LOG": str(root / "daemon.log"),
    }
    guard = fixtures.guard(root)
    prefix = root / "rust"
    jobs = []

    def run(*argv, ok=True, stdin=None, timeout=20):
        done = subprocess.run([*guard, *argv], input=stdin, cwd=work, env=env,
                              capture_output=True, text=True, timeout=timeout)
        assert (done.returncode == 0) == ok, (argv, done.returncode, done.stdout, done.stderr)
        return done

    def job(suffix, *argv, extra=None, **opts):
        registered = Job(agents, suffix, [*guard, *argv], env | (extra or {}), **opts)
        jobs.append(registered)
        return registered

    def history():
        return json.loads(run(public, "schedule", "history", job_id).stdout)

    def stopped(local_id):
        return next((row for row in listed(env) if row["id"] == local_id and
                     row["status"]["Process"] == "exited"), None)

    try:
        run(args.bootstrap, "upgrade", "install", "--dist", args.dist, "--public-key",
            args.key, "--prefix", prefix, timeout=180)
        rust_version = run(prefix / "swarm", "--version").stdout
        go_version = run(public, "--version").stdout
        old = [
            job("go-daemon", public, "daemon", keep_alive=True),
            job("go-upgrade", public, "upgrade", "--unattended", timer=True,
                extra={"SWARM_UPGRADE_BASE_URL": "http://127.0.0.1:9"}),
            job("go-remote", remote,
                extra={"SWARM_DAEMON_STATE": str(root / "sidecar")}),
        ]
        for unit in old:
            unit.start()
        go_pid = old[0].remember_process(public)
        go_peer = await_value(lambda: owner(env))
        assert go_peer["build_version"] in go_version, go_peer
        assert not old[1].describe()["running"]
        reply = owner(env, {"op": "launch", "launch": {
            "agent": "claude", "cwd": str(work), "name": "Go launchd roster",
            "cols": 80, "rows": 24, "env": [f"PATH={env['PATH']}", f"HOME={root}",
                                            f"ANTHROPIC_API_KEY={SENTINEL}"],
        }})
        assert reply["op"] == "launch", reply
        sid = reply["session"]["id"]
        row_dir = state / sid.split("/")[-1]
        try:
            await_value(lambda: json.loads((row_dir / "meta.json").read_bytes())["conversation_id"] == NATIVE_ID)
        finally:
            assert owner(env, {"op": "kill", "session_id": sid})["op"] == "ok"
            await_value(lambda: stopped(sid))
        fixture_shim = reply["session"].get("shim_pid")
        if fixture_shim:
            await_value(lambda: fixtures.generation(fixture_shim) is None)
        meta = digest(row_dir / "meta.json")
        future = datetime.datetime.now(datetime.timezone.utc).date() + datetime.timedelta(days=2)
        spec = {
            "name": "Queued before Mac switch", "directory": str(work), "workspace": "directory",
            "prompt": "Fixture opening.\nExact 東京", "authority": "agent-default",
            "agents": ["agy"], "calendar": {"kind": "once", "date": future.isoformat(),
                                             "time": "00:00", "time_zone": "UTC"},
        }
        job_id = json.loads(run(public, "schedule", "create", "--spec-file", "-",
                                stdin=json.dumps(spec)).stdout)["id"]
        pending = json.loads(run(args.queue_seed, state, job_id).stdout)
        invocation = pending["id"]
        catalog = state / "schedules/state.db"
        queued_hash = digest(catalog)

        switch = (public, "upgrade", "--activate-rust", "--dist", args.dist,
                  "--rust-prefix", prefix, "--json")
        refused = run(*switch, ok=False)
        assert "cutover custody busy" in refused.stdout + refused.stderr, refused
        assert public.is_file() and not public.is_symlink() and old[0].status() and digest(catalog) == queued_hash
        old[0].stop()
        old[0].move(park)
        refusal = run(*switch, ok=False)
        assert "autostart plist is still present" in refusal.stdout + refusal.stderr, refusal
        for unit in old[1:]:
            unit.stop()
            unit.move(park)
        assert all(unit.status() is None and not unit.path.exists() for unit in old)

        run(*switch)
        assert public.is_symlink() and public.resolve() == (prefix / "swarm").resolve()
        assert not remote.exists() and not remote.is_symlink()
        assert run(public, "--version").stdout == rust_version
        rust = job("rust-daemon", public, "daemon", keep_alive=True)
        rust.start()
        rust_pid = rust.remember_process(public.resolve())
        rust_image = digest(public.resolve())
        rust_peer = await_value(lambda: owner(env))
        assert rust_peer["build_version"] in rust_version and rust_peer["endpoint_id"] == go_peer["endpoint_id"]
        row = stopped(sid)
        assert row["name"] == "Go launchd roster" and digest(row_dir / "meta.json") == meta
        rows = history()
        assert len(rows) == 1 and rows[0]["id"] == invocation and rows[0]["state"] == "queued"
        blocked_tick = run(public, "schedule", "tick", ok=False).stderr
        blocked_discord = run(public, "discord", "run", "--state-dir", root / "unused-discord",
                              "--unattended", ok=False).stderr
        assert "independent qualification" in blocked_tick and "independent qualification" in blocked_discord
        assert digest(catalog) == queued_hash

        seal = prefix / ".swarm-go-rollback-seal"
        assert not os.path.lexists(seal)
        busy_seal = run(public, "upgrade", "seal-go-rollback", ok=False)
        assert busy_seal.returncode == 2 and "holds the installation lease" in busy_seal.stdout, busy_seal
        assert not os.path.lexists(seal) and rust.status() and fixtures.generation(rust_pid) == rust.identity[1]

        rust.stop()
        rust.move(park)
        run(public, "upgrade", "seal-go-rollback")
        assert not seal.is_symlink() and seal.read_bytes() == b"1\n"
        rollback = public.with_name(".swarm-go-rollback")
        run(rollback, "upgrade", "--rollback-rust", "--json")
        assert not public.is_symlink() and (public.stat().st_ino, digest(public)) == go_original
        assert not remote.is_symlink() and (remote.stat().st_ino, digest(remote)) == remote_original
        assert run(public, "--version").stdout == go_version
        assert digest(catalog) == queued_hash and digest(row_dir / "meta.json") == meta

        for unit in old:
            unit.restore(park)
        restored_pid = old[0].remember_process(public)
        assert restored_pid not in (go_pid, rust_pid)
        assert await_value(lambda: owner(env))["build_version"] == go_peer["build_version"]
        assert await_value(lambda: stopped(sid))["name"] == "Go launchd roster"
        assert old[1].status() and old[2].status() and rust.status() is None
        # Two invocations carry one existing durable operation ID. The fake ACP
        # provider's prompt file independently counts successful delivery.
        restored = [run(public, "schedule", "run", job_id, "--operation-id", invocation).stdout.strip()
                    for _ in range(2)]
        assert restored == [invocation, invocation]

        def when_dispatch_reaches(wanted):
            run(public, "schedule", "tick")
            rows = history()
            assert len(rows) == 1 and rows[0]["id"] == invocation
            return rows[0] if rows[0]["state"] == wanted else None

        prompted = await_value(lambda: when_dispatch_reaches("needs-input"))
        attempt, = prompted["attempts"]
        agent_session = attempt["session_id"]
        await_value(lambda: "Enter an option number, or 0 to cancel." in run(public, "peek", agent_session).stdout)
        run(public, "send", agent_session, "--text", "0")
        await_value(lambda: (work / "mcp-receipt-confirmed").exists())
        (work / "permit-final").write_text("valid")
        ready = await_value(lambda: when_dispatch_reaches("ready"))
        assert len(ready["attempts"]) == 1
        assert ready["completion"]["summary"] == "Fixture assistant result"
        assert len((work / "prompts").read_text().splitlines()) == 1
        for row in listed(env):
            if row["status"]["Process"] == "running":
                # The worker can exit on its own between the roster read and kill.
                owner(env, {"op": "kill", "session_id": row["id"]})
                await_value(lambda: stopped(row["id"]))
        return {
            "scope": "Darwin launchd, disposable self-managed installation and fixture-only inference",
            "go_version": go_version.strip(), "rust_version": rust_version.strip(),
            "go_launcher_sha256": go_original[1], "go_companion_sha256": remote_original[1],
            "rust_launcher_sha256": rust_image, "rust_checksums_sha256": digest(args.dist / "checksums.txt"),
            "verification_key_sha256": digest(args.key),
            "daemon_hello_versions": [go_peer["build_version"], rust_peer["build_version"],
                                      go_peer["build_version"]],
            "native_owner_pids": [go_pid, rust_pid, restored_pid],
            "live_cutover_refusal": refused.returncode,
            "autostart_cutover_refusal": refusal.returncode,
            "live_rollback_seal_refusal": busy_seal.returncode,
            "no_seal_created_while_writer_active": True,
            "retired_jobs_absent_during_rust_ownership": len(old),
            "stopped_session_bytes_preserved": True, "queued_db_sha256": queued_hash,
            "rust_dispatch_deferred": True, "rust_connector_deferred": True,
            "rollback_restored_executable_inode_and_exact_job_definitions": True,
            "restored_attempts": len(ready["attempts"]), "restored_prompt_deliveries": 1,
            "restored_completion_summary": ready["completion"]["summary"],
        }
    finally:
        cleanup_errors = []
        for unit in reversed(jobs):
            try:
                unit.stop()
            except (AssertionError, OSError, subprocess.SubprocessError) as err:
                cleanup_errors.append((unit.label, str(err)))
        cleanup = fixtures.reap(root, None, {})
        assert not cleanup_errors and not cleanup["remaining"], (cleanup_errors, cleanup)


if __name__ == "__main__":
    if not __debug__ or sys.platform != "darwin":
        raise SystemExit("this fixture requires Darwin and enabled Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("go", "remote", "bootstrap", "dist", "key", "queue-seed", "evidence"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    for name in ("go", "remote", "bootstrap", "dist", "key", "queue_seed", "evidence"):
        setattr(args, name, getattr(args, name).resolve())
    with tempfile.TemporaryDirectory(prefix="swlc-", dir="/private/tmp") as scratch:
        receipt = verify(args, Path(scratch))
    fixtures.write_json(args.evidence, receipt, replace=False)
    print(json.dumps(receipt, sort_keys=True))
