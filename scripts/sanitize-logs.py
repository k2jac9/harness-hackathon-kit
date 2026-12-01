#!/usr/bin/env python3
"""Best-effort secret redaction helper. Not a security guarantee.

Use only on a copy of a dedicated competition-session log. Always inspect the
result manually. Do not feed proprietary or sensitive logs into this script.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

PATTERNS = [
    (re.compile(r"(?i)(authorization\s*:\s*bearer\s+)[^\s,;]+"), r"\1[REDACTED]"),
    (re.compile(r"(?i)(api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|password)(\s*[=:]\s*)[^\s,;\"']+"), r"\1\2[REDACTED]"),
    (re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b"), "[REDACTED_GITHUB_TOKEN]"),
    (re.compile(r"\bsk-[A-Za-z0-9_-]{20,}\b"), "[REDACTED_API_KEY]"),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), "[REDACTED_AWS_ACCESS_KEY]"),
]

def main() -> int:
    if len(sys.argv) != 3:
        print(f"Usage: {Path(sys.argv[0]).name} INPUT_LOG OUTPUT_LOG", file=sys.stderr)
        return 2

    source, destination = map(Path, sys.argv[1:])
    if not source.is_file():
        print(f"Input file not found: {source}", file=sys.stderr)
        return 2
    if source.resolve() == destination.resolve():
        print("Refusing to overwrite the input file.", file=sys.stderr)
        return 2

    text = source.read_text(encoding="utf-8", errors="replace")
    for pattern, replacement in PATTERNS:
        text = pattern.sub(replacement, text)

    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(text, encoding="utf-8")
    print(f"Wrote best-effort redacted copy to {destination}")
    print("WARNING: Redaction is incomplete by design. Manually inspect every line before sharing.")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
