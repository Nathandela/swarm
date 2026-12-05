#!/usr/bin/env python3
"""Verify a private signed Mac launcher cutover through the installed CLI.

Feed the normal mode Go 0.29.31 and 0.29.32 fixture binaries and a loopback
0.29.32 archive signed by an external disposable fixture signer. The Go
binaries may add that signer's public key only through a build overlay.
Pass the independently signed Rust bundle and its fixture public key.

For the interruption mode, build a separate bridge with a test-only overlay
that supplies the existing beforeSwap callback in CutoverRust. As its only
behavior when SWARM_TEST_CUTOVER_INTERRUPT=before_exchange, send SIGKILL to
its own process and then wait without proceeding. Keep ordinary binaries free
of that substitution. To cover the committed case, inject the same signal
after exchangeGoLauncher has synced its directory with the after_exchange
flag instead. Pass the resulting executable as --fault-bridge.
"""
import argparse
import base64
from contextlib import contextmanager
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import tarfile
import tempfile
import threading
import time

GO_ARCHIVE = "swarm_0.29.32_darwin_all.tar.gz"


def digest(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verified_bootstrap(root, dist, key, openssl):
    checksums = dist / "checksums.txt"
    signature = root / "signature.raw"
    signature.write_bytes(base64.b64decode((dist / "checksums.txt.sig").read_bytes().strip(), validate=True))
    subprocess.run([openssl, "pkeyutl", "-verify", "-rawin", "-pubin", "-inkey", key,
                    "-in", checksums, "-sigfile", signature], stdout=subprocess.DEVNULL, check=True)
    sums = {name: sha for sha, name in (line.split("  ", 1) for line in checksums.read_text().splitlines())}
    archive, = (dist / name for name in sums if name.endswith("_darwin_all.tar.gz"))
    assert digest(archive) == sums[archive.name]
    executable = root / "authenticated-bootstrap"
    with tarfile.open(archive) as package, executable.open("xb") as target:
        shutil.copyfileobj(package.extractfile("swarm"), target)
    executable.chmod(0o700)
    return archive, executable


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_HEAD(self):
        assert self.path == "/releases/latest"
        self.send_response(302)
        self.send_header("Location", "/releases/tag/v0.29.32")
        self.end_headers()

    def do_GET(self):
        assert self.path.startswith("/releases/download/v0.29.32/")
        name = self.path.rsplit("/", 1)[-1]
        assert name in ("checksums.txt", "checksums.txt.sig", GO_ARCHIVE)
        data = self.server.release_fixture / name
        self.send_response(200)
        self.send_header("Content-Length", str(data.stat().st_size))
        self.end_headers()
        with data.open("rb") as stream:
            shutil.copyfileobj(stream, self.wfile)


@contextmanager
def feed(go_dist):
    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        server.release_fixture = go_dist
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            worker.join()


def run(root, env, executable, *args, code=0, diagnostic=None):
    p = subprocess.run([executable, *args], env=env, cwd=root, capture_output=True, text=True, timeout=240)
    assert p.returncode == code and (diagnostic is None or diagnostic in p.stderr), (
        executable, args, p.returncode, p.stdout, p.stderr)
    return p.stdout


def seed_canonical_state(launcher, env, root, state):
    with (root / "go-daemon.log").open("wb") as log:
        daemon = subprocess.Popen([launcher, "daemon"], env=env, cwd=root, stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(300):
                if (state / "daemon.sock").is_socket():
                    break
                assert daemon.poll() is None, (root / "go-daemon.log").read_text()
                time.sleep(0.05)
            else:
                raise AssertionError("ordinary Go daemon did not open its canonical socket")
            assert json.loads(run(root, env, launcher, "ls", "--json")) in ([], None)
        finally:
            daemon.terminate()
            daemon.wait(timeout=15)
    assert not (state / "daemon.sock").exists()
    assert (state / "daemon.lock").is_file()


def exercise(args):
    fixture = args.fault_bridge is not None
    with tempfile.TemporaryDirectory(prefix="asc-", dir="/private/tmp") as name:
        root = Path(name)
        bin_dir, state, stage, prefix = (root / part for part in ("bin", "state", "stage", "rust"))
        bin_dir.mkdir(mode=0o700)
        state.mkdir(mode=0o700)
        launcher = bin_dir / "swarm"
        companion = bin_dir / "swarm-remote"
        parked = bin_dir / ".swarm-go-rollback"
        initial = args.fault_bridge if fixture else args.reference
        original_remote = args.companion if fixture else args.reference_companion
        for source, dest in [(initial, launcher), (original_remote, companion)]:
            shutil.copyfile(source, dest)
            dest.chmod(0o700)
        env = {"HOME": str(root), "PATH": f"{bin_dir}:/usr/bin:/bin:/usr/sbin", "TMPDIR": str(root),
               "SWARM_DAEMON_STATE": str(state), "SWARM_DAEMON_SOCK": str(state / "daemon.sock"),
               "SWARM_DAEMON_LOCK": str(state / "daemon.lock"), "SWARM_DAEMON_LOG": str(state / "daemon.log")}
        if not fixture:
            assert run(root, env, launcher, "version").startswith("swarm 0.29.31 ")
            with feed(args.go_dist) as url:
                install_env = env | {"SWARM_UPGRADE_BASE_URL": url}
                assert json.loads(run(root, install_env, launcher, "upgrade", "--stage", "--json"))["outcome"] == "staged"
                run(root, install_env, launcher, "upgrade", "--activate", "--json")
            assert digest(launcher) == digest(args.bridge)
            assert digest(companion) == digest(args.companion)
        assert run(root, env, launcher, "version").startswith("swarm 0.29.32 ")
        go_image = [digest(launcher), digest(companion)]
        go_inode = launcher.stat().st_ino
        seed_canonical_state(launcher, env, root, state)
        archive, bootstrap = verified_bootstrap(root, args.dist, args.key, args.openssl)
        stage_result = json.loads(run(root, env, launcher, "upgrade", "--prepare-rust", "--dist", str(args.dist),
                                      "--stage-dir", str(stage), "--json"))
        assert stage_result["outcome"] == "staged" and stage_result["sha256"] == digest(archive)
        install = json.loads(run(root, env, bootstrap, "upgrade", "install", "--dist", str(stage),
                                 "--public-key", str(args.key), "--prefix", str(prefix), "--check-media"))
        assert install["sha256"] == digest(archive)
        activate = ["upgrade", "--activate-rust", "--dist", str(stage), "--rust-prefix", str(prefix), "--json"]
        resume = launcher
        if fixture:
            # The injected SIGKILL exists only in the separate overlay build.
            run(root, env | {"SWARM_TEST_CUTOVER_INTERRUPT": args.fault_point}, launcher, *activate,
                code=-signal.SIGKILL)
            assert not companion.exists()
            if args.fault_point == "before_exchange":
                assert launcher.stat().st_ino == go_inode
                assert parked.readlink() == prefix / "swarm"
                run(root, env, launcher, "ls", "--json", code=1, diagnostic="fenced")
            else:
                assert launcher.readlink() == prefix / "swarm" and parked.stat().st_ino == go_inode
                run(root, env, parked, "ls", "--json", code=1, diagnostic="parked")
                resume = parked
        switched = json.loads(run(root, env, resume, *activate))
        assert switched == {"outcome": "active", "launcher": str(launcher), "rollback_launcher": str(parked)}
        assert launcher.readlink() == prefix / "swarm" and parked.stat().st_ino == go_inode
        assert not companion.exists()
        rust_version = run(root, env, launcher, "version").strip()
        assert rust_version.startswith("swarm 0.1.0")
        assert digest(launcher.resolve()) == digest(bootstrap)
        run(root, env, parked, "ls", "--json", code=1, diagnostic="parked")
        run(root, env | {"SWARM_UPGRADE_BASE_URL": "http://127.0.0.1:1"}, parked, "upgrade",
            "--rollback-rust", "--rollback-rust=false", "--stage", code=2,
            diagnostic="usage: swarm upgrade --activate-rust")
        assert json.loads(run(root, env, parked, *activate)) == switched
        rollback = json.loads(run(root, env, parked, "upgrade", "--rollback-rust", "--json"))
        assert rollback == {"outcome": "rolled-back", "launcher": str(launcher)}
        assert not launcher.is_symlink() and launcher.stat().st_ino == go_inode
        assert [digest(launcher), digest(companion)] == go_image
        assert run(root, env, launcher, "version").startswith("swarm 0.29.32 ")
        run(root, env, prefix / "swarm", "ls", "--json", code=1, diagnostic="does not select")
        seed_canonical_state(launcher, env, root, state)
        return {"go_binary_sha256": go_image[0], "go_companion_sha256": go_image[1],
                "rust_archive_sha256": digest(archive), "rust_installed_sha256": digest(bootstrap),
                "normal_rust_version": rust_version, "staged_release_sha256": stage_result["sha256"],
                "original_go_inode_restored": True, "restored_go_owner_started": True,
                "retired_companion_absent_during_rust": True,
                "old_go_writer_refused_after_switch": True, "old_rust_writer_refused_after_rollback": True,
                "parked_go_upgrade_flag_reset_refused": True,
                "ordinary_go_update": not fixture,
                "sigkill_before_exchange_and_retry": fixture and args.fault_point == "before_exchange",
                "sigkill_after_exchange_and_retry": fixture and args.fault_point == "after_exchange"}


if __name__ == "__main__":
    cli = argparse.ArgumentParser()
    cli.add_argument("--dist", type=Path, required=True)
    cli.add_argument("--key", type=Path, required=True)
    cli.add_argument("--openssl", type=Path, required=True)
    cli.add_argument("--companion", type=Path, required=True)
    cli.add_argument("--go-dist", type=Path)
    cli.add_argument("--bridge", type=Path)
    cli.add_argument("--reference", type=Path)
    cli.add_argument("--reference-companion", type=Path)
    cli.add_argument("--fault-bridge", type=Path)
    cli.add_argument("--fault-point", choices=("before_exchange", "after_exchange"),
                     default="before_exchange")
    args = cli.parse_args()
    assert (platform.system(), platform.machine()) == ("Darwin", "arm64")
    if args.fault_bridge is None and any(value is None for value in
            (args.reference, args.reference_companion, args.go_dist, args.bridge)):
        cli.error("normal mode requires --reference, --reference-companion, --go-dist and --bridge")
    for name, value in vars(args).items():
        if isinstance(value, Path):
            setattr(args, name, value.resolve(strict=True))
    print(json.dumps(exercise(args), indent=2, sort_keys=True))
