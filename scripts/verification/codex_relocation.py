#!/usr/bin/env python3
"""Exercise a real Codex thread after deleting its original checkout, offline."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

import macos_codex_fixture as macos
from live_go_shim import attach, connect, grid_text, snapshot
from native_fixture_sandbox import check_guards
from parity_codex import model_fixture
from stopped_go_state import await_value, daemon, disk, fixture_env, listed, owner

CAPS = ("attach", "owner-launch", "resume-relocate")
IDS = {
    "go": (macos.GO_ID, macos.RESUMED_GO_ID, "gocodexfixturecc", "gocodexfixturedd"),
    "rust": (macos.RUST_ID, "c0d3c02dc0d3c02dc0d3c02d", "c0d3c03dc0d3c03dc0d3c03d", "c0d3c04dc0d3c04dc0d3c04d"),
}
PROMPTS = ("Codex original checkout turn", "Codex relocated checkout turn", "Codex ordinary resumed turn", "Codex repeated ordinary resumed turn")


def birth(pid):
    if sys.platform == "darwin":
        return macos.process_birth(pid)
    return int(Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19])


def stopped(pid, initial):
    try:
        return birth(pid) != initial
    except FileNotFoundError:
        return True


def contexts(rollout):
    rows = rollout.read_bytes().splitlines()
    try:
        events = [json.loads(row) for row in rows]
    except json.JSONDecodeError as exc:
        if rows and exc.doc == rows[-1].decode():
            return []
        raise
    return [row["payload"] for row in events if row["type"] == "turn_context"]


def drift_native_configuration(config, ancestor):
    """Rewrite config.toml the way Codex does and leave a `.codex` file that holds no config."""
    rewritten = config.with_name(".config.toml.drift")
    rewritten.write_text(config.read_text() + "\n[notice]\nhide_rate_limit_model_nudge=true\n")
    rewritten.chmod(0o600)
    inode = config.stat().st_ino
    os.replace(rewritten, config)
    assert config.stat().st_ino != inode
    (ancestor / ".codex").touch(mode=0o600)


def reroute_native_configuration(config):
    """Point the fixture model provider at another endpoint: credential routing, not drift."""
    text = config.read_text()
    rerouted = text.replace('base_url="http://127.0.0.1:', 'base_url="http://127.0.0.2:', 1)
    assert rerouted != text
    config.write_text(rerouted)
    return text


MINIMUM_CODEX = (0, 172, 0)


def subscription_login(auth, account):
    """Write an offline ChatGPT login; the fixture provider never sends it anywhere."""
    claims = {"exp": 32503680000, "email": "fixture@example.invalid",
              "https://api.openai.com/auth": {"chatgpt_account_id": account, "chatgpt_plan_type": "pro"}}
    encode = lambda value: base64.urlsafe_b64encode(json.dumps(value).encode()).rstrip(b"=").decode()
    token = f'{encode({"alg": "none"})}.{encode(claims)}.fixture'
    auth.write_text(json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": "2999-01-01T00:00:00Z",
                                "tokens": {"id_token": token, "access_token": token, "refresh_token": "offline",
                                           "account_id": account}}))
    auth.chmod(0o600)


def verify_context(row, cwd):
    assert row["cwd"] == str(cwd), row.get("cwd")
    assert row["sandbox_policy"]["type"] in ("read-only", "workspace-write"), row.get("sandbox_policy")
    return row["sandbox_policy"]["type"]


def rehearse(binary, provider, implementation, root, subscription=False):
    tools, home, state, work, selected = (
        root / name for name in ("bin", "home", "state", "work", "selected")
    )
    for directory in (tools, home, state, work, selected, home / ".codex"):
        directory.mkdir(mode=0o700)
    vendor = tools / "codex"
    if sys.platform == "darwin":
        shutil.copy2(provider, vendor)
    else:
        vendor.symlink_to(provider)
    replies = {prompt: f"Offline Codex relocation reply {index}." for index, prompt in enumerate(PROMPTS, 1)}
    observed = []

    def answer(items):
        user = next((item for item in reversed(items) if item.get("role") == "user"), {})
        for position in user.get("content", []):
            text = position.get("text")
            if text in replies:
                observed.append(text)
                return replies[text]
        return None

    model, _ = model_fixture(root, False, answer_for_input=answer)
    config = home / ".codex/config.toml"
    settings = config.read_text().replace('sandbox_mode="read-only"', 'sandbox_mode="workspace-write"', 1)
    config.write_text(settings + f'\n[projects."{selected}"]\ntrust_level="trusted"\n')
    if subscription:
        subscription_login(home / ".codex/auth.json", "subscription-before")
        # A ChatGPT login enables remote plugins and apps, which wait on chatgpt.com offline.
        config.write_text(config.read_text() + "\n[features]\nplugins=false\napps=false\n")
    env = fixture_env(root, state, tools) | {"TERM": "xterm-256color"}
    guard = None

    def state_for(identifier):
        if implementation == "rust":
            return state / "rust-v1" / identifier.split("/")[-1]
        return state / identifier.split("/")[-1]

    def request(cwd, resume=None, relocate=False):
        options = {"resume_from": resume} if resume else {"sandbox": "read-only"}
        if relocate:
            options["resume_relocate"] = "true"
        return owner(env, {"op": "launch", "launch": {
            "agent": "codex", "cwd": str(cwd), "name": "Codex relocation fixture",
            "rows": 30, "cols": 100, "options": options,
        }}, caps=CAPS, timeout=55)

    def conversation(directory):
        path = directory / ("observation.json" if implementation == "rust" else "meta.json")
        return await_value(lambda: disk(path).get("conversation_id"))

    def turn(identifier, prompt):
        await_value(lambda: "OpenAI Codex" in "\n".join(snapshot(env, identifier)["lines"]))
        with connect(env) as connection:
            _, grid = attach(connection, identifier)
            assert "OpenAI Codex" in grid_text(grid)
            send = connection[0]
            send(3, prompt.encode())
            time.sleep(.3)
            send(3, b"\r")
            await_value(lambda: prompt in observed)
            await_value(lambda: replies[prompt] in "\n".join(snapshot(env, identifier)["lines"]))

    def drain(identifier):
        directory = state_for(identifier)
        if implementation == "rust":
            native = disk(directory / "owner.json")
            with socket.socket(socket.AF_UNIX) as probe:
                probe.connect(str(directory / "b"))
                if sys.platform == "darwin":
                    backend, uid = macos.socket_peer(probe)
                else:
                    backend, uid, _ = struct.unpack("3i", probe.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                assert uid == os.geteuid()
            identities = [(pid, birth(pid)) for pid in (native["pid"], native["worker_pid"], backend)]
        else:
            meta = disk(directory / "meta.json")
            native = disk(directory / "native-process.json")
            identities = [(meta["shim_pid"], meta["shim_start_time"]), (native["pid"], native["start_time"]),
                          (native["backend_pid"], native["backend_start_time"])]
        assert owner(env, {"op": "kill", "session_id": identifier})["op"] == "ok"
        await_value(lambda: all(stopped(pid, start) for pid, start in identities))

    def launch_turn(cwd, index, resume=None, relocate=False):
        result = request(cwd, resume, relocate)
        assert result["op"] == "launch", result
        active = result["session"]["id"]
        try:
            assert Path(result["session"]["cwd"]) == cwd, result
            turn(active, PROMPTS[index])
            return active, conversation(state_for(active))
        finally:
            drain(active)

    try:
        check_guards(root, [model.server_port])
        if sys.platform == "darwin":
            parents = [state / name for name in IDS[implementation]]
            endpoints = [p / "codex.sock" for p in parents] if implementation == "go" else [
                state / "rust-v1" / name / "b" for name in IDS[implementation]]
            guard = macos.Guard(root, state, model.server_port, False, endpoints=endpoints)
            binary = guard.wrap(binary, implementation)
            vendor = guard.wrap(vendor, "version-probe")
        reported = subprocess.check_output([vendor, "--version"], env=env).strip()
        name, _, version = reported.decode().partition(" ")
        assert name == "codex-cli" and tuple(map(int, version.split("."))) >= MINIMUM_CODEX, reported
        env["SWARM_FIXTURE_SESSION_ID"] = IDS[implementation][0]
        with daemon(binary, env, root / "source.log"):
            original, thread = launch_turn(work, 0)
        rollout, = (home / ".codex/sessions").rglob(f"*-{thread}.jsonl")
        prefix = rollout.read_bytes()
        identity = rollout.stat().st_dev, rollout.stat().st_ino
        contexts_seen = [verify_context(contexts(rollout)[-1], work)]
        if implementation == "rust":
            assert contexts_seen == ["read-only"], contexts_seen
        work.rename(root / "preserved-original")
        assert not work.exists()

        env["SWARM_FIXTURE_SESSION_ID"] = IDS[implementation][1]
        with daemon(binary, env, root / "relocated.log"):
            authority_refused = None
            replacement_refused = None
            if implementation == "rust":
                auth = home / ".codex/auth.json"
                saved = auth.read_bytes()
                before = [row["id"] for row in listed(env)]
                try:
                    auth.write_text(json.dumps({"auth_mode": "apikey", "OPENAI_API_KEY": "changed-offline"}))
                    rejected = request(selected, original, True)
                    assert rejected["op"] == "error" and "authority" in rejected.get("error", "").lower(), rejected
                    assert [row["id"] for row in listed(env)] == before
                    assert rollout.read_bytes() == prefix and observed == [PROMPTS[0]]
                    authority_refused = True
                finally:
                    auth.write_bytes(saved)
                observation = state_for(original) / "observation.json"
                saved_observation = observation.read_bytes()
                prior = json.loads(saved_observation)
                assert prior["rollout"]["identity"][1] == identity[1]
                backup = rollout.with_suffix(".original")
                rollout.rename(backup)
                try:
                    shutil.copy2(backup, rollout)
                    rejected = request(selected, original, True)
                    assert rejected["op"] == "error" and "observed worker" in rejected["error"], rejected
                    del prior["rollout"]
                    observation.write_text(json.dumps(prior))
                    rejected = request(selected, original, True)
                    assert rejected["op"] == "error" and "original rollout proof" in rejected["error"], rejected
                    assert [row["id"] for row in listed(env)] == before
                    assert rollout.read_bytes() == prefix and observed == [PROMPTS[0]]
                    replacement_refused = True
                finally:
                    observation.write_bytes(saved_observation)
                    backup.replace(rollout)
            moved, moved_thread = launch_turn(selected, 1, original, True)
            assert moved_thread == thread
        contexts_seen.append(verify_context(contexts(rollout)[-1], selected))
        sessions = [original, moved]
        drift_accepted = None
        account_accepted = None
        routing_refused = None
        if implementation == "rust":
            env["SWARM_FIXTURE_SESSION_ID"] = IDS[implementation][2]
            saved = reroute_native_configuration(config)
            try:
                with daemon(binary, env, root / "rerouted.log"):
                    before = [row["id"] for row in listed(env)]
                    rejected = request(selected, sessions[-1])
                    assert rejected["op"] == "error" and "authority" in rejected.get("error", "").lower(), rejected
                    assert [row["id"] for row in listed(env)] == before
                    assert observed == list(PROMPTS[:2]), observed
                    routing_refused = True
                assert f'daemon: resume refused for "{sessions[-1]}":' in (root / "rerouted.log").read_text()
            finally:
                config.write_text(saved)
            drift_native_configuration(config, root)
            if subscription:
                subscription_login(home / ".codex/auth.json", "subscription-after")
        for index in (2, 3):
            env["SWARM_FIXTURE_SESSION_ID"] = IDS[implementation][index]
            log = root / f"ordinary-resume-{index}.log"
            with daemon(binary, env, log):
                resumed, resumed_thread = launch_turn(selected, index, sessions[-1])
                assert resumed_thread == thread and resumed not in sessions
                sessions.append(resumed)
            contexts_seen.append(verify_context(contexts(rollout)[-1], selected))
            if implementation == "rust" and index == 2:
                drift_accepted = next((line for line in log.read_text().splitlines()
                                       if "resume accepted native configuration drift" in line), None)
                assert drift_accepted, log.read_text()
                if subscription:
                    account_accepted = next((line for line in log.read_text().splitlines()
                                             if "resume accepted native account change" in line), None)
                    assert account_accepted, log.read_text()
        if implementation == "rust":
            assert contexts_seen == ["read-only"] * len(PROMPTS), contexts_seen
        assert list((home / ".codex/sessions").rglob("*.jsonl")) == [rollout]
        assert (rollout.stat().st_dev, rollout.stat().st_ino) == identity
        assert rollout.read_bytes().startswith(prefix)
        assert observed == list(PROMPTS), observed
        return {"implementation": implementation, "platform": sys.platform, "architecture": os.uname().machine,
                "codex": version, "same_native_thread": True, "same_rollout_file": True,
                "original_rollout_prefix_sha256": hashlib.sha256(prefix).hexdigest(),
                "changed_authority_refused": authority_refused,
                "replacement_rollout_refused": replacement_refused, "inputs": len(observed),
                "configuration_drift_accepted": drift_accepted,
                "subscription_account_change_accepted": account_accepted,
                "credential_routing_refused": routing_refused,
                "turn_context_checkout": ["original", "selected", "selected", "selected"],
                "turn_context_sandbox": contexts_seen}
    finally:
        model.shutdown()
        model.server_close()
        if guard:
            guard.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--provider", type=Path, required=True)
    parser.add_argument("--implementation", choices=IDS, required=True)
    parser.add_argument("--subscription", action="store_true",
                        help="log in to ChatGPT and change account before the ordinary resume")
    args = parser.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="cx-", dir=Path("/tmp").resolve()) as root:
        print(json.dumps(rehearse(args.binary.resolve(), args.provider.resolve(),
                                 args.implementation, Path(root), args.subscription), sort_keys=True))


if __name__ == "__main__":
    main()
