"""Runs only inside the throwaway, networkless VM built by rust_reboot.py."""
import json
import os
from pathlib import Path
import subprocess
import time
import traceback

ROOT = Path("/fixture")
PROOF = Path("/proof")
STATE = Path("/state/rust-v1")


def run(*argv, timeout=90, check=True):
    proc = subprocess.run(["swarm", *argv], capture_output=True, text=True, timeout=timeout)
    if check and proc.returncode:
        raise RuntimeError((argv, proc.stdout[-1500:], proc.stderr[-500:]))
    return proc.stdout.strip()


def wait(test, label, timeout=60):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = test()
        if result:
            return result
        time.sleep(.25)
    raise RuntimeError("deadline waiting for " + label)


def info(sid, name):
    path = STATE / sid.split("/")[1] / (name + ".json")
    return json.loads(path.read_text()) if path.exists() else {}


def preview(*args):
    return json.loads(run("restore", "--last-boot", "--json", *args))


def active():
    return {r["name"]: r["id"] for r in json.loads(run("ls", "--json"))
            if r["status"]["Process"] == "running"}


def delete(sid):
    run("kill", sid)
    wait(lambda: info(sid, "exit"), "stopped before deletion")
    import socket
    from parity_runtime import control, read_control
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(15)
        conn.connect(os.environ["SWARM_DAEMON_SOCK"])
        control(conn, "hello", endpoint_id="", protocol_version=1)
        control(conn, "delete", endpoint_id=read_control(conn)["endpoint_id"], session_id=sid)
        assert read_control(conn)["op"] == "ok"
    assert not info(sid,"session")


