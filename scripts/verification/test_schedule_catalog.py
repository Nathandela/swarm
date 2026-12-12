"""The scheduler and its Git setup must not inherit the operator's state."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import schedule_catalog as catalog


class Isolation(unittest.TestCase):
    def test_all_commands_use_disposable_paths(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            poison = dict(HOME="/operator", SWARM_DAEMON_SOCK="/live", SWARM_DAEMON_LOCK="/live",
                          GIT_DIR="/project", OPENAI_API_KEY="canary", PATH="/user/bin")
            stop = subprocess.CalledProcessError(1, "schedule")
            with patch.dict(os.environ, poison), patch.object(catalog.p, "guard", return_value=["guard"]), \
                    patch.object(subprocess, "run", side_effect=[None, None, stop]) as run:
                with self.assertRaises(subprocess.CalledProcessError):
                    catalog.verify(Path(__file__), root)
            self.assertEqual([call.args[0][:2] for call in run.call_args_list],
                             [["guard", "git"], ["guard", "git"], ["guard", root / "bin/swarm"]])
            for invocation in run.call_args_list:
                env = invocation.kwargs["env"]
                self.assertEqual(env["HOME"], str(root / "home"))
                self.assertEqual(env["SWARM_DAEMON_LOCK"], str(root / "d.lock"))
                self.assertEqual(env["SWARM_DAEMON_SOCK"], str(root / "d.sock"))
                self.assertEqual(invocation.kwargs["cwd"], root / "work")
                self.assertNotIn("OPENAI_API_KEY", env)
                self.assertNotIn("GIT_DIR", env)
                self.assertNotIn("/user/bin", env["PATH"])
                self.assertEqual(env["GIT_CONFIG_NOSYSTEM"], "1")
                self.assertGreater(invocation.kwargs["timeout"], 0)


if __name__ == "__main__":
    unittest.main()
