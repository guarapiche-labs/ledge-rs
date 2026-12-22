"""Build the versioned docs site (#229) into one directory for GitHub Pages.

Layout (mike's, which Zensical's version selector reads):

    <out>/dev/        main (this checkout)
    <out>/X.Y/        each release X.Y, from its newest vX.Y.Z tag
    <out>/latest/     a copy of the newest release (or dev before the first release)
    <out>/versions.json
    <out>/index.html  redirects to latest/
    <out>/404.html    static 404 page (never a relative meta-refresh, which loops on subpaths)

Every version is rebuilt from git on each deploy, with that version's own
`mise run docs` (its own pinned tools and config), so nothing is kept on a
branch. A build takes seconds.

    python3 tools/docs/build_versions.py --out site-versions
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")  # releases only; no pre-releases


def run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> None:
    """Run `cmd`, never interactively: mise may ask to confirm in a fresh
    checkout, which would wait forever on a terminal."""
    print("+", " ".join(cmd), f"(in {cwd})", flush=True)
    env = {**(env or os.environ), "MISE_YES": "1"}
    subprocess.run(cmd, cwd=cwd, env=env, check=True, stdin=subprocess.DEVNULL, timeout=900)


def releases() -> list[tuple[str, str]]:
    """(version "X.Y", newest tag "vX.Y.Z"), newest first."""
    out = subprocess.run(
        ["git", "tag", "--list", "v*"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.split()
    newest: dict[tuple[int, int], tuple[int, str]] = {}
    for tag in out:
        m = TAG.match(tag)
        if not m:
            continue
        x, y, z = map(int, m.groups())
        if (x, y) not in newest or z > newest[(x, y)][0]:
            newest[(x, y)] = (z, tag)
    return [(f"{x}.{y}", tag) for (x, y), (_, tag) in sorted(newest.items(), reverse=True)]


def build(src: Path, version: str, dest: Path) -> None:
    """Build the docs of checkout `src` as `version` into `dest`."""
    env = {**os.environ, "MIKE_DOCS_VERSION": version}
    run(["mise", "trust", "--quiet", str(src)], cwd=src, env=env)
    run(["mise", "run", "docs"], cwd=src, env=env)
    shutil.copytree(src / "site", dest)


def redirect(to: str) -> str:
    return (
        "<!doctype html>\n<meta charset=\"utf-8\">\n<title>ledge-rs documentation</title>\n"
        f'<meta http-equiv="refresh" content="0; url={to}">\n'
        f'<link rel="canonical" href="{to}">\n'
        f'<p>Moved to <a href="{to}">{to}</a>.</p>\n'
    )


def not_found(site_url: str) -> str:
    """Static 404 page without a relative meta-refresh (which loops on nested paths)."""
    home = site_url.rstrip("/") + "/latest/"
    return (
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n"
        '<meta name="viewport" content="width=device-width,initial-scale=1">\n'
        "<title>Page not found · ledge-rs documentation</title>\n"
        "<style>:root{color-scheme:light dark;font-family:system-ui,sans-serif}"
        "body{max-width:36rem;margin:4rem auto;padding:0 1.25rem;line-height:1.6}</style>\n"
        "<h1>404 — Page not found</h1>\n"
        f'<p>That documentation page does not exist. Go to the <a href="{home}">latest ledge-rs documentation</a>.</p>\n'
        "</html>\n"
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", type=Path, default=ROOT / "site-versions")
    args = ap.parse_args()
    out: Path = args.out.resolve()
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    site_url = tomllib.loads((ROOT / "zensical.toml").read_text())["project"]["site_url"]

    versions = []
    tags = releases()
    with tempfile.TemporaryDirectory(prefix="ledge-docs-") as tmp:
        for version, tag in tags:
            wt = Path(tmp) / tag
            run(["git", "worktree", "add", "--detach", str(wt), tag], cwd=ROOT)
            try:
                build(wt, version, out / version)
            finally:
                run(["git", "worktree", "remove", "--force", str(wt)], cwd=ROOT)
            versions.append({"version": version, "title": f"{version} ({tag})", "aliases": []})
    build(ROOT, "dev", out / "dev")
    versions.append({"version": "dev", "title": "dev (main)", "aliases": []})

    latest_src = tags[0][0] if tags else "dev"
    versions[0]["aliases"] = ["latest"]
    shutil.copytree(out / latest_src, out / "latest")
    (out / "versions.json").write_text(json.dumps(versions, indent=2) + "\n")
    (out / "index.html").write_text(redirect("latest/"))
    (out / "404.html").write_text(not_found(site_url))
    print(f"built {', '.join(v['version'] for v in versions)} into {out}; / -> latest/ ({latest_src})")


if __name__ == "__main__":
    main()
