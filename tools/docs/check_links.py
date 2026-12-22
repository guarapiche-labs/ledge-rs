"""Fail on relative links that leave the docs site (#71).

Pages in `docs/` are read on GitHub and on the site built from `docs/`
(zensical.toml). A relative link to a file outside `docs/` (`../CLEAN_ROOM.md`,
`../deploy/…`), or to a page the site leaves out (`exclude_docs`), works on
GitHub but is a dead link on the site; Zensical only checks links between
pages. Use an absolute https://github.com/guarapiche-labs/ledge-rs/blob/main/…
URL for those.

    python3 tools/docs/check_links.py
"""

from __future__ import annotations

import fnmatch
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LINK = re.compile(r"\]\(([^)\s]+)\)")
FENCE = re.compile(r"^```.*?^```", re.M | re.S)


def main() -> int:
    project = tomllib.loads((ROOT / "zensical.toml").read_text())["project"]
    docs = ROOT / project.get("docs_dir", "docs")
    excluded = [p.strip() for p in project.get("exclude_docs", "").splitlines() if p.strip()]

    def left_out(rel: str) -> bool:
        return any(
            fnmatch.fnmatch(rel, p.rstrip("/") + "/*") if p.endswith("/") else fnmatch.fnmatch(rel, p)
            for p in excluded
        )

    problems = []
    for page in sorted(docs.rglob("*.md")):
        rel = page.relative_to(docs).as_posix()
        if left_out(rel):
            continue
        text = FENCE.sub("", page.read_text())
        for m in LINK.finditer(text):
            link = m.group(1)
            if re.match(r"^[a-z][a-z0-9+.-]*:|^#", link):
                continue
            target = (page.parent / link.split("#")[0]).resolve()
            try:
                target_rel = target.relative_to(docs.resolve()).as_posix()
            except ValueError:
                problems.append(f"docs/{rel}: {link} (outside docs/)")
                continue
            if left_out(target_rel):
                problems.append(f"docs/{rel}: {link} (left out of the site)")
    for p in problems:
        print(p, file=sys.stderr)
    if problems:
        print(
            f"{len(problems)} link(s) work on GitHub but not on the docs site: "
            "use https://github.com/guarapiche-labs/ledge-rs/blob/main/<path>",
            file=sys.stderr,
        )
        return 1
    print("docs links: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
