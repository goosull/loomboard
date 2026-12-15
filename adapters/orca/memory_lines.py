import hashlib
import json
import re
import sys
from pathlib import Path

from scrub import scrub

MARKER = re.compile(r"^(?:[-*]\s*)?(?:\d{4}-\d{2}-\d{2}\s+)?(?:\[P\d\]\s*)?owner (?:rule|decision)\s*:\s*(.+)$", re.IGNORECASE)


def lines(path):
    if Path(path).name != "MEMORY.md":
        return
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        m = MARKER.match(line.strip())
        if m:
            yield {"key": f"memory:{hashlib.sha256(line.strip().encode()).hexdigest()[:12]}", "text": scrub(m.group(1), 500)}


if __name__ == "__main__":
    print(json.dumps([row for path in sys.argv[1:] for row in lines(path)], ensure_ascii=False, indent=1))
