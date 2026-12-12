#!/usr/bin/env python3
"""Exercise ordinary provider admission with synthetic banners and no provider work."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from parity_ipc import p

# Successful version admission reaches this later refusal without reserving a worker.
ADMITTED = "worktree: cwd is not a git repository"
# Ordinary launch floors only. Native, manager and scheduled roles have distinct gates.
PROVIDERS = {
    "claude": ("{} (Claude Code)", "2.0.0", "1.99.99", "2.1.346", "Claude Code"),
    "codex": ("codex-cli {}", "0.100.0", "0.99.99", "0.177.3", "Codex CLI"),
    "agy": ("{}", "1.1.0", "1.0.99", "1.5.26", "Antigravity CLI"),
    "hermes": ("Hermes Agent v{}", "0.20.6", "0.20.5", "0.22.5", "Hermes Agent"),
    "opencode": ("{}", "1.19.3", "1.19.2", "1.20.0", "OpenCode"),
}

FIXTURE = """#!/bin/sh
set -eu
if [ -n "${OPENAI_API_KEY:-}${ANTHROPIC_API_KEY:-}" ]; then touch leaked-secret; exit 98; fi
case "$1" in
  --help) exit 0 ;;
  --version) echo probe >> probes ;;
  *) touch unexpected-launch; exit 99 ;;
esac
case "$(cat mode)" in
  timeout) exec sleep 30 ;;
  retry) echo normal > mode; exec sleep 30 ;;
  replace) cp "$0" "$0.next"; mv "$0.next" "$0" ;;
esac
cat banner
"""


def verify(candidate, root):
    for name in ("bin", "home", "runtime", "tmp", "work", "state"):
        (root / name).mkdir(mode=0o700)
    binary = root / "bin/swarm"
    shutil.copyfile(candidate, binary)
    binary.chmod(0o700)
    for name in PROVIDERS:
        provider = root / "bin" / name
        provider.write_text(FIXTURE)
        provider.chmod(0o700)

    work = root / "work"
    guard = p.guard(root)
    env = dict(p.environment(root), OPENAI_API_KEY="synthetic", ANTHROPIC_API_KEY="synthetic")
    cmd = [*guard, binary]
    options = dict(env=env, cwd=work, stdin=subprocess.DEVNULL)

    def probe(name, version, expected, mode="normal"):
        (work / "banner").write_text(PROVIDERS[name][0].format(version) + "\n")
        (work / "mode").write_text(mode)
        (work / "probes").write_text("")
        result = subprocess.run([*cmd, "spawn", "--cli", name, "--dir", work, "--worktree",
                                 "--prompt", "offline"], **options, text=True, capture_output=True, timeout=20)
        assert not (work / "leaked-secret").exists()
        assert result.returncode == 1 and expected in result.stderr, (name, version, mode, result.stderr)
        attempts = 2 if mode in ("retry", "timeout") else 1
        assert (work / "probes").read_text() == "probe\n" * attempts, (name, version, mode)
        assert not (work / "unexpected-launch").exists()
        assert json.loads(subprocess.check_output([*cmd, "ls", "--json"], **options, timeout=10)) == []

    p.table()
    with subprocess.Popen([*cmd, "daemon"], **options) as daemon:
        try:
            p.wait_for(lambda: Path(env["SWARM_DAEMON_SOCK"]).exists(), "isolated owner")
            for name, (_, floor, below, later, error) in PROVIDERS.items():
                probe(name, floor, ADMITTED)
                probe(name, below, error)
                probe(name, later, ADMITTED)
                probe(name, floor + "-rc.1", error)
                probe(name, "broken", error)
                print(name, floor, below, later, "synthetic admission passed", p.hash_file(root / "bin" / name))
            probe("codex", "0.100.0", "provider command timed out", "timeout")
            probe("codex", "0.100.0", ADMITTED, "retry")
            probe("codex", "0.100.0", "provider executable changed", "replace")
            print("PASS bounded retry, replacement and empty roster", p.hash_file(binary))
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                raise


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("provider verification requires Python assertions")
    candidate = p.binary_path(sys.argv[1])
    root = Path(tempfile.mkdtemp(prefix="pv-", dir=Path("/tmp").resolve()))
    try:
        verify(candidate, root)
    finally:
        if p.reap(root, None, {})["remaining"]:
            raise RuntimeError(f"fixture processes survived cleanup at {root}")
        shutil.rmtree(root)
