#!/usr/bin/env python3
"""One real Swarm-owned Codex thread, with local text and realtime servers only."""
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys

from macos_codex_fixture import Guard, RUST_ID, process_birth, socket_peer
from parity_codex import model_fixture
from stopped_go_state import await_value, daemon, disk, fixture_env, listed


def verify(candidate, codex, media, root):
    assert root.parent == Path("/tmp").resolve() and root.stat().st_mode & 0o777 == 0o700
    for name in ("work", "state", "tmp", "home", "home/.codex"):
        (root / name).mkdir(mode=0o700)
    tools, work, state = root / "bin", root / "work", root / "state"
    for src, dest in [(candidate, "swarm"), (codex, "codex")]:
        shutil.copyfile(src, tools / dest)
        (tools / dest).chmod(0o700)
    env = fixture_env(root, state, tools) | {
        "SWARM_FIXTURE_SESSION_ID": RUST_ID, "LANG": "en_US.UTF-8",
        "TERM": "xterm-256color", "TMPDIR": str(root / "tmp"),
    }
    worker = state / "rust-v1" / RUST_ID
    address = worker / "b"
    opening = "Answer with the synthetic marker only."
    replies = []

    def answer(items):
        if any(part.get("text") == opening for entry in items if entry.get("role") == "user"
               for part in entry.get("content", [])):
            replies.append(True)
        return "The blue notebook is ready."

    model, _ = model_fixture(root, False, answer_for_input=answer)
    radio = subprocess.Popen([media / "node", Path(__file__).with_suffix(".cjs"), media],
                             cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    guard = None
    try:
        port = int(radio.stdout.readline())
        config = root / "home/.codex/config.toml"
        config.write_text(f'experimental_realtime_ws_base_url="http://127.0.0.1:{port}/v1"\n'
                          'check_for_update_on_startup=false\n' + config.read_text())
        guard = Guard(root, state, model.server_port, False, endpoints=[address], extra_ports=[port])
        swarm = guard.wrap(tools / "swarm", "guarded-swarm")

        def cli(*args):
            return subprocess.run([swarm, *args], cwd=work, env=env, capture_output=True, text=True,
                                  check=True, timeout=105).stdout.strip()

        def exited(owner):
            for prefix in ("", "worker_", "app_server_"):
                try:
                    if process_birth(owner[prefix + "pid"]) == owner[prefix + "birth"]:
                        return False
                except FileNotFoundError:
                    pass
            return True

        with daemon(swarm, env, root / "daemon.log"):
            try:
                operation = cli("spawn", "--new-operation-id")
                launch = ("spawn", "--cli", "codex", "--operation-id", operation, "--dir", work,
                          "--name", "Voice fixture", "--prompt", opening)
                identity = cli(*launch)
                assert identity.split("/")[-1] == RUST_ID
                # Lost launch acknowledgement. The second attempt must find the same PTY.
                assert cli(*launch) == identity
                assert len(listed(env)) == 1
                receipt = json.loads(cli("spawn", "--status", operation))
                assert receipt["state"] == "applied" and receipt["session_id"] == identity
                owner = disk(worker / "owner.json")

                def ready():
                    record = disk(worker / "observation.json")
                    if (replies and record["token"] == owner["token"] and record.get("backend_available")
                            and record["status"]["Turn"] in ("idle", "completed")):
                        return record["conversation_id"]

                thread = await_value(ready)
                with socket.socket(socket.AF_UNIX) as peer:
                    peer.connect(str(address))
                    assert socket_peer(peer) == (owner["app_server_pid"], os.geteuid())
                    assert process_birth(owner["app_server_pid"]) == owner["app_server_birth"]
                result, _ = radio.communicate(json.dumps({"socket": str(address), "threadId": thread}) + "\n",
                                              timeout=25)
                assert radio.returncode == 0, radio.returncode
                stats = json.loads(result)
                assert stats["frames"] == 32 and stats["exact"] and stats["stopped"]
                assert disk(worker / "observation.json")["conversation_id"] == thread
                assert disk(worker / "owner.json") == owner
                assert len(replies) == 1, f"expected one opening, saw {len(replies)}"
                assert len(listed(env)) == 1
                print("One launch, exact retry, one native opening, same live thread after hangup.", stats)
            finally:
                for row in listed(env):
                    if row["status"]["Process"] != "exited":
                        cli("kill", row["id"])
                if (worker / "owner.json").exists():
                    owner = disk(worker / "owner.json")
                    await_value(lambda: disk(worker / "exit.json")["token"] == owner["token"] and exited(owner))
    finally:
        if radio.poll() is None:
            radio.terminate()
            radio.wait(5)
        model.shutdown()
        model.server_close()
        if guard:
            guard.close()


if __name__ == "__main__":
    os.umask(0o077)
    if not __debug__ or sys.platform != "darwin":
        raise SystemExit("use run-macos-live-go-codex.sh CODEX --discord-voice MEDIA_DIR")
    verify(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:]))
