import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import collect

FIXTURE = json.loads((Path(__file__).parent / "fixtures/item.json").read_text())


class CollectTest(unittest.TestCase):
    def events(self, since=0):
        return collect.owner_events(FIXTURE["item"], FIXTURE["events"], since)

    def test_owner_text_only(self):
        found = self.events()
        self.assertEqual([e["event"] for e in found], ["e3", "e5"])
        self.assertEqual(found[0]["question"], "Ship on Monday or Friday?")
        self.assertEqual(found[0]["link"], "item:7#e3")

    def test_new_since(self):
        self.assertEqual([e["event"] for e in self.events(2500)], ["e5"])

    def test_seen_events_are_skipped_and_pin_since(self):
        found = self.events()
        seen = {"e3": 2100}
        self.assertEqual([e["event"] for e in collect.unseen(found, seen)], ["e5"])
        state = collect.advance({"since": 0, "seen": seen}, found, 9000)
        self.assertEqual(state["since"], 3000)
        self.assertEqual(state["seen"], {})

    def test_all_seen_moves_since_to_now(self):
        found = self.events()
        state = collect.advance({"since": 0, "seen": {"e3": 2100, "e5": 3100}}, found, 9000)
        self.assertEqual(state, {"since": 9000, "seen": {}})


if __name__ == "__main__":
    unittest.main()
