import hashlib
import json
import sys
from pathlib import Path

from scrub import scrub


def lines(path):
    text = Path(path).read_text(encoding="utf-8")
    if text.startswith("---\n"):
        text = text.split("\n---\n", 1)[1]
    for line in text.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            yield {"key": f"{path}:{hashlib.sha256(line.encode()).hexdigest()[:12]}", "path": path, "text": scrub(line, 500)}


if __name__ == "__main__":
    print(json.dumps([row for path in sys.argv[1:] for row in lines(path)], ensure_ascii=False, indent=1))
