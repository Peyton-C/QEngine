"""Read QEngine assignments as data, including older quoted values."""
from pathlib import Path
import re
import sys


def assignments(text):
    for line in text.split("\n"):
        lhs, sep, raw = line.partition("=")
        if not sep or lhs.lstrip().startswith("#"):
            continue
        key = re.sub(r"^export\s+", "", lhs.strip())
        if len(raw) >= 2 and raw[0] in "\"'" and raw[-1] == raw[0]:
            value = raw[1:-1]
        else:
            value = re.sub(r"\\(.)", r"\1", raw)
        yield key, value


def encode(value):
    if any(c in value for c in "\0\n\r"):
        raise ValueError("Invalid instance path")
    return "".join(c if c.isalnum() or c in "/._-:" else "\\" + c for c in value)


if __name__ == "__main__":
    values = dict(assignments(Path(sys.argv[1]).read_text()))
    if sys.argv[2] not in values:
        sys.exit(1)
    print(values[sys.argv[2]])
