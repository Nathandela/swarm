#!/usr/bin/env python3
"""Qualify PTY recovery through a disposable installation from a signed release."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

import test_board as board

p = board.p


def run(dist, archive, key, evidence, bootstrap=None):
    root = Path(tempfile.mkdtemp(prefix="pi-", dir=Path(tempfile.gettempdir()).resolve()))
    child = driver = None
    previous = {}
    try:
        for name in ("bin", "tmp", "home", "work", "runtime", "effects", "state"):
            (root / name).mkdir(mode=0o700)
        for name in ("installed_board.py", "test_board.py", "swarm-parity", "claude"):
            target = root / "bin" / name
            shutil.copyfile(board.HERE / name, target)
            target.chmod(0o700)
        (root / "bin/driver").symlink_to("swarm-parity")
        guard = p.guard(root)
        expected_archive = p.hash_file(dist / archive)
        if bootstrap is None:
            installer = board.HERE.parents[1] / "release-rust.py"
            subprocess.run([sys.executable, installer, "verify", dist, archive, "--public-key", key,
                            "--prefix", root / "install", "--managed"], check=True, timeout=90)
        else:
            result = subprocess.check_output(
                [*guard, bootstrap, "upgrade", "install", "--dist", dist, "--public-key", key,
                 "--prefix", root / "install", "--check-media"],
                cwd=root / "work", env=p.environment(root), timeout=240)
            installed = json.loads(result)
            assert installed["outcome"] == "installed" and installed["archive"] == archive, installed
            assert installed["sha256"] == expected_archive, installed
        launcher = root / "install/swarm"
        before = time.monotonic()
        image = p.hash_file(launcher.resolve(strict=True))
        media = subprocess.run([*guard, launcher, "release-check-media"], cwd=root / "work", env=p.environment(root),
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, check=True, timeout=90)
        assert not media.stdout
        media_seconds = time.monotonic() - before
        p.table()
        command = [*guard, sys.executable, root / "bin/installed_board.py", "_inside", root]
        child = subprocess.Popen(command, cwd=root / "work", env=p.environment(root), start_new_session=True)
        driver = (child.pid, p.generation(child.pid))
        until = time.monotonic() + 40
        while child.poll() is None:
            p.owned(root, driver, previous)
            if time.monotonic() >= until:
                raise RuntimeError("installed PTY witness timed out")
            time.sleep(0.05)
        if child.returncode:
            raise RuntimeError(f"installed PTY witness exited {child.returncode}")
        receipt = json.loads((root / "receipt.json").read_bytes())
        receipt["archive_sha256"] = expected_archive
        if bootstrap is not None:
            receipt["bootstrap_sha256"] = p.hash_file(bootstrap)
    finally:
        cleanup = p.reap(root, driver, previous)
        if cleanup["remaining"]:
            raise RuntimeError(f"fixture cleanup has survivors in {root}: {cleanup}")
        if child is not None:
            child.wait(timeout=2)
        shutil.rmtree(root)
    assert receipt["binary_sha256"] == image
    receipt["media_self_check"] = "passed"
    receipt["media_check_seconds"] = media_seconds
    receipt["cleanup"] = cleanup
    p.write_json(evidence, receipt, replace=False)
    print(f"installed managed PTY recovery passed; receipt {evidence}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["_inside"]:
        root = Path(sys.argv[2])
        p.write_json(root / "receipt.json", board.witness(root, managed=root / "install"), replace=False)
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("--dist", required=True, type=Path)
        parser.add_argument("--archive", required=True)
        parser.add_argument("--public-key", required=True, type=Path)
        parser.add_argument("--evidence", required=True, type=Path)
        parser.add_argument("--bootstrap", type=Path, help="Rust binary providing upgrade install")
        opts = parser.parse_args()
        run(opts.dist.resolve(), opts.archive, opts.public_key.resolve(), opts.evidence.resolve(),
            opts.bootstrap.resolve(strict=True) if opts.bootstrap else None)
