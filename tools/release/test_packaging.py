"""Packaging checks before anything is published. Run: python3 -m unittest discover -s tools/release"""

import tomllib
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


class Packaging(unittest.TestCase):
    def test_every_published_crate_ships_both_licenses(self):
        # crates.io packages a crate's own directory: without these files, the
        # .crate has no license text, which both MIT and Apache-2.0 require
        # (ledge-rs-tables and ledge-rs-ui lacked them before v0.1.0).
        for manifest in sorted((REPO / "crates").glob("*/Cargo.toml")):
            package = tomllib.loads(manifest.read_text())["package"]
            if package.get("publish", True) is False and package["name"] != "ledge-rs-py":
                continue
            for name in ("LICENSE-MIT", "LICENSE-APACHE"):
                with self.subTest(crate=package["name"], file=name):
                    path = manifest.parent / name
                    self.assertTrue(path.is_file(), f"{path} is missing")
                    self.assertEqual(path.read_text(), (REPO / name).read_text())

    def test_build_outputs_are_ignored_everywhere(self):
        # `maturin sdist --out dist` in crates/ledge-rs-py must not pack its own
        # output: the pattern has to match below the repository root too.
        ignored = (REPO / ".gitignore").read_text().splitlines()
        self.assertIn("dist/", ignored)
        self.assertNotIn("/dist", ignored)


if __name__ == "__main__":
    unittest.main()
