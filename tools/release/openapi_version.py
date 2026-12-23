#!/usr/bin/env python3
"""Set the OpenAPI snapshot's info.version to the workspace version (#260).

`docs/api/openapi.json` is generated from the server crate, and its
`info.version` is the crate version. release-please bumps the version in
Cargo.toml, so on a release PR the committed snapshot is stale and
crates/ledge-rs-server/tests/openapi.rs fails. The release workflow runs this
after release-please and commits the result.

Only the one `"version": "…"` line changes. The rest of the file stays
byte-for-byte as the server generated it, so the snapshot test still compares
equal. Rewriting the JSON wholesale could change the formatting.

Usage: openapi_version.py docs/api/openapi.json Cargo.toml
Stdlib only, Python >= 3.9.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

# The workspace version, marked for release-please in Cargo.toml.
_CARGO_VERSION = re.compile(r'^version = "([^"]+)"\s*#\s*x-release-please-version\s*$', re.MULTILINE)
# The document's only "version" key is info.version (checked: exactly one match).
_OPENAPI_VERSION = re.compile(r'("version": ")([^"]*)(")')


def workspace_version(cargo_toml: str) -> str:
    found = _CARGO_VERSION.findall(cargo_toml)
    if len(found) != 1:
        raise SystemExit(f"expected one `version = \"…\" # x-release-please-version` line in Cargo.toml, found {len(found)}")
    return found[0]


def set_version(openapi: str, version: str) -> str:
    matches = _OPENAPI_VERSION.findall(openapi)
    if len(matches) != 1:
        raise SystemExit(f'expected exactly one "version" key in the OpenAPI document, found {len(matches)}')
    return _OPENAPI_VERSION.sub(lambda m: m.group(1) + version + m.group(3), openapi)


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__.strip().splitlines()[-2], file=sys.stderr)
        return 1
    openapi, cargo = Path(argv[1]), Path(argv[2])
    version = workspace_version(cargo.read_text(encoding="utf-8"))
    before = openapi.read_text(encoding="utf-8")
    after = set_version(before, version)
    if after != before:
        openapi.write_text(after, encoding="utf-8")
        print(f"{openapi}: info.version -> {version}")
    else:
        print(f"{openapi}: info.version is already {version}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
