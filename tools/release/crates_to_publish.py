#!/usr/bin/env python3
"""Which workspace crates still need publishing to crates.io (#297).

crates.io trusted publishing can only be configured for a crate that already
exists, so the first release is published by hand (docs/releasing.md). The
release workflow's crates job then publishes only what isn't there yet:

- every crate's version is on crates.io: nothing to do (prints `publish=`);
- some aren't: prints them as `publish=…`, and the published ones as
  `exclude=--exclude a --exclude b` for `cargo publish --workspace`;
- a crate that was never published at all: exits 1 and explains the first
  publish, instead of the bare "No Trusted Publishing config found" error.

The output lines are meant for `$GITHUB_OUTPUT`.

Usage: crates_to_publish.py [repo root]   (default: this repository)
Stdlib only, Python >= 3.11 (tomllib).
"""

from __future__ import annotations

import sys
import tomllib
import urllib.error
import urllib.request
from collections.abc import Callable
from pathlib import Path

API = "https://crates.io/api/v1/crates"
# crates.io asks API clients for a User-Agent that identifies them.
USER_AGENT = "ledge-rs-release (https://github.com/guarapiche-labs/ledge-rs)"


def workspace_crates(root: Path) -> tuple[str, list[str]]:
    """The workspace version and the names of the crates that are published."""
    version = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    names = []
    for manifest in sorted((root / "crates").glob("*/Cargo.toml")):
        package = tomllib.loads(manifest.read_text())["package"]
        if package.get("publish", True) is not False:
            names.append(package["name"])
    return version, names


def http_status(url: str) -> int:
    """The HTTP status of a GET of `url` (crates.io answers 404 for absent)."""
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status
    except urllib.error.HTTPError as e:
        return e.code


def plan(
    version: str, names: list[str], status: Callable[[str], int]
) -> tuple[list[str], list[str], list[str]]:
    """(to publish, already published, never published), each in `names` order."""
    todo, done, new = [], [], []
    for name in names:
        code = status(f"{API}/{name}/{version}")
        if code == 200:
            done.append(name)
        elif code == 404:
            if status(f"{API}/{name}") == 404:
                new.append(name)
            else:
                todo.append(name)
        else:
            raise RuntimeError(f"crates.io answered {code} for {name} {version}")
    return todo, done, new


def main(argv: list[str]) -> int:
    root = Path(argv[1]) if len(argv) > 1 else Path(__file__).resolve().parents[2]
    version, names = workspace_crates(root)
    todo, done, new = plan(version, names, http_status)
    if new:
        print(
            f"::error::never published on crates.io: {', '.join(new)}. Trusted publishing can "
            "only be configured for a crate that exists: publish this version by hand once, add "
            "the trusted publisher to each crate, then re-run this job (docs/releasing.md, "
            '"First publish to crates.io").',
            file=sys.stderr,
        )
        return 1
    print(f"{version}: to publish {todo or 'nothing'}; already published {done or 'none'}", file=sys.stderr)
    print("publish=" + " ".join(todo))
    print("exclude=" + " ".join(f"--exclude {n}" for n in done))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
