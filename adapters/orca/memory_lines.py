import hashlib
import json
import sys


def lines(path):
    text = open(path, encoding="utf-8").read()
    if text.startswith("---\n"):
        text = text.split("\n---\n", 1)[1]
    for line in text.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            yield {"key": f"{path}:{hashlib.sha256(line.encode()).hexdigest()[:12]}", "path": path, "text": line}


if __name__ == "__main__":
    print(json.dumps([row for path in sys.argv[1:] for row in lines(path)], ensure_ascii=False, indent=1))
