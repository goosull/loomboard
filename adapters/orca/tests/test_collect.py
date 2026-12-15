import contextlib
import io
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import collect

FIXTURE = json.loads((Path(__file__).parent / "fixtures/item.json").read_text())


class CollectTest(unittest.TestCase):
    def events(self, since=0, events=FIXTURE["events"]):
        return collect.owner_events(FIXTURE["item"], events, since)

    def test_exact_label_picks_only(self):
        found = self.events()
        self.assertEqual([e["event"] for e in found], ["e3", "e9"])
        self.assertEqual(found[0], {"event": "e3", "at": 2000, "link": "item:7#e3", "picks": [{"question": "Ship on Monday or Friday?", "picked": "Monday"}]})
        self.assertEqual([p["picked"] for p in found[1]["picks"]], ["Yes", "Later"])

    def test_free_text_answer_is_not_captured(self):
        by_id = {e["id"]: e for e in FIXTURE["events"]}
        self.assertEqual(self.events(events=[by_id["e2"], by_id["e6"]]), [])

    def test_label_names_are_masked_and_ambiguous_picks_skipped(self):
        ask = {"questions": [{"prompt": "Refund?", "options": [{"label": "Refund member Jane Roe"}, {"label": "No refund"}]}]}
        self.assertEqual(collect.picks(ask, "Refund member Jane Roe"), [{"question": "Refund?", "picked": "Refund member [name]"}])
        ask["questions"][0]["options"][1]["label"] = "Refund member John Doe"
        self.assertIsNone(collect.picks(ask, "Refund member Jane Roe"))

    def test_new_since(self):
        self.assertEqual([e["event"] for e in self.events(2500)], ["e9"])

    def test_seen_events_are_skipped_and_pin_since(self):
        found = self.events()
        seen = {"e3": 2100}
        self.assertEqual([e["event"] for e in collect.unseen(found, seen)], ["e9"])
        state = collect.advance({"since": 0, "seen": seen}, found, 9000)
        self.assertEqual(state, {"since": 3800, "seen": {}})

    def test_all_seen_moves_since_to_now(self):
        found = self.events()
        state = collect.advance({"since": 0, "seen": {"e3": 2100, "e9": 3900}}, found, 9000)
        self.assertEqual(state, {"since": 9000, "seen": {}})

    def test_question_drops_member_name_and_secrets(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), mock.patch.object(collect, "collect", lambda since: self.events()):
            collect.main(["--days", "1"])
        out = out.getvalue()
        self.assertIn("Reset the password?", out)
        for leak in ("Jane", "Roe", "open sesame", "s3cretVALUE123", "ops@example.com", "Pick a release day", "Not Monday"):
            self.assertNotIn(leak, out)


if __name__ == "__main__":
    unittest.main()
