"""Tests for openapi_version.py. Run: python3 -m unittest discover -s tools/release"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import openapi_version as ov  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
SCRIPT = str(Path(__file__).parent / "openapi_version.py")


class OpenApiVersion(unittest.TestCase):
    def test_the_real_files(self):
        # The committed snapshot and Cargo.toml agree, and the snapshot has exactly
        # one "version" key, info.version, so the script can update it safely.
        cargo = (REPO / "Cargo.toml").read_text()
        snapshot = (REPO / "docs" / "api" / "openapi.json").read_text()
        version = ov.workspace_version(cargo)
        self.assertEqual(json.loads(snapshot)["info"]["version"], version)
        self.assertEqual(ov.set_version(snapshot, version), snapshot)

    def test_only_the_version_line_changes(self):
        snapshot = (REPO / "docs" / "api" / "openapi.json").read_text()
        bumped = ov.set_version(snapshot, "9.8.7")
        self.assertEqual(json.loads(bumped)["info"]["version"], "9.8.7")
        old, new = snapshot.splitlines(), bumped.splitlines()
        self.assertEqual(len(old), len(new))
        self.assertEqual([i for i, (a, b) in enumerate(zip(old, new)) if a != b], [old.index(
            next(line for line in old if '"version": "' in line))])
        self.assertTrue(bumped.endswith("\n"))

    def test_refuses_ambiguous_input(self):
        with self.assertRaises(SystemExit):
            ov.set_version('{"info": {"version": "1"}, "x": {"version": "2"}}', "3")
        with self.assertRaises(SystemExit):
            ov.workspace_version('version = "1.0.0"\n')  # no release-please marker

    def test_cli(self):
        d = Path(tempfile.mkdtemp())
        (d / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0" # x-release-please-version\n')
        (d / "openapi.json").write_text('{\n  "info": {\n    "version": "0.0.1"\n  }\n}\n')
        p = subprocess.run([sys.executable, SCRIPT, str(d / "openapi.json"), str(d / "Cargo.toml")],
                           capture_output=True, text=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual((d / "openapi.json").read_text(), '{\n  "info": {\n    "version": "0.1.0"\n  }\n}\n')


if __name__ == "__main__":
    unittest.main()
