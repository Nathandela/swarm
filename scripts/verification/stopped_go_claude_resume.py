#!/usr/bin/env python3
"""Run live Claude turns in one transcript through stopped Go and Rust."""
import argparse
import concurrent.futures
import contextlib
import http.server
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading

from native_fixture_sandbox import guarded, check_guards
from rust_claude_worker_input import Provider, save
from stopped_go_state import await_value, disk, fixture_env, listed, owner

KEY = "stopped-fixture-key"
PROMPTS = ("Original Go Claude turn", "Resumed Rust Claude turn", "Restored Go Claude turn",
           "Second Rust Claude turn")
RESPONSE = b"Synthetic native input processed"


class Model(Provider):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        request = json.loads(raw)
        if request.get("stream"):
            assert self.headers["x-api-key"] == KEY
            messages = json.dumps(request.get("messages"))
            seen = tuple(prompt for prompt in PROMPTS if prompt in messages)
            if seen:
                self.server.turns.add(seen)
            self.server.observed.append(seen)
        stream, self.rfile = self.rfile, io.BytesIO(raw)
        try:
            super().do_POST()
        finally:
            self.rfile = stream


def verify(go, rust, installed, root, bridge=None, cutover=None):
    home, work = (root / part for part in ("home", "work"))
    install_scope = home if cutover else root
    state, tools = (install_scope / part for part in ("s", "bin"))
    for directory in (home, work, state, tools, home / ".claude"):
        directory.mkdir(mode=0o700)
    go_bin, rust_bin, claude = (tools / name for name in ("swarm", "swarm-rust", "claude"))
    for executable, staged in ((go, go_bin), (rust, rust_bin), (installed, claude)):
        shutil.copyfile(executable, staged)
        staged.chmod(0o700)
    model = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    model.turns = set()
    model.observed = []
    server = threading.Thread(target=model.serve_forever, daemon=True)
    server.start()
    go_env = fixture_env(root, state, tools) | {
        "TERM": "xterm-256color", "LANG": "en_US.UTF-8",
        "ANTHROPIC_API_KEY": KEY, "TMPDIR": str(root),
    }
    rust_env = go_env if cutover else go_env | {"SWARM_DAEMON_STOPPED_GO_COMPAT": "1"}
    guard = lambda argv: guarded(argv, root, [model.server_port])

    def run(binary, env, *args, timeout=25):
        return subprocess.run(guard([binary, *args]), cwd=work, env=env, capture_output=True, timeout=timeout)

    def cli(binary, env, *args, timeout=25):
        output = run(binary, env, *args, timeout=timeout)
        assert output.returncode == 0, (args, output.stdout, output.stderr)
        return output.stdout

    @contextlib.contextmanager
    def daemon(binary, env, label):
        with (root / (label + ".log")).open("wb") as log:
            process = subprocess.Popen(guard([binary, "daemon"]), cwd=work, env=env, stdout=log, stderr=log)
            try:
                def ready():
                    assert process.poll() is None, log.name
                    try:
                        return owner(env, timeout=0.5)
                    except TimeoutError:
                        return None
                await_value(ready)
                yield
            finally:
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)

    request = dict(agent="claude", name="Stopped Claude", cwd=str(work), cols=100, rows=30,
                   env=[f"{key}={go_env[key]}" for key in ("HOME", "PATH", "TERM", "LANG", "ANTHROPIC_API_KEY")])

    def launch(env, values, *, error=None):
        reply = owner(env, {"op": "launch", "launch": values}, timeout=20)
        if error:
            assert reply["op"] == "error" and error in str(reply), reply
            return
        assert reply["op"] == "launch", reply
        return reply["session"]["id"]

    def turn(binary, env, sid, index, transcript=None):
        def ready():
            peek = run(binary, env, "peek", sid)
            if peek.returncode:
                return None
            display = peek.stdout
            if b"I am using this for local development" in display:
                cli(binary, env, "send", sid, "--key", "down")
                cli(binary, env, "send", sid, "--key", "enter")
            if b"trust the files" in display and b"trust this folder" in display:
                cli(binary, env, "send", sid, "--key", "enter")
            return RESPONSE in display if index else "❯".encode() in display
        try:
            await_value(ready)
        except AssertionError:
            print(cli(binary, env, "peek", sid).decode(errors="replace"))
            raise
        cli(binary, env, "send", sid, "--text", PROMPTS[index])
        await_value(lambda: PROMPTS[:index + 1] in model.turns)
        def saved():
            paths = [transcript] if transcript else list((home / ".claude/projects").rglob("*.jsonl"))
            for path in paths:
                saw_user = False
                for line in path.read_bytes().splitlines():
                    row = json.loads(line)
                    if row.get("type") == "user" and PROMPTS[index].encode() in line:
                        assert row["cwd"] == str(work) and row["sessionId"] == path.stem
                        saw_user = True
                    if saw_user and row.get("type") == "assistant" and RESPONSE in line:
                        return path
            return None
        return await_value(saved)

    def kill(binary, env, sid):
        cli(binary, env, "kill", sid)
        await_value(lambda: any(row["id"] == sid and row["status"]["Process"] == "exited" for row in listed(env)))

    def install_bridge():
        next_go = go_bin.with_suffix(".bridge")
        shutil.copyfile(bridge, next_go)
        next_go.chmod(0o700)
        next_go.replace(go_bin)

    def activate_rust():
        dist, _, _ = cutover
        result = json.loads(cli(go_bin, go_env, "upgrade", "--activate-rust", "--dist", dist,
                                "--rust-prefix", home / "rust", "--json", timeout=120))
        assert Path(result["launcher"]) == go_bin, result
        assert go_bin.resolve() == (home / "rust" / "swarm").resolve()
        assert b"Rust" in cli(go_bin, rust_env, "--version")

    def rollback_go():
        cli(go_bin, rust_env, "upgrade", "seal-go-rollback", timeout=120)
        result = json.loads(cli(tools / ".swarm-go-rollback", go_env, "upgrade", "--rollback-rust",
                                "--json", timeout=120))
        assert result["outcome"] == "rolled-back" and Path(result["launcher"]) == go_bin, result
        assert go_bin.resolve() == go_bin and b"(go" in cli(go_bin, go_env, "--version")

    def rust_resume_turn(resume, prior, index, transcript):
        # A restored Claude UI can require user input before emitting the
        # authenticated hook that resolves the launch acknowledgement.
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(owner, rust_env, {"op":"launch", "launch":resume}, timeout=20)
            def reserved():
                if pending.done():
                    result = pending.result()
                    assert result["op"] == "launch" or result.get("error_code") == "outcome_unknown", result
                return next((row["id"] for row in listed(rust_env) if row["id"] not in prior), None)
            successor = await_value(reserved)
            try:
                assert turn(rust_bin, rust_env, successor, index, transcript) == transcript
                result = pending.result()
                if result["op"] == "launch":
                    assert result["session"]["id"] == successor
                else:
                    assert result["error_code"] == "outcome_unknown", result
                    print("Rust launch acknowledgement timed out before the live fixture turn")
                launch(rust_env, resume, error="already has a live or unconfirmed writer")
            finally:
                kill(rust_bin, rust_env, successor)
        return successor

    try:
        check_guards(root, [model.server_port])
        assert cli(claude, go_env, "--version").strip() == b"2.1.329 (Claude Code)"
        save(home / ".claude.json", dict(
            hasCompletedOnboarding=True, lastOnboardingVersion="2.1.329", theme="dark",
            projects={str(work): dict(hasTrustDialogAccepted=True)},
            customApiKeyResponses=dict(approved=[KEY], rejected=[])))
        settings = home / ".claude/settings.json"
        save(settings, dict(env=dict(ANTHROPIC_BASE_URL=f"http://127.0.0.1:{model.server_port}",
                                    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
                                    CLAUDE_CODE_TMPDIR=str(root), CLAUDE_CODE_MAX_RETRIES="0")))
        with daemon(go_bin, go_env, "initial-go"):
            source = launch(go_env, request | {"options": {"model": "sonnet"}})
            origin = state / source.split("/")[-1]
            try:
                transcript = turn(go_bin, go_env, source, 0)
                native = await_value(lambda: disk(origin / "meta.json").get("conversation_id"))
                assert native == transcript.stem
            finally:
                kill(go_bin, go_env, source)
        birth = transcript.stat().st_dev, transcript.stat().st_ino
        original = {p.name: p.read_bytes() for p in origin.iterdir() if p.is_file()}
        meta = disk(origin / "meta.json")
        assert meta["cli_identity"]["path"] == str(claude)
        assert disk(origin / "native-writers-stopped.json")["writers_stopped"]
        version = cli(go_bin, go_env, "--version").decode().strip()
        if cutover:
            dist, key, companion = cutover
            install_bridge()
            if companion:
                target = tools / "swarm-remote"
                shutil.copyfile(companion, target)
                target.chmod(0o700)
            cli(rust_bin, go_env, "upgrade", "install", "--dist", dist, "--public-key", key,
                "--prefix", home / "rust", timeout=240)
            activate_rust()
            rust_bin = go_bin
        resume = request | {"options": {"resume_from": source}}
        with daemon(rust_bin, rust_env, "rust"):
            observation = origin / "observed-cli.json"
            held = observation.with_suffix(".held")
            observation.rename(held)
            try:
                launch(rust_env, resume, error="writer death is unproved")
            finally:
                held.rename(observation)
            launch(rust_env, resume | {"cwd":str(home)}, error="original checkout")
            launch(rust_env, resume | {"env":[entry for entry in request["env"] if not entry.startswith("ANTHROPIC_API_KEY=")]},
                   error="account")
            launch(rust_env, resume | {"options":{"resume_from":"wrong/" + source.split("/")[-1]}},
                   error="ordinary local source")
            successor = rust_resume_turn(resume, {source}, 1, transcript)
        successor_dir = state / "rust-v1" / successor.split("/")[-1]
        adoption = successor_dir / "claude-go-resume-observed.json"
        held = adoption.with_suffix(".held")
        adoption.rename(held)
        try:
            denied = run(rust_bin, rust_env, "daemon", "export-stopped-go")
            assert denied.returncode and b"confirmed native transcript adoption" in denied.stderr, denied
            configuration = successor_dir / "session.json"
            valid_config = disk(configuration)
            try:
                for value, reason in [(False, b"unqualified Rust rollback session"),
                                      (None, b"launch mode disagrees with writer stop proof")]:
                    rollback = valid_config["go_rollback"] | {"claude_resume": value, "cli_identity": None}
                    save(configuration, valid_config | {"claude_resume": value, "go_rollback": rollback})
                    denied = run(rust_bin, rust_env, "daemon", "export-stopped-go")
                    assert denied.returncode and reason in denied.stderr, denied
                    assert not (state / successor.split("/")[-1]).exists()
            finally:
                save(configuration, valid_config)
        finally:
            held.rename(adoption)
        saved_settings = disk(settings)
        save(settings, saved_settings | {"defaultMode": "plan"})
        try:
            denied = run(rust_bin, rust_env, "daemon", "export-stopped-go")
            assert denied.returncode and b"conversation, account or executable changed" in denied.stderr, denied
        finally:
            save(settings, saved_settings)
        assert not (state / successor.split("/")[-1]).exists()
        cli(rust_bin, rust_env, "daemon", "export-stopped-go")
        exported = disk(state / successor.split("/")[-1] / "meta.json")
        assert exported["cli_identity"] == meta["cli_identity"]
        assert exported["launch_options"] == meta["launch_options"]
        assert exported["conversation_id"] == native
        if cutover:
            rollback_go()
        elif bridge:
            install_bridge()
        restored_version = cli(go_bin, go_env, "--version").decode().strip()
        with daemon(go_bin, go_env, "restored-go"):
            restored = launch(go_env, request | {"options":{"resume_from":successor}})
            try:
                turn(go_bin, go_env, restored, 2, transcript)
                if bridge:
                    receipt = state / restored.split("/")[-1] / "claude-native-resume.json"
                    await_value(lambda: receipt.is_file())
            finally:
                kill(go_bin, go_env, restored)
        assert (transcript.stat().st_dev, transcript.stat().st_ino) == birth
        assert all((origin / name).read_bytes() == content for name, content in original.items())
        if cutover:
            activate_rust()
        # A roster cutover must preserve the stopped records and native transcript.
        records = [state / ident.split("/")[-1] for ident in (source, successor, restored)]
        before = {p: (p.stat().st_ino, p.read_bytes()) for folder in [*records, successor_dir]
                  for p in folder.iterdir() if p.is_file()}
        before[transcript] = (transcript.stat().st_ino, transcript.read_bytes())
        projected = json.loads(cli(rust_bin, rust_env, "daemon", "inspect-stopped-go"))
        assert projected["sessions"] == [{
            "id":restored.split("/")[-1], "provider":"claude",
            "resume":"requires_native_proof" if bridge else "requires_original_go_owner",
            "supersedes":sorted(ident.split("/")[-1] for ident in (source, successor)),
        }]
        with daemon(rust_bin, rust_env, "reentry-rust"):
            rows = {row["id"]: row for row in listed(rust_env)}
            assert set(rows) == {source, successor, restored}
            assert rows[restored]["supersedes"] == sorted([source, successor])
            for previous in (source, successor):
                assert rows[previous]["superseded_by"] == restored
            assert json.loads(cli(rust_bin, rust_env, "ls", "--json")) == [rows[restored]]
            for attempt in (source, successor) if bridge else (source, successor, restored):
                launch(rust_env, request | {"options":{"resume_from":attempt}},
                       error="Go resume lineage requires the original Go owner")
            if bridge:
                receipt = records[-1] / "claude-native-resume.json"
                original_receipt = receipt.read_bytes()
                receipt.rename(receipt.with_suffix(".held"))
                resumed_again = request | {"options":{"resume_from":restored}}
                try:
                    launch(rust_env, resumed_again, error="native transcript adoption is unproved")
                finally:
                    receipt.with_suffix(".held").rename(receipt)
                conflict = receipt.with_name("claude-native-resume-conflict.json")
                save(conflict, {})
                try:
                    launch(rust_env, resumed_again, error="native transcript adoption is unproved")
                finally:
                    conflict.unlink()
                moved = disk(receipt)
                save(receipt, moved | {"transcript": [*birth[:1], birth[1] + 1]})
                try:
                    launch(rust_env, resumed_again, error="resumed transcript or account changed")
                finally:
                    receipt.write_bytes(original_receipt)
                before[receipt] = (receipt.stat().st_ino, original_receipt)
                assert before == {p: (p.stat().st_ino, p.read_bytes()) for p in before}
                final = rust_resume_turn(resumed_again, {source, successor, restored}, 3, transcript)
                final_dir = state / "rust-v1" / final.split("/")[-1]
                proof = disk(final_dir / "claude-go-resume-observed.json")
                assert proof["conversation_id"] == native and proof["path"] == str(transcript), proof
        if bridge:
            before.pop(transcript)
            assert (transcript.stat().st_dev, transcript.stat().st_ino) == birth
            assert PROMPTS in model.turns
            print(f"PASS {version} → Rust → {restored_version} → Rust, four Claude 2.1.329 turns in one native conversation")
            if cutover:
                print("PASS one public launcher opened the original Go, managed Rust, restored Go, and second Rust daemons")
        else:
            print(f"PASS {version} → Rust → Go retained Claude 2.1.329 conversation, transcript inode and options")
            print("PASS final Rust roster admits the stopped chain while keeping native writer admission fenced")
        assert before == {p: (p.stat().st_ino, p.read_bytes()) for p in before}
    finally:
        model.shutdown()
        model.server_close()
        server.join(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("go", "rust", "claude"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--bridge", type=Path)
    parser.add_argument("--installed-dist", type=Path)
    parser.add_argument("--public-key", type=Path)
    parser.add_argument("--go-companion", type=Path)
    parser.add_argument("--scratch", type=Path)
    args = parser.parse_args()
    inputs = [path.resolve(strict=True) for path in (args.go, args.rust, args.claude)]
    bridge = args.bridge.resolve(strict=True) if args.bridge else None
    cutover = None
    if args.installed_dist or args.public_key or args.go_companion:
        if not all((args.installed_dist, args.public_key, bridge)):
            parser.error("installed cutover needs --installed-dist, --public-key and --bridge")
        cutover = tuple(path.resolve(strict=True) if path else None
                        for path in (args.installed_dist, args.public_key, args.go_companion))
    if args.scratch:
        verify(*inputs, args.scratch.resolve(strict=True), bridge, cutover)
    else:
        with tempfile.TemporaryDirectory(prefix="swarm-cold-claude-", dir="/tmp") as directory:
            verify(*inputs, Path(directory).resolve(), bridge, cutover)
