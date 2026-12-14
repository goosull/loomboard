#!/usr/bin/env python3
"""Compare Loomboard decisions that carry expected_state with real Orca automations.

Reports drift as JSON on stdout. With --apply, fixes drift only for decisions whose
status is exactly "active"; every command it runs is printed to stderr.
"""
import argparse, json, os, subprocess, sys, urllib.request


def fetch_decisions(base):
    with urllib.request.urlopen(base.rstrip("/") + "/decisions", timeout=30) as r:
        return [d for d in json.load(r) if d.get("expected_state")]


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


def compare(decision, machines):
    """machines: {machine: [automation, ...]}. Returns drift entries for one decision."""
    exp = decision["expected_state"]
    name, state, cadence = exp["automation"], exp.get("state"), exp.get("cadence")
    found = [(m, a) for m, autos in machines.items() for a in autos if name in (a.get("name"), a.get("id"))]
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


def report(decisions, machines):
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
    wanted = {}
    for d in valid:
        if d.get("status") == "active":
            e = d["expected_state"]
            wanted.setdefault(e["automation"], {}).setdefault(
                (e.get("state"), (e.get("cadence") or "").lower()), []).append(d["id"])
    conflicts = [{"automation": n, "decision_ids": sorted(i for ids in w.values() for i in ids)}
                 for n, w in wanted.items() if len(w) > 1]
    for e in drift:
        if any(c["automation"] == e["automation"] for c in conflicts):
            e["_fix"] = None
    return {"checked": len(valid), "ok": len(valid) - len(bad), "drift": drift,
            "invalid": invalid, "conflicts": conflicts}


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
    decisions = fetch_decisions(os.environ["LOOMBOARD_URL"])
    machines = {"local": list_automations()}
    for env in a.environment:
        machines[env] = list_automations(env)
    rep = report(decisions, machines)
    applied = apply_fixes(rep, {d["id"]: d.get("status") for d in decisions}) if a.apply else []
    for e in rep["drift"]:
        e.pop("_auto"), e.pop("_fix")
    if a.apply:
        rep["applied"] = applied
    json.dump(rep, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
