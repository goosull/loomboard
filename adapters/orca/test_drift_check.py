import json, os, sys, unittest
from unittest import mock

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

    def fetch(self, serve):
        """Run fetch_decisions against serve(limit, offset) -> list; returns (rows, problem, urls)."""
        urls = []

        class R:
            def __init__(self, body): self.body = body
            def __enter__(self): return self
            def __exit__(self, *a): pass
            def read(self): return json.dumps(self.body).encode()

        def urlopen(u, timeout):
            urls.append(u)
            q = dict(kv.split("=") for kv in u.split("?")[1].split("&")) if "?" in u else {}
            return R(serve(int(q.get("limit", 50)), int(q.get("offset", 0))))

        with mock.patch.object(dc.urllib.request, "urlopen", urlopen):
            rows, problem = dc.fetch_decisions("http://x/")
        return rows, problem, urls

    @staticmethod
    def table(n, status="active"):
        return [{"id": i, "status": status, "expected_state": {} if i == 3 else None if i % 2 else {"automation": "a"}}
                for i in range(n)]

    def test_consistent_reads_allow_apply(self):
        data = self.table(dc.PAGE + 2)
        rows, problem, urls = self.fetch(lambda limit, off: data[off:off + limit])
        self.assertIsNone(problem)
        self.assertEqual(urls[0], "http://x/decisions?limit=1")
        self.assertEqual(urls[1:3], ["http://x/decisions?limit=200&offset=0", "http://x/decisions?limit=200&offset=200"])
        self.assertEqual(len(urls), 1 + 2 * 2)  # probe plus two full reads
        # null dropped, but {} kept (id 3)
        self.assertEqual(sorted(d["id"] for d in rows), sorted(set(range(0, 202, 2)) | {3}))
        self.assertNotIn("report_only", dc.report(rows, {"local": []}, problem))

    def test_server_ignoring_limit_is_report_only(self):
        data = self.table(50)
        rows, problem, _ = self.fetch(lambda limit, off: data)  # old server: always 50 rows
        self.assertIn("ignores limit", problem)
        self.assertIn("report_only", dc.report(rows, {"local": []}, problem))

    def test_reads_that_differ_are_report_only(self):
        reads = []

        def serve(limit, off):
            if limit == 200 and off == 0:
                reads.append(1)
            return self.table(5, "active" if len(reads) < 2 else "superseded")[off:off + limit]

        rows, problem, _ = self.fetch(serve)
        self.assertIn("changed between two reads", problem)
        self.assertIn("report_only", dc.report(rows, {"local": []}, problem))

    def test_messageless_error_on_verification_read_blocks_apply(self):
        decs = [{"id": 1, "status": "active", "expected_state": {"automation": "nightly", "state": "removed"}}]
        calls = []

        def urlopen(u, timeout):
            calls.append(u)
            if len(calls) > 2:  # probe, first read, then the verification read fails with OSError()
                raise OSError()
            return type("R", (), {"__enter__": lambda s: s, "__exit__": lambda s, *a: None,
                                  "read": lambda s: json.dumps(decs if "offset" in u else decs[:1]).encode()})()

        with mock.patch.object(dc.urllib.request, "urlopen", urlopen):
            rows, problem = dc.fetch_decisions("http://x")
        self.assertEqual((len(rows), problem), (1, "OSError"))
        rep = dc.report(rows, {"local": LOCAL}, problem)
        self.assertIn("report_only", rep)
        self.assertEqual(len(rep["drift"]), 1)
        self.assertEqual(dc.apply_fixes(rep, {1: "active"}, run=lambda c, check: self.fail("ran")), [])

    def test_failed_request_forces_report_only(self):
        def boom(u, timeout): raise OSError("down")
        with mock.patch.object(dc.urllib.request, "urlopen", boom):
            self.assertEqual(dc.fetch_decisions("http://x"), ([], "down"))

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
