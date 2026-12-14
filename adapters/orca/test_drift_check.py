import json, os, sys, unittest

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

    def test_fetch_reads_every_page(self):
        urls, pages = [], [list(range(dc.PAGE)), [dc.PAGE, dc.PAGE + 1]]

        class R:
            def __enter__(self): return self
            def __exit__(self, *a): pass
            def read(self): return json.dumps(
                [{"id": i, "expected_state": {} if i == 3 else None if i % 2 else {"automation": "a"}} for i in pages.pop(0)]
            ).encode()

        orig = dc.urllib.request.urlopen
        dc.urllib.request.urlopen = lambda u, timeout: urls.append(u) or R()
        try:
            rows, err = dc.fetch_decisions("http://x/")
        finally:
            dc.urllib.request.urlopen = orig
        self.assertEqual(urls, ["http://x/decisions?limit=200&offset=0", "http://x/decisions?limit=200&offset=200"])
        self.assertIsNone(err)
        # ids 0..201 across both pages: odd ids are null (dropped), except 3 which is {} (kept)
        self.assertEqual(sorted(d["id"] for d in rows), sorted(set(range(0, 202, 2)) | {3}))

    def test_failed_page_forces_report_only(self):
        def boom(u, timeout): raise OSError("down")
        orig = dc.urllib.request.urlopen
        dc.urllib.request.urlopen = boom
        try:
            rows, err = dc.fetch_decisions("http://x")
        finally:
            dc.urllib.request.urlopen = orig
        self.assertEqual((rows, err), ([], "down"))

    def test_ambiguous_and_conflicting_targets_are_not_applied(self):
        dup = {"id": "z1", "name": "dup", "enabled": True, "rrule": None}
        machines = {"local": [dup, dict(dup, id="z2")], "box": [dict(dup, id="z3")]}
        decs = [{"id": 10, "status": "active", "expected_state": {"automation": "dup", "state": "removed"}},
                {"id": 11, "status": "active", "expected_state": {"automation": "x", "state": "removed"}},
                {"id": 12, "status": "active", "expected_state": {"automation": "x", "state": "enabled"}}]
        machines["local"].append({"id": "x1", "name": "x", "enabled": True})
        rep = dc.report(decs, machines)
        self.assertEqual(rep["conflicts"], [{"automation": "x1", "machine": "local", "decision_ids": [11, 12]}])
        self.assertEqual(len(rep["drift"]), 4)
        ran = []
        self.assertEqual(dc.apply_fixes(rep, {10: "active", 11: "active", 12: "active"},
                                        run=lambda c, check: ran.append(c)), [])

    def test_invalid_expected_state_and_cadence_only(self):
        bad = [{"foo": 1}, {"automation": 5, "state": "removed"}, {"automation": "a", "state": "gone"},
               "text", {"automation": "a"}]
        decs = [{"id": i, "status": "active", "expected_state": b} for i, b in enumerate(bad)]
        decs.append({"id": 9, "status": "active", "expected_state": {"automation": "sync", "cadence": "FREQ=DAILY"}})
        rep = dc.report(decs, {"local": LOCAL})
        self.assertEqual([i["decision_id"] for i in rep["invalid"]], [0, 1, 2, 3, 4])
        self.assertEqual((rep["checked"], len(rep["drift"])), (1, 1))  # cadence drift reported
        ran = []
        self.assertEqual(dc.apply_fixes(rep, {9: "active"}, run=lambda c, check: ran.append(c)), [])

    def test_conflict_by_target_and_page_error_report_only(self):
        autos = {"local": [{"id": "e1", "name": "keep", "enabled": True, "rrule": None}]}
        decs = [{"id": 20, "status": "active", "expected_state": {"automation": "keep", "state": "enabled"}},
                {"id": 21, "status": "active", "expected_state": {"automation": "e1", "state": "removed"}}]
        rep = dc.report(decs, autos)
        self.assertEqual(rep["conflicts"], [{"automation": "e1", "machine": "local", "decision_ids": [20, 21]}])
        status = {20: "active", 21: "active"}
        self.assertEqual(dc.apply_fixes(rep, status, run=lambda c, check: self.fail("ran")), [])
        rep = dc.report(decs[1:], autos, page_error="down")  # no conflict, but a page failed
        self.assertIn("report_only", rep)
        self.assertEqual(len(rep["drift"]), 1)
        self.assertEqual(dc.apply_fixes(rep, status, run=lambda c, check: self.fail("ran")), [])


if __name__ == "__main__":
    unittest.main()
