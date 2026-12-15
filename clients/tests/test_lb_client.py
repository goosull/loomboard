import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).parent
CLIENT = HERE.parent / "lb-client.py"


class ClientTest(unittest.TestCase):
    def run_client(self, *args, **extra):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "calls"
            env = {**os.environ, "LOOMBOARD_BRIDGE": str(HERE / "fake_bridge.py"), "FAKE_BRIDGE_LOG": str(log), **extra}
            out = subprocess.run([sys.executable, str(CLIENT), *args], env=env, capture_output=True, text=True, check=False, timeout=60)
            calls = log.read_text().splitlines() if log.exists() else []
            return out, [json.loads(line) for line in calls]

    def test_preflight(self):
        out, calls = self.run_client("preflight", "release", "day", "--scope", "bot-a")
        self.assertEqual(out.returncode, 0)
        self.assertEqual(out.stdout, "2\t1970-01-02\tShip on Monday\titem:7#e3\n")
        self.assertEqual(calls, [{"name": "preflight", "arguments": {"scope": "bot-a", "q": "release day"}}])

    def test_decisions_for_empty(self):
        out, calls = self.run_client("decisions-for", "bot-a")
        self.assertEqual((out.returncode, out.stdout), (0, ""))
        self.assertEqual(calls, [{"name": "decisions_for_scope", "arguments": {"scope": "bot-a"}}])


    def assert_fails_open(self, mode, *words):
        start = time.monotonic()
        out, calls = self.run_client("preflight", "release", *words, FAKE_BRIDGE_MODE=mode, LOOMBOARD_TIMEOUT="1")
        self.assertLess(time.monotonic() - start, 10)
        self.assertEqual((out.returncode, out.stdout), (0, ""))
        self.assertEqual(out.stderr, "lb-client: ledger unavailable, no decisions shown\n")
        return calls

    def test_exited_bridge_fails_open(self):
        self.assert_fails_open("exit")

    def test_silent_bridge_fails_open(self):
        self.assert_fails_open("silent")

    def test_bridge_that_stops_reading_fails_open(self):
        self.assert_fails_open("deaf", *["x" * 1000] * 300)

    def test_null_result_fails_open(self):
        self.assertEqual(len(self.assert_fails_open("null")), 1)

    def test_invalid_row_prints_nothing(self):
        self.assertEqual(len(self.assert_fails_open("badrow")), 1)

if __name__ == "__main__":
    unittest.main()
