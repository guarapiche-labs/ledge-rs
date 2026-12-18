#!/usr/bin/env python3
"""Mark proposed ADRs as accepted (run by .github/workflows/adr-accept.yml).

    accept.py --approver NAME --pr N [--date YYYY-MM-DD] FILE...

For each ADR file (docs/adr/NNNN-*.md) whose status line reads
``- **Status:** Proposed...``, the status becomes
``- **Status:** Accepted (DATE, NAME; #N)``, and the ADR's row in
docs/adr/README.md changes from ``Proposed`` to ``Accepted``. Other files
are ignored. Prints the files it changed; exit code 0 either way.
"""

from __future__ import annotations

import argparse
import datetime as dt
import re
import sys
from pathlib import Path

STATUS = re.compile(r"^- \*\*Status:\*\* Proposed\b.*$", re.MULTILINE)
ADR_NAME = re.compile(r"^(\d{4})-[a-z0-9-]+\.md$")


def accept_adr(text: str, approver: str, pr: int, date: str) -> str | None:
    """The ADR text with its status accepted, or None if it isn't Proposed."""
    if not STATUS.search(text):
        return None
    return STATUS.sub(f"- **Status:** Accepted ({date}, {approver}; #{pr})", text, count=1)


def accept_index(text: str, number: str) -> str:
    """README table: the row of ADR `number` from Proposed to Accepted."""
    row = re.compile(rf"^(\| \[{number}\]\([^)]*\) \|.*\| )Proposed( \|)$", re.MULTILINE)
    return row.sub(r"\1Accepted\2", text, count=1)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--approver", required=True)
    ap.add_argument("--pr", type=int, required=True)
    ap.add_argument("--date", default=dt.date.today().isoformat())
    ap.add_argument("files", nargs="*")
    a = ap.parse_args(argv)

    changed: list[str] = []
    for f in a.files:
        p = Path(f)
        m = ADR_NAME.match(p.name)
        if not m or p.parent.name != "adr" or not p.exists():
            continue
        new = accept_adr(p.read_text(), a.approver, a.pr, a.date)
        if new is None:
            continue
        p.write_text(new)
        changed.append(str(p))
        index = p.parent / "README.md"
        if index.exists():
            before = index.read_text()
            after = accept_index(before, m.group(1))
            if after != before:
                index.write_text(after)
                if str(index) not in changed:
                    changed.append(str(index))
    for c in changed:
        print(c)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
