import json
import subprocess
import sys
import time
from pathlib import Path

from scrub import scrub_prose

STATE = Path.home() / ".local/state/loomboard-orca-adapter/state.json"


def orca(*args):
    out = subprocess.run(["orca", *args, "--json"], capture_output=True, text=True, check=True).stdout
    return json.loads(out)["result"]


def local_bots():
    return [b["name"] for b in orca("bot", "list")["bots"] if "server" not in b]


def active_items(bot, since):
    cursor = []
    while True:
        page = orca("bot", "item", "list", "--bot", bot, "--all", "--limit", "100", *cursor)
        items = [i for i in page["items"] if i["lastActivityAt"] >= since]
        yield from items
        if len(items) < len(page["items"]) or not page.get("nextCursor"):
            return
        cursor = ["--cursor", page["nextCursor"]]


def picks(ask, text):
    questions = ask.get("questions", [])
    lines = [line.strip() for line in text.strip().splitlines() if line.strip()]
    if not questions or len(lines) != len(questions):
        return None
    found = []
    for q, line in zip(questions, lines, strict=True):
        labels = [(o.get("label") or "").strip() for o in q.get("options", [])]
        if line not in labels:
            return None
        picked = scrub_prose(line, 120)
        if [scrub_prose(label, 120) for label in labels].count(picked) > 1:
            return None
        found.append({"question": scrub_prose(q.get("prompt"), 300), "picked": picked})
    return found


def owner_events(item, events, since):
    by_id = {e["id"]: e for e in events}
    found = []
    for e in events:
        data = e["data"]
        ask = by_id.get(data.get("answers"), {}).get("data", {}).get("ask")
        if e["actor"]["kind"] != "owner" or not ask or data.get("skipped") or not data.get("text") or e["at"] < since:
            continue
        chosen = picks(ask, data["text"])
        if chosen:
            found.append({"event": e["id"], "at": e["at"], "link": f"item:{item['number']}#{e['id']}", "picks": chosen})
    return found


def collect(since):
    found = {}
    for bot in local_bots():
        for item in active_items(bot, since):
            for e in owner_events(item, orca("bot", "item", "show", item["uid"])["events"], since):
                found[e["event"]] = e
    return sorted(found.values(), key=lambda e: e["at"])


def unseen(events, seen):
    return [e for e in events if e["event"] not in seen]


def advance(state, events, now):
    pending = unseen(events, state["seen"])
    since = min([e["at"] for e in pending], default=now)
    return {"since": since, "seen": {k: at for k, at in state["seen"].items() if at >= since}}


def load():
    return json.loads(STATE.read_text()) if STATE.exists() else None


def save(state):
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps(state))


def main(args):
    now = int(time.time() * 1000)
    if args[:1] == ["--days"]:
        print(json.dumps(collect(now - int(args[1]) * 86400000), ensure_ascii=False, indent=1))
        return 0
    state = load()
    if state is None:
        save({"since": now, "seen": {}})
        return 1
    if args[:1] == ["--ack"]:
        state["seen"].update({event: now for event in args[1:]})
        save(state)
        return 0
    events = collect(state["since"])
    save(advance(state, events, now))
    pending = unseen(events, state["seen"])
    if not pending:
        return 1
    print(json.dumps(pending, ensure_ascii=False, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
