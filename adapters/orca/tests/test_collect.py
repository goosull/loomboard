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

    def run_capture(self, memory):
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(out), \
                mock.patch.object(collect, "collect", lambda since: self.events()):
            collect.main(["--days", "1"])
            paths = []
            for name, text in memory.items():
                path = Path(tmp) / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
                paths.append(str(path))
            print(json.dumps([row for p in paths for row in memory_lines.lines(p)]))
        return out.getvalue()

    def test_owner_answers_to_asks_only(self):
        found = self.events()
        self.assertEqual([e["event"] for e in found], ["e3", "e6"])
        self.assertEqual(found[0], {"event": "e3", "at": 2000, "link": "item:7#e3", "picked": ["Monday"], "text": "Monday, always."})

    def test_new_since(self):
        self.assertEqual([e["event"] for e in self.events(2500)], ["e6"])

    def test_seen_events_are_skipped_and_pin_since(self):
        found = self.events()
        seen = {"e3": 2100}
        self.assertEqual([e["event"] for e in collect.unseen(found, seen)], ["e6"])
        state = collect.advance({"since": 0, "seen": seen}, found, 9000)
        self.assertEqual(state, {"since": 3500, "seen": {}})

    def test_all_seen_moves_since_to_now(self):
        found = self.events()
        state = collect.advance({"since": 0, "seen": {"e3": 2100, "e6": 3600}}, found, 9000)
        self.assertEqual(state, {"since": 9000, "seen": {}})

    def test_secrets_and_emails_are_masked(self):
        out = self.run_capture({"MEMORY.md": "- 2026-01-02 Owner rule: token: s3cretVALUE123, ask ops@example.com\n"})
        self.assertNotIn("s3cretVALUE123", out)
        self.assertNotIn("ops@example.com", out)
        self.assertEqual(out.count("token: [secret]"), 2)

    def test_support_note_is_not_captured(self):
        note = 'Support note: member Jane Roe sent "open sesame purple monkey".\n'
        out = self.run_capture({"MEMORY.md": note, "memory/topic.md": "Owner rule: " + note})
        self.assertNotIn("Jane Roe", out)
        self.assertNotIn("open sesame", out)
        self.assertNotIn("Pick a release day", out)
        self.assertNotIn('"path"', out)


if __name__ == "__main__":
    unittest.main()
