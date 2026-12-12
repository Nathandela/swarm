import hashlib
import json
import socket
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import rust_live_adoption as trial


class AdoptionControls(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    @patch("rust_live_adoption.fixtures.executable", return_value="/fixture/releases/A/swarm")
    @patch("rust_live_adoption.os.getpgid", side_effect=lambda pid: pid)
    @patch("rust_live_adoption.birth", side_effect=lambda pid: pid * 10)
    def test_thirty_distinct_workers_reject_missing_duplicate_or_replaced_owner(self, *_):
        self.assertEqual(trial.WORKERS, 30)
        shim = Path("/fixture/releases/A/swarm")
        holders = self.root / "install/holders"
        holders.mkdir(parents=True)
        ids = [f"ep-fixture/{i:024x}" for i in range(30)]
        rows = [{"id": sid, "status": {"Process": "running"}} for sid in ids]
        for i, sid in enumerate(ids):
            slot = self.root / "state/rust-v1" / sid.split("/")[1]
            slot.mkdir(parents=True)
            pid = 100 + i
            owner = dict(pid=pid, birth=pid*10, worker_pid=pid+30,
                         worker_birth=(pid+30)*10, token=str(i))
            (slot / "owner.json").write_text(json.dumps(owner))
            encoded = json.dumps(owner, separators=(",", ":")).encode()
            pin = dict(pid=pid, birth=pid*10, role="shim", slot="A",
                       worker=dict(id=slot.name, owner_sha256=hashlib.sha256(encoded).hexdigest(),
                                   token_sha256=hashlib.sha256(str(i).encode()).hexdigest()))
            (holders / f"{pid}-{pid*10}").write_text(json.dumps(pin))
            with socket.socket(socket.AF_UNIX) as sock:
                sock.bind(str(slot / "p"))
            (slot / "observation.json").write_text(json.dumps(dict(
                token=str(i), conversation_id=f"00000000-0000-4000-8000-{i:012d}")))
        before = trial.census(self.root, rows, ids, shim)
        self.assertEqual(before, trial.census(self.root, rows[::-1], ids, shim))
        for broken in (rows[1:], rows[1:] + [rows[1]]):
            with self.assertRaises(AssertionError):
                trial.census(self.root, broken, ids, shim)
        with self.assertRaises(AssertionError):
            trial.census(self.root, rows, ids, Path("/bin/cat"))
        (slot / "p").rename(slot / "prior")
        (slot / "p").touch()
        with self.assertRaises(AssertionError):
            trial.census(self.root, rows, ids, shim)
        (slot / "p").unlink()
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(str(slot / "p"))
        self.assertNotEqual(before, trial.census(self.root, rows, ids, shim))
        owner["worker_birth"] += 1
        (slot / "owner.json").write_text(json.dumps(owner))
        with self.assertRaises(AssertionError):
            trial.census(self.root, rows, ids, shim)

    def test_duplicate_input_and_replaced_pty_are_detected(self):
        expected = b"before-0\nafter-0\n"
        terminal = "55 /dev/pts/1 1\n"
        (self.root / "terminal").write_text(terminal * 2)
        (self.root / "received").write_bytes(expected)
        trial.check_terminal(self.root, 0, 55)
        with self.assertRaises(AssertionError):
            trial.check_terminal(self.root, 0, 56)
        with self.assertRaises(AssertionError):
            (self.root / "received").write_bytes(expected + b"after-0\n")
            trial.check_terminal(self.root, 0, 55)
        (self.root / "received").write_bytes(expected)
        with self.assertRaises(AssertionError):
            (self.root / "terminal").write_text(terminal + "55 /dev/pts/2 2\n")
            trial.check_terminal(self.root, 0, 55)


if __name__ == "__main__":
    unittest.main()
