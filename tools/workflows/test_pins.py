"""Tests for pins.py. Run: python3 -m unittest discover -s tools/workflows"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import pins  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
SHA = "3d3c42e5aac5ba805825da76410c181273ba90b1"


class Pins(unittest.TestCase):
    def test_the_real_workflows_are_pinned(self):
        files = sorted((REPO / ".github" / "workflows").glob("*.y*ml"))
        self.assertTrue(files)
        for f in files:
            self.assertEqual(pins.unpinned(f.read_text()), [], f.name)

    def test_tags_and_branches_are_refused(self):
        text = "\n".join(
            [
                "steps:",
                "  - uses: actions/checkout@v7",
                "  - uses: dtolnay/rust-toolchain@stable",
                "    with: {toolchain: stable}",
                "  - name: x",
                "    uses: 'pypa/gh-action-pypi-publish@v1.14.3'",
                "  - uses: github/codeql-action/init@v4 # v4.39.7",
                "  - uses: docker://alpine:3",
                f"  - uses: actions/checkout@{SHA[:12]}",
            ]
        )
        self.assertEqual(
            [a for _, a in pins.unpinned(text)],
            [
                "actions/checkout@v7",
                "dtolnay/rust-toolchain@stable",
                "pypa/gh-action-pypi-publish@v1.14.3",
                "github/codeql-action/init@v4",
                "docker://alpine:3",
                f"actions/checkout@{SHA[:12]}",
            ],
        )

    def test_shas_and_local_actions_are_accepted(self):
        text = "\n".join(
            [
                f"  - uses: actions/checkout@{SHA} # v7.0.1",
                f"    uses: github/codeql-action/analyze@{SHA}",
                "  - uses: ./.github/actions/setup",
                "  - uses: docker://alpine@sha256:" + "a" * 64,
                "    # uses: in a comment is not a step",
                "    run: echo 'uses: nothing@v1'",
            ]
        )
        self.assertEqual(pins.unpinned(text), [])

    def test_line_numbers(self):
        self.assertEqual(pins.unpinned("a: 1\n  - uses: x/y@main\n"), [(2, "x/y@main")])


if __name__ == "__main__":
    unittest.main()