def exercise():
    from parity_codex import model_fixture, fixtures, TASK

    os.umask(0o077)
    os.chdir(ROOT / "work")
    os.environ.clear()
    os.environ.update(PATH="/bin:/usr/bin", HOME=str(ROOT / "home"), LANG="C.UTF-8",
                      TERM="xterm-256color", ANTHROPIC_API_KEY="synthetic-only",
                      SWARM_DAEMON_STATE="/state", SWARM_DAEMON_SOCK="/state/d.sock")
    subprocess.run(["/bin/busybox", "ip", "link", "set", "lo", "up"], check=True)
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    saved = PROOF / "saved.json"
    prior = json.loads(saved.read_text()) if saved.exists() else {"boots": []}
    assert boot not in prior["boots"]
    step = len(prior["boots"])
    prior["boots"].append(boot)
    assert step <= 2
    if step == 0:
        prior["legacy"] = Path("/bin/swarm-next").exists()
    migrating = step == 1 and prior["legacy"]
    if migrating:
        os.replace("/bin/swarm-next", "/bin/swarm")
    print("SWARM_BOOT", boot, run("version"))
    if step:
        before = {p: p.stat().st_mtime_ns for p in STATE.rglob("*")}
        plan = preview("--dry-run")
        assert before == {p: p.stat().st_mtime_ns for p in STATE.rglob("*")}
        actions = {s["name"]: s["action"] for s in plan["sessions"] if s["action"] != "successor"}
        print("PREVIEW", actions)
        assert "deleted" not in actions
        if migrating:
            assert "resume" not in actions.values(), plan
            assert actions["native"] == "choose" and actions["verified"] == "review", plan
            assert actions["pending"] == "review", plan
        else:
            if prior["legacy"] and "stopped" in actions:
                # A legacy exit alone cannot prove intent, even after a second boot.
                assert actions.pop("stopped") == "review"
            assert actions == {"verified": "resume", "native": "resume", "pending": "review"}, plan
    model, _ = model_fixture(ROOT, False, port=37412)
    with (PROOF / "daemon.log").open("a") as log:
        subprocess.Popen(["swarm", "daemon"], stdout=log, stderr=log)
    wait(lambda: run("ls", "--json", check=False), "daemon")
    if step == 0:
        for name in ("verified", "pending", "stopped", "deleted"):
            sid = run("spawn", "--cli", "claude", "--name", name, "--dir", str(ROOT / "work"),
                      "--prompt", "fixture-task")
            wait(lambda: (PROOF / ("ready-" + name)).is_file(), name)
            prior[name] = sid
        run("kill", prior["stopped"])
        delete(prior["deleted"])
        sid = run("spawn", "--cli", "codex", "--name", "native", "--dir", str(ROOT / "work"),
                  "--prompt", TASK, timeout=125)
        prior["native"] = sid
        wait(lambda: any(r["task"] for r in model.history), "Codex native model turn")
        wait(lambda: info(sid, "observation").get("rollout") and
             info(sid, "observation")["status"]["Turn"] == "idle", "Codex idle")
        run("send", sid, "--text", "/recap", "--no-submit")
        time.sleep(.7)
        run("send", sid, "--key", "enter")
        if prior["legacy"]:
            wait(lambda: info(sid, "codex-thread-changed").get("primary_changed"), "old recap conflict")
        else:
            wait(lambda: info(sid, "observation").get("ephemeral_system_helper"), "native recap")
            assert not preview()["sessions"]
        prior["thread"] = info(sid, "observation")["conversation_id"]
        prior["claude"] = info(prior["verified"], "observation")["conversation_id"]
    else:
        if step == 1:
            # The witness must survive without a system-wide sync after apply.
            saved.write_text(json.dumps(prior))
            os.sync()
        if migrating:
            assert not preview("--apply")["counts"].get("resumed") and not active()
            for name in ("native", "verified"):
                row, = preview("--session",prior[name])["sessions"]
                choice = ("--thread",prior["thread"]) if name == "native" else ()
                result = preview("--session",prior[name],"--revision",row["revision"],*choice,"--apply")
                assert result["counts"] == {"resumed":1},result
            assert info(prior["native"],"codex-thread-changed"), "old conflict evidence lost"
            print("LEGACY_CHOICES_OK")
        elif step == 1:
            board = fixtures.Board(["/bin/swarm"], ROOT, os.environ.copy())
            try:
                def screen(fragment):
                    def shown():
                        board.drain()
                        return fragment in board.capture
                    wait(shown, repr(fragment), 120)
                screen(b"R recovery")
                board.send(b"R")
                screen(b"After reboot")
                board.send(b"v")
                screen(b"y reopen 2 verified")
                assert not active()
                board.send(b"y")
                screen(b"Reopened 2 verified")
            finally:
                board.close()
        else:
            outcome = preview("--apply")
            assert outcome["counts"].get("resumed") == 2, outcome
        live = active()
        assert set(live) == {"native", "verified"}, live
        sid = live["native"]
        assert info(sid, "observation")["conversation_id"] == prior["thread"]
        assert info(live["verified"], "observation")["conversation_id"] == prior["claude"]
        assert not preview("--apply")["counts"].get("resumed") and active() == live
        assert not any(r["task"] for r in model.history)
        assert info(prior["pending"], "session"), "pending row was removed"
        if step == 2:
            predecessor = info(live["verified"], "session")["claude_resume"]["resumed_from"]
            delete(live["verified"])
            repeat = preview("--apply")
            retired, = [row for row in repeat["sessions"] if row["id"] == predecessor]
            assert retired["reason"] == "successor_deleted", retired
            assert active() == {"native": sid} and not repeat["counts"].get("resumed")
            explicit, = json.loads(run("restore", "--session", predecessor, "--json"))["sessions"]
            assert explicit["action"] == "review" and explicit["conversation"] == prior["claude"], explicit
            print("DELETED_SUCCESSOR_HELD")
            dismissed = preview("--session", prior["pending"], "--dismiss")
            assert dismissed["counts"] == {"dismissed":1}, dismissed
            assert info(prior["pending"], "session"), "dismissal deleted history"
    obs = info(sid, "observation")
    if step or not prior["legacy"]:
        assert obs["backend_available"] and obs["requests_available"] and not obs.get("primary_changed")
    path = Path(obs["rollout"]["path"])
    rows = map(json.loads, path.read_text().splitlines())
    assert sum(r["type"] == "event_msg" and r["payload"]["type"] == "task_started" for r in rows) == 1
    with (PROOF / "launches").open() as events:
        # Flush only the harness counter. Recovery data must survive on its own.
        os.fsync(events.fileno())
        launches = events.read().splitlines()
    assert sum(x.startswith("verified ") for x in launches) == step + 1, launches
    assert sum(x.startswith("pending ") for x in launches) == 1
    assert sum(x.startswith("stopped ") for x in launches) == 1
    print("VERIFIED native Codex, Claude hooks, one task, stage", step)
    if step == 1:
        print("CUT_POWER_NOW", flush=True)
        time.sleep(60)
        raise RuntimeError("power-cut acknowledgement timed out")
    saved.write_text(json.dumps(prior))
    os.sync()
    print("WITNESS_STEP_OK", flush=True)
    subprocess.run(["/usr/bin/systemctl", "--no-block", "reboot"], check=True)
    time.sleep(30)


if __name__ == "__main__":
    if (not __debug__ or os.uname().nodename != "swarm-test"
            or "swarm.disposable=1" not in Path("/proc/cmdline").read_text().split()):
        raise SystemExit("requires the private reboot witness VM")
    try:
        exercise()
    except BaseException:
        traceback.print_exc()
        for name in ["daemon.log", "hook.log"]:
            f = PROOF / name
            if f.exists():
                print(f.read_text(errors="replace")[-1000:])
        print("GUEST_TEST_FAILED", flush=True)
        raise
