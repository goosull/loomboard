#!/usr/bin/env python3
"""Loomboard client over a stdio MCP bridge (LOOMBOARD_BRIDGE: the bridge command; it reads its own token).
On any ledger failure it prints nothing, one note on stderr, and exits 0. LOOMBOARD_TIMEOUT: seconds, default 5.

  preflight <words> [--scope s]   active decisions for the words and scope, one compact line each
  decisions-for <scope>           active decisions for a bot or project, plus global ones
"""
import datetime
import json
import os
import select
import subprocess
import sys
import time


class Unavailable(Exception):
    pass


class Bridge:
    def __init__(self, command, timeout):
        self.deadline = time.monotonic() + timeout
        self.buf = b""
        self.p = subprocess.Popen([command], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.rid = 0
        try:
            self.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                    "clientInfo": {"name": "lb-client", "version": "1"}})
            self.rpc("notifications/initialized", notify=True)
        except BaseException:
            self.close()
            raise

    def readline(self):
        while b"\n" not in self.buf:
            left = self.deadline - time.monotonic()
            if left <= 0 or not select.select([self.p.stdout], [], [], left)[0]:
                raise Unavailable("timeout")
            chunk = os.read(self.p.stdout.fileno(), 65536)
            if not chunk:
                raise Unavailable("bridge closed")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\n", 1)
        return line

    def rpc(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.rid += 1
            msg["id"] = self.rid
        self.p.stdin.write((json.dumps(msg) + "\n").encode())
        self.p.stdin.flush()
        if notify:
            return None
        while True:
            r = json.loads(self.readline())
            if r.get("id") == self.rid:
                return r

    def call(self, name, args):
        r = self.rpc("tools/call", {"name": name, "arguments": args})
        if "error" in r:
            raise Unavailable(f"{name}: {r['error'].get('message')}")
        res = r.get("result", {})
        text = "".join(c.get("text", "") for c in res.get("content", []))
        if res.get("isError"):
            raise Unavailable(f"{name}: {text}")
        return text

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=1)
        except (OSError, subprocess.TimeoutExpired):
            self.p.kill()
            self.p.wait()


def lines(rows):
    for d in rows:
        day = datetime.datetime.fromtimestamp(d["created_at"], datetime.UTC).strftime("%Y-%m-%d")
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
    try:
        rows = lookup(tool, args)
    except (KeyError, OSError, ValueError, Unavailable) as e:
        print(f"lb-client: ledger unavailable ({type(e).__name__}: {e}), no decisions shown", file=sys.stderr)
        return
    lines(rows)


def lookup(tool, args):
    b = Bridge(os.environ["LOOMBOARD_BRIDGE"], float(os.environ.get("LOOMBOARD_TIMEOUT", "5")))
    try:
        return json.loads(b.call(tool, args))
    finally:
        b.close()


if __name__ == "__main__":
    main()
