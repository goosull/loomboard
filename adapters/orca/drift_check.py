#!/usr/bin/env python3
"""Compare Loomboard decisions that carry expected_state with real Orca automations.

Reports drift as JSON on stdout. With --apply, fixes drift only for decisions whose
status is exactly "active"; every command it runs is printed to stderr.
"""
import argparse, json, os, subprocess, sys, urllib.request


PAGE = 200  # the board's maximum page size (limit)


def get_json(url):
    with urllib.request.urlopen(url, timeout=30) as r:
        return json.load(r)


def read_pages(base):
    rows, offset = [], 0
    while True:
        page = get_json("%s/decisions?limit=%d&offset=%d" % (base, PAGE, offset))
        rows += page
        if len(page) < PAGE:
            return rows
        offset += PAGE


def fetch_decisions(base):
    """Returns (decisions with a non-null expected_state, problem or None).

    A problem means --apply must not run: a request failed, the server ignores limit
    (one-row probe returned more), or two full paged reads disagree on ids and statuses."""
    base, rows, problem = base.rstrip("/"), [], None
    try:
        if len(get_json(base + "/decisions?limit=1")) > 1:
            problem = "server ignores limit, so paging is unconfirmed"
        rows = read_pages(base)
        if problem is None:
            again = read_pages(base)
            if sorted((d.get("id"), d.get("status")) for d in rows) != sorted((d.get("id"), d.get("status")) for d in again):
                problem = "decisions changed between two reads"
    except (OSError, ValueError) as e:
        problem = str(e) or type(e).__name__  # never empty: None alone means success
    return [d for d in rows if d.get("expected_state") is not None], problem


def orca(args, env=None):
    cmd = ["orca", "automations"] + args + (["--environment", env] if env else [])
    return cmd


def list_automations(env=None):
    out = subprocess.run(orca(["list", "--json"], env), capture_output=True, text=True, check=True).stdout
    return json.loads(out)["result"]["automations"]


def invalid_reason(exp):
    if not isinstance(exp, dict):
        return "expected_state is not an object"
    if not isinstance(exp.get("automation"), str) or not exp["automation"]:
        return "automation must be a non-empty string"
    if exp.get("state") not in (None, "removed", "disabled", "enabled"):
        return "unknown state"
    if not isinstance(exp.get("cadence", ""), str):
        return "cadence must be a string"
    if not exp.get("state") and not exp.get("cadence"):
        return "needs state or cadence"


def targets(name, machines):
    return [(m, a) for m, autos in machines.items() for a in autos if name in (a.get("name"), a.get("id"))]


def compare(decision, machines):
    """machines: {machine: [automation, ...]}. Returns drift entries for one decision."""
    exp = decision["expected_state"]
    name, state, cadence = exp["automation"], exp.get("state"), exp.get("cadence")
    found = targets(name, machines)
    drift = []

    def add(machine, actual, auto=None, fix=None):
        if len(found) > 1:  # ambiguous target: report, never fix
            fix = None
        drift.append({"decision_id": decision["id"], "automation": name, "expected": exp,
                      "actual": actual, "machine": machine, "_auto": auto, "_fix": fix})

    if state == "removed":
        for m, a in found:
            add(m, "present", a, "remove")
    elif state == "disabled":
        for m, a in found:
            if a.get("enabled"):
                add(m, "enabled", a, "disable")
    elif state == "enabled":
        if not found:
            add("all", "absent")
        for m, a in found:
            if not a.get("enabled"):
                add(m, "disabled", a)
    if state != "removed" and cadence:
        for m, a in found:  # cadence without a state is report-only
            if (a.get("rrule") or "").lower() != cadence.lower():
                add(m, "cadence " + str(a.get("rrule")), a, "cadence" if state else None)
    return drift


def report(decisions, machines, page_error=None):
    drift, bad, invalid, valid = [], set(), [], []
    for d in decisions:
        why = invalid_reason(d["expected_state"])
        if why:
            invalid.append({"decision_id": d["id"], "reason": why})
            continue
        valid.append(d)
        found = compare(d, machines)
        drift += found
        if found:
            bad.add(d["id"])
    wanted = {}  # (machine, automation id) -> active decisions that target it, matching or not
    for d in valid:
        if d.get("status") == "active":
            for m, a in targets(d["expected_state"]["automation"], machines):
                wanted.setdefault((m, a.get("id")), []).append(d)
    conflicts = []
    for (m, aid), ds in wanted.items():
        exps = [d["expected_state"] for d in ds]
        if len({e.get("state") for e in exps if e.get("state")}) > 1 or \
                len({e["cadence"].lower() for e in exps if e.get("cadence")}) > 1:
            conflicts.append({"automation": aid, "machine": m, "decision_ids": sorted(d["id"] for d in ds)})
    for e in drift:
        if any(c["automation"] == (e["_auto"] or {}).get("id") and c["machine"] == e["machine"] for c in conflicts):
            e["_fix"] = None
    rep = {"checked": len(valid), "ok": len(valid) - len(bad), "drift": drift,
           "invalid": invalid, "conflicts": conflicts}
    if page_error is not None:
        rep["report_only"] = "could not confirm a complete, consistent read (%s); --apply is disabled" % page_error
    return rep


def fix_command(entry):
    fix, a = entry["_fix"], entry["_auto"]
    if fix == "remove":
        return ["remove", a["id"]]
    if fix == "disable":
        return ["edit", a["id"], "--disabled"]
    if fix == "cadence":
        return ["edit", a["id"], "--trigger", entry["expected"]["cadence"]]
    return None


def apply_fixes(rep, status_by_id, run=subprocess.run):
    applied = []
    if rep.get("report_only") is not None:
        return applied
    for e in rep["drift"]:
        args = fix_command(e) if status_by_id.get(e["decision_id"]) == "active" else None
        env = None if e["machine"] in ("local", "all") else e["machine"]
        if args:
            cmd = orca(args, env)
            print("+ " + " ".join(cmd), file=sys.stderr)
            run(cmd, check=True)
            applied.append(cmd)
    return applied


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--environment", action="append", default=[], help="another machine (repeatable)")
    p.add_argument("--apply", action="store_true", help="fix drift of active decisions (default: report only)")
    a = p.parse_args()
    decisions, page_error = fetch_decisions(os.environ["LOOMBOARD_URL"])
    machines = {"local": list_automations()}
    for env in a.environment:
        machines[env] = list_automations(env)
    rep = report(decisions, machines, page_error)
    try:
        rep["repeat_corrections_14d"] = get_json(os.environ["LOOMBOARD_URL"].rstrip("/") + "/decisions/corrections?days=14")["count"]
    except (OSError, ValueError, KeyError):
        rep["repeat_corrections_14d"] = None
    applied = apply_fixes(rep, {d["id"]: d.get("status") for d in decisions}) if a.apply else []
    for e in rep["drift"]:
        e.pop("_auto"), e.pop("_fix")
    if a.apply:
        rep["applied"] = applied
    json.dump(rep, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
