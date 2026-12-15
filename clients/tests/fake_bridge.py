#!/usr/bin/env python3
import json
import os
import sys
import time

ROWS = {"preflight": [{"id": 2, "text": "Ship on Monday", "source_url": "item:7#e3", "created_at": 86400}],
        "decisions_for_scope": []}
if os.environ.get("FAKE_BRIDGE_MODE") == "silent":
    time.sleep(30)
if os.environ.get("FAKE_BRIDGE_MODE") == "exit":
    sys.exit(1)
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    result = {}
    if msg["method"] == "tools/call":
        with open(os.environ["FAKE_BRIDGE_LOG"], "a") as f:
            f.write(json.dumps(msg["params"]) + "\n")
        result = {"content": [{"type": "text", "text": json.dumps(ROWS[msg["params"]["name"]])}]}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
