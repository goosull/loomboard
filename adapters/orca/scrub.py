import re

RULES = [
    (re.compile(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+"), "[email]"),
    (re.compile(r"(?i)\b(bearer|basic)\s+\S+"), r"\1 [secret]"),
    (re.compile(r"(?i)\b(password|passwd|secret|token|api[_-]?key|cookie)\b(\s*[:=]\s*)\S+"), r"\1\2[secret]"),
    (re.compile(r"\beyJ[\w-]+\.[\w-]+\.[\w-]+"), "[secret]"),
    (re.compile(r"\b(?:sk|pk|rk)-[\w-]{12,}|\bgh[pousr]_\w{16,}|\bxox[abposr]-[\w-]+|\bAKIA[0-9A-Z]{16}\b"), "[secret]"),
    (re.compile(r"(https?://[^\s?#]+)[?#]\S*"), r"\1"),
    (re.compile(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b"), "[id]"),
    (re.compile(r"\b(?=[\w-]*\d)(?=[\w-]*[A-Za-z])[\w-]{24,}\b"), "[secret]"),
    (re.compile(r"(?<![\w-])\+?\d(?:[ -]?\d){8,}(?![\w-])"), "[number]"),
]


def scrub(text, limit):
    if not text:
        return None
    for pattern, repl in RULES:
        text = pattern.sub(repl, text)
    return text if len(text) <= limit else text[: limit - 1] + "…"
