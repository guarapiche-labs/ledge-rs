#!/usr/bin/env python3
"""Summarize a `cargo llvm-cov` JSON export as Markdown, per crate and per file (#316).

    cargo llvm-cov report --json --summary-only --output-path target/llvm-cov/summary.json
    python3 tools/coverage/summary.py target/llvm-cov/summary.json [--files N]

Prints a table of line, function and region coverage per workspace crate,
then the N least-covered files (by lines; all of them with `--files 0`) in a
collapsed section. CI appends it to the job summary. There is no threshold:
the numbers are measured first, and a floor is decided later (#316).
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

METRICS = ("lines", "functions", "regions")
CRATE = re.compile(r"(?:^|/)crates/([^/]+)/")


@dataclass
class Count:
    covered: int = 0
    count: int = 0

    def add(self, covered: int, count: int) -> None:
        self.covered += covered
        self.count += count

    @property
    def percent(self) -> float | None:
        return 100.0 * self.covered / self.count if self.count else None


@dataclass
class Totals:
    counts: dict[str, Count] = field(default_factory=lambda: {m: Count() for m in METRICS})

    def add(self, summary: dict) -> None:
        for m in METRICS:
            s = summary.get(m, {})
            self.counts[m].add(int(s.get("covered", 0)), int(s.get("count", 0)))


def crate_of(filename: str) -> str | None:
    """The workspace crate a source file belongs to, or None (dependencies, std)."""
    m = CRATE.search(filename.replace("\\", "/"))
    return m.group(1) if m else None


def relative(filename: str) -> str:
    """`crates/...` for workspace files, the name unchanged otherwise."""
    f = filename.replace("\\", "/")
    i = f.find("crates/")
    return f[i:] if i >= 0 else f


def pct(c: Count) -> str:
    p = c.percent
    return "n/a" if p is None else f"{p:.1f}%"


def summarize(export: dict, files: int = 25) -> str:
    crates: dict[str, Totals] = {}
    rows: list[tuple[str, Totals]] = []
    total = Totals()
    for data in export.get("data", []):
        for f in data.get("files", []):
            name = crate_of(f.get("filename", ""))
            if name is None:
                continue
            t = Totals()
            t.add(f.get("summary", {}))
            rows.append((relative(f["filename"]), t))
            crates.setdefault(name, Totals()).add(f.get("summary", {}))
            total.add(f.get("summary", {}))

    out = ["### Test coverage", "", "| Crate | Lines | Functions | Regions |", "| --- | ---: | ---: | ---: |"]
    for name in sorted(crates):
        c = crates[name].counts
        out.append(f"| `{name}` | {pct(c['lines'])} | {pct(c['functions'])} | {pct(c['regions'])} |")
    c = total.counts
    out.append(f"| **all** | **{pct(c['lines'])}** | **{pct(c['functions'])}** | **{pct(c['regions'])}** |")

    rows.sort(key=lambda r: (r[1].counts["lines"].percent or 0.0, -r[1].counts["lines"].count, r[0]))
    shown = rows if files == 0 else rows[:files]
    title = "Every file" if files == 0 or files >= len(rows) else f"The {len(shown)} least-covered files"
    out += ["", f"<details><summary>{title}, by line coverage</summary>", ""]
    out += ["| File | Lines | Covered / total |", "| --- | ---: | ---: |"]
    for path, t in shown:
        lines = t.counts["lines"]
        out.append(f"| `{path}` | {pct(lines)} | {lines.covered} / {lines.count} |")
    out += ["", "</details>", ""]
    return "\n".join(out)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("export", type=Path, help="cargo llvm-cov --json --summary-only output")
    ap.add_argument("--files", type=int, default=25, help="least-covered files to list (0: all)")
    args = ap.parse_args(argv)
    sys.stdout.write(summarize(json.loads(args.export.read_text()), args.files))
    return 0


if __name__ == "__main__":
    sys.exit(main())
