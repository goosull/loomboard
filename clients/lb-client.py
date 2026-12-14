#!/usr/bin/env python3
"""Loomboard client over a stdio MCP bridge (LOOMBOARD_BRIDGE: the bridge command; it reads its own token).

  preflight <words> [--scope s]   active decisions for the words and scope, one compact line each
  decisions-for <scope>           active decisions for a bot or project, plus global ones
"""
import datetime
import json
import os
import subprocess
import sys


class Bridge:
    def __init__(self, command):
        self.p = subprocess.Popen([command], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True)
        self.rid = 0
        self.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                "clientInfo": {"name": "lb-client", "version": "1"}})
        self.rpc("notifications/initialized", notify=True)

    def rpc(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.rid += 1
            msg["id"] = self.rid
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()
        if notify:
            return None
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise SystemExit("bridge closed")
            r = json.loads(line)
            if r.get("id") == self.rid:
                return r

    def call(self, name, args):
        r = self.rpc("tools/call", {"name": name, "arguments": args})
        if "error" in r:
            raise SystemExit(f"error: {name}: {r['error'].get('message')}")
        res = r.get("result", {})
        text = "".join(c.get("text", "") for c in res.get("content", []))
        if res.get("isError"):
            raise SystemExit(f"error: {name}: {text}")
        return text

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=5)


def lines(rows):
    for d in rows:
        day = datetime.datetime.fromtimestamp(d["created_at"], datetime.timezone.utc).strftime("%Y-%m-%d")
        print(f"{d['id']}\t{day}\t{d['text']}\t{d.get('source_url') or ''}")


def main():
    a = sys.argv[1:]
    if a[:1] == ["preflight"] and len(a) > 1:
        args = {}
        if "--scope" in a:
            i = a.index("--scope")
            args["scope"] = a[i + 1]
            a = a[:i] + a[i + 2:]
        args["q"] = " ".join(a[1:])
        tool = "preflight"
    elif a[:1] == ["decisions-for"] and len(a) == 2:
        tool, args = "decisions_for_scope", {"scope": a[1]}
    else:
        raise SystemExit(__doc__)
    b = Bridge(os.environ["LOOMBOARD_BRIDGE"])
    try:
        lines(json.loads(b.call(tool, args)))
    finally:
        b.close()


if __name__ == "__main__":
    main()
