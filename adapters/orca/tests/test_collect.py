import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import collect
import memory_lines

FIXTURE = json.loads((Path(__file__).parent / "fixtures/item.json").read_text())


class CollectTest(unittest.TestCase):
    def events(self, since=0):
        return collect.owner_events(FIXTURE["item"], FIXTURE["events"], since)

    def test_owner_text_only(self):
        found = self.events()
        self.assertEqual([e["event"] for e in found], ["e3", "e5", "e6"])
        self.assertEqual(found[0]["question"], "Ship on Monday or Friday?")
        self.assertEqual(found[0]["link"], "item:7#e3")

    def test_new_since(self):
        self.assertEqual([e["event"] for e in self.events(2500)], ["e5", "e6"])

    def test_seen_events_are_skipped_and_pin_since(self):
        found = self.events()
        seen = {"e3": 2100}
        self.assertEqual([e["event"] for e in collect.unseen(found, seen)], ["e5", "e6"])
        state = collect.advance({"since": 0, "seen": seen}, found, 9000)
        self.assertEqual(state["since"], 3000)
        self.assertEqual(state["seen"], {})

    def test_all_seen_moves_since_to_now(self):
        found = self.events()
        state = collect.advance({"since": 0, "seen": {"e3": 2100, "e5": 3100, "e6": 3600}}, found, 9000)
        self.assertEqual(state, {"since": 9000, "seen": {}})


    def test_secrets_and_emails_do_not_reach_stdout(self):
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(out), \
                mock.patch.object(collect, "collect", lambda since: self.events()):
            collect.main(["--days", "1"])
            note = Path(tmp) / "rules.md"
            note.write_text("# Rules\nUse token: s3cretVALUE123 and mail ops@example.com\n")
            print(json.dumps(list(memory_lines.lines(str(note)))))
        self.assertNotIn("s3cretVALUE123", out.getvalue())
        self.assertNotIn("ops@example.com", out.getvalue())
        self.assertIn("token: [secret]", out.getvalue())

if __name__ == "__main__":
    unittest.main()
