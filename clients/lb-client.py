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
        self.p = subprocess.Popen([command], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, bufsize=0)
        os.set_blocking(self.p.stdin.fileno(), False)
        self.rid = 0

    def wait(self, read):
        left = self.deadline - time.monotonic()
        ready = select.select([self.p.stdout] if read else [], [] if read else [self.p.stdin], [], max(left, 0))
        if left <= 0 or not any(ready):
            raise Unavailable

    def write(self, data):
        while data:
            self.wait(read=False)
            try:
                data = data[os.write(self.p.stdin.fileno(), data):]
            except BlockingIOError:
                continue

    def readline(self):
        while b"\n" not in self.buf:
            self.wait(read=True)
            chunk = os.read(self.p.stdout.fileno(), 65536)
            if not chunk:
                raise Unavailable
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
        self.write((json.dumps(msg) + "\n").encode())
        if notify:
            return None
        while True:
            r = json.loads(self.readline())
            if isinstance(r, dict) and r.get("id") == self.rid:
                return r

    def call(self, name, args):
        self.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                "clientInfo": {"name": "lb-client", "version": "1"}})
        self.rpc("notifications/initialized", notify=True)
        res = self.rpc("tools/call", {"name": name, "arguments": args}).get("result")
        if not isinstance(res, dict) or res.get("isError"):
            raise Unavailable
        return "".join(c.get("text", "") for c in res.get("content", []))

    def close(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=1)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait()


def line(d):
    if not isinstance(d["id"], int) or not isinstance(d["created_at"], int) or not isinstance(d["text"], str):
        raise TypeError
    source = d.get("source_url") or ""
    if not isinstance(source, str):
        raise TypeError
    day = datetime.datetime.fromtimestamp(d["created_at"], datetime.UTC).strftime("%Y-%m-%d")
    return f"{d['id']}\t{day}\t{d['text']}\t{source}\n"


def lookup(tool, args):
    b = Bridge(os.environ["LOOMBOARD_BRIDGE"], float(os.environ.get("LOOMBOARD_TIMEOUT", "5")))
    try:
        rows = json.loads(b.call(tool, args))
    finally:
        b.close()
    if not isinstance(rows, list):
        raise TypeError
    return "".join(line(d) for d in rows)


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
        out = lookup(tool, args)
    except (AttributeError, KeyError, OSError, OverflowError, TypeError, ValueError, Unavailable):
        print("lb-client: ledger unavailable, no decisions shown", file=sys.stderr)
        return
    sys.stdout.write(out)


if __name__ == "__main__":
    main()
