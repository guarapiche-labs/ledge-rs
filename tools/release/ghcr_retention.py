#!/usr/bin/env python3
"""Container image retention on GHCR (#295): what to keep, what to delete.

    GH_TOKEN=... python3 tools/release/ghcr_retention.py --org guarapiche-labs --package ledge-rs
    ... --keep 20          # newest sha-* builds to keep (default 20)
    ... --delete           # delete; without it, only list (a dry run)

GHCR lists every manifest as its own package "version": a multi-arch index
(tagged `sha-<commit>`, `main`, `X.Y.Z`, `latest`), its per-platform images
and attestation manifests (untagged), and the provenance attestation
(tagged `sha256-<digest of the index>`) with its own untagged parts.
Deleting untagged versions in bulk would break the tagged indexes, so this
keeps whole trees:

- **roots:** every release tag (`X.Y.Z`, `latest`), `main`, and the newest
  `--keep` versions tagged `sha-*`;
- **their children:** every manifest an index lists, recursively, read from
  the registry;
- **their attestations:** the version tagged `sha256-<hex>` for a kept
  digest, and its children.

Everything else is deleted: older `sha-*` builds with their children and
attestations, and orphans. If any kept manifest can't be read, nothing is
deleted (exit code 2). Standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.parse
import urllib.request
from collections.abc import Callable, Iterable
from dataclasses import dataclass

API = "https://api.github.com"
REGISTRY = "https://ghcr.io"
RELEASE = re.compile(r"^(\d+\.\d+\.\d+|latest|main)$")
ACCEPT = ", ".join(
    [
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ]
)


@dataclass(frozen=True)
class Version:
    """One GHCR package version: a manifest."""

    id: int
    digest: str
    tags: tuple[str, ...]
    created: str  # ISO 8601; sorts chronologically


@dataclass
class Plan:
    keep: list[Version]
    delete: list[Version]


class Unreadable(Exception):
    """A kept manifest couldn't be read: delete nothing."""


def plan(versions: Iterable[Version], children: Callable[[str], list[str]], keep_sha: int) -> Plan:
    """What to keep and delete. `children(digest)` lists the manifests an
    index references (empty for an image), and raises `Unreadable`."""
    versions = list(versions)
    by_tag = {t: v for v in versions for t in v.tags}
    shas = sorted(
        (v for v in versions if any(t.startswith("sha-") for t in v.tags)),
        key=lambda v: v.created,
        reverse=True,
    )
    roots = {v.digest for v in versions if any(RELEASE.match(t) for t in v.tags)}
    roots |= {v.digest for v in shas[:keep_sha]}

    keep: set[str] = set()
    todo = list(roots)
    while todo:
        d = todo.pop()
        if d in keep:
            continue
        keep.add(d)
        todo.extend(children(d))
        att = by_tag.get("sha256-" + d.removeprefix("sha256:"))
        if att is not None:
            todo.append(att.digest)
    kept = [v for v in versions if v.digest in keep]
    gone = [v for v in versions if v.digest not in keep]
    # Belt and braces: a release or `main` tag is never deleted.
    assert not any(RELEASE.match(t) for v in gone for t in v.tags), gone
    return Plan(keep=sorted(kept, key=lambda v: v.created), delete=sorted(gone, key=lambda v: v.created))


# ---- network ------------------------------------------------------------------


def _get_json(url: str, headers: dict[str, str]) -> tuple[object, dict[str, str]]:
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=30) as resp:  # noqa: S310 (fixed https hosts)
        return json.load(resp), dict(resp.headers)


def list_versions(org: str, package: str, token: str) -> list[Version]:
    """Every version of the org's container package (paginated)."""
    name = urllib.parse.quote(package, safe="")
    url = f"{API}/orgs/{org}/packages/container/{name}/versions?per_page=100"
    headers = {"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"}
    out: list[Version] = []
    while url:
        page, h = _get_json(url, headers)
        for v in page:  # type: ignore[union-attr]
            out.append(
                Version(
                    id=int(v["id"]),
                    digest=v["name"],
                    tags=tuple(v.get("metadata", {}).get("container", {}).get("tags", [])),
                    created=v["created_at"],
                )
            )
        links = h.get("Link") or h.get("link") or ""
        nxt = [p.split(";")[0].strip(" <>") for p in links.split(",") if 'rel="next"' in p]
        url = nxt[0] if nxt else ""
    return out


def registry_children(org: str, package: str) -> Callable[[str], list[str]]:
    """`children` over the public registry (anonymous pull token)."""
    repo = f"{org}/{package}".lower()
    tok, _ = _get_json(f"{REGISTRY}/token?scope=repository:{repo}:pull", {})
    headers = {"Authorization": f"Bearer {tok['token']}", "Accept": ACCEPT}  # type: ignore[index]
    cache: dict[str, list[str]] = {}

    def children(digest: str) -> list[str]:
        if digest not in cache:
            try:
                m, _ = _get_json(f"{REGISTRY}/v2/{repo}/manifests/{digest}", headers)
            except Exception as e:  # noqa: BLE001 (any failure: keep everything)
                raise Unreadable(f"{digest}: {e}") from e
            cache[digest] = [x["digest"] for x in m.get("manifests", [])]  # type: ignore[union-attr]
        return cache[digest]

    return children


def delete_version(org: str, package: str, version: int, token: str) -> None:
    name = urllib.parse.quote(package, safe="")
    req = urllib.request.Request(
        f"{API}/orgs/{org}/packages/container/{name}/versions/{version}",
        method="DELETE",
        headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"},
    )
    with urllib.request.urlopen(req, timeout=30):  # noqa: S310
        pass


def report(p: Plan, deleting: bool) -> str:
    verb = "Deleting" if deleting else "Would delete (dry run)"
    lines = [f"### GHCR retention: keeping {len(p.keep)} versions; {verb.lower()} {len(p.delete)}", ""]
    lines += ["| Version | Digest | Tags | Created |", "| --- | --- | --- | --- |"]
    for v in p.delete:
        lines.append(f"| {v.id} | `{v.digest[:19]}` | {', '.join(v.tags) or '(untagged)'} | {v.created} |")
    kept_tags = sorted(t for v in p.keep for t in v.tags if not t.startswith("sha256-"))
    lines += ["", f"Kept tags: {', '.join(kept_tags)}", ""]
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--org", required=True)
    ap.add_argument("--package", required=True)
    ap.add_argument("--keep", type=int, default=20, help="newest sha-* builds to keep")
    ap.add_argument("--delete", action="store_true", help="delete (default: list only)")
    ap.add_argument("--summary", help="also append the report to this file (GITHUB_STEP_SUMMARY)")
    args = ap.parse_args(argv)
    if args.keep < 1:
        ap.error("--keep must be at least 1")
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if not token:
        ap.error("set GH_TOKEN (read:packages; delete:packages with --delete)")

    versions = list_versions(args.org, args.package, token)
    try:
        p = plan(versions, registry_children(args.org, args.package), args.keep)
    except Unreadable as e:
        print(f"ghcr-retention: a kept manifest can't be read, deleting nothing: {e}", file=sys.stderr)
        return 2
    text = report(p, args.delete)
    print(text)
    if args.summary:
        with open(args.summary, "a", encoding="utf-8") as f:
            f.write(text + "\n")
    if args.delete:
        for v in p.delete:
            delete_version(args.org, args.package, v.id, token)
            print(f"deleted {v.id} {v.digest}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
