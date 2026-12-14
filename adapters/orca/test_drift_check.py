import os, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import drift_check as dc

DECISIONS = [
    {"id": 1, "status": "active", "expected_state": {"automation": "nightly", "state": "removed"}},
    {"id": 2, "status": "active", "expected_state": {"automation": "sync", "state": "enabled", "cadence": "FREQ=DAILY"}},
    {"id": 3, "status": "waiting-on:bot", "expected_state": {"automation": "old", "state": "disabled"}},
    {"id": 4, "status": "active", "expected_state": {"automation": "ok-one", "state": "enabled"}},
]
LOCAL = [{"id": "a1", "name": "nightly", "enabled": True, "rrule": "FREQ=DAILY"},
         {"id": "a2", "name": "sync", "enabled": True, "rrule": "freq=weekly"},
         {"id": "a4", "name": "ok-one", "enabled": True, "rrule": None}]
REMOTE = [{"id": "b3", "name": "old", "enabled": True, "rrule": None}]


class DriftTest(unittest.TestCase):
    def test_report_and_apply(self):
        rep = dc.report(DECISIONS, {"local": LOCAL, "box": REMOTE})
        self.assertEqual((rep["checked"], rep["ok"]), (4, 1))
        got = [(e["decision_id"], e["actual"], e["machine"]) for e in rep["drift"]]
        self.assertEqual(got, [(1, "present", "local"), (2, "cadence freq=weekly", "local"), (3, "enabled", "box")])
        ran = []
        applied = dc.apply_fixes(rep, {d["id"]: d["status"] for d in DECISIONS}, run=lambda c, check: ran.append(c))
        self.assertEqual(ran, applied)  # decision 3 is waiting-on: never applied
        self.assertEqual(ran, [["orca", "automations", "remove", "a1"],
                               ["orca", "automations", "edit", "a2", "--trigger", "FREQ=DAILY"]])


if __name__ == "__main__":
    unittest.main()
