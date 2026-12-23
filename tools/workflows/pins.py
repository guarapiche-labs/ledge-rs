"""Every action a workflow uses must be pinned to a full commit SHA (#285).

A tag (`@v1.2.3`) or branch (`@stable`) can be moved by whoever controls the
action's repository, and the moved code would then run with this workflow's
permissions, including the publishing jobs' OIDC identity. A SHA can't move.
Write the version as a comment, which Dependabot (`github-actions`) updates
together with the SHA:

    - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1

Local actions (`./path`) are part of this repository and need no pin.

Usage: python3 tools/workflows/pins.py [workflow files...]
(default: .github/workflows/*.yml and *.yaml). Exits 1 if any action is unpinned.
"""

import re
import sys
from pathlib import Path

USES = re.compile(r"^\s*(?:-\s+)?uses:\s*['\"]?([^\s'\"#]+)")
SHA = re.compile(r"@[0-9a-f]{40}$")


def unpinned(text: str) -> list[tuple[int, str]]:
    """(line number, action) for each `uses:` not pinned to a commit SHA."""
    found = []
    for n, line in enumerate(text.splitlines(), 1):
        m = USES.match(line)
        if not m:
            continue
        action = m.group(1)
        if action.startswith("./"):
            continue
        if action.startswith("docker://"):
            if "@sha256:" not in action:
                found.append((n, action))
            continue
        if not SHA.search(action):
            found.append((n, action))
    return found


def main(argv: list[str]) -> int:
    root = Path(__file__).resolve().parents[2]
    files = [Path(a) for a in argv] or sorted(
        [*root.glob(".github/workflows/*.yml"), *root.glob(".github/workflows/*.yaml")]
    )
    bad = 0
    for f in files:
        for n, action in unpinned(f.read_text()):
            print(f"{f}:{n}: {action} is not pinned to a commit SHA", file=sys.stderr)
            bad += 1
    if bad:
        print(
            f"{bad} unpinned action(s): use `owner/repo@<40-hex sha> # vX.Y.Z` (#285)",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
