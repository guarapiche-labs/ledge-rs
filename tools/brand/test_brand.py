"""The brand files stay consistent (#71).

docs/assets/brand/ holds the isotype (the mark), the logotype (the wordmark)
and the imagotype (both); docs/assets/logo.svg is the isotype in a square
frame. The mark and the wordmark are written once per file between
`<!-- mark…:begin -->`/`end` and `<!-- wordmark:begin -->`/`end` comments;
these tests check every file has the same text there, so a change to the
mark (say, the node radius) can't reach only some of them.

    python3 -m unittest discover -s tools/brand
"""

import re
import unittest
import xml.dom.minidom
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BRAND = ROOT / "docs" / "assets" / "brand"
SQUARE = ROOT / "docs" / "assets" / "logo.svg"
UI = ROOT / "crates" / "ledge-rs-ui" / "src" / "assets"


def block(path: Path, name: str) -> str:
    m = re.search(rf"<!-- {name}:begin -->(.*?)<!-- {name}:end -->", path.read_text(), re.S)
    if not m:
        raise AssertionError(f"{path.relative_to(ROOT)} has no {name} block")
    return m.group(1)


class Brand(unittest.TestCase):
    def test_every_file_is_svg(self):
        for f in [*BRAND.glob("*.svg"), SQUARE, *UI.glob("*.svg")]:
            with self.subTest(f.name):
                doc = xml.dom.minidom.parse(str(f))
                self.assertEqual(doc.documentElement.tagName, "svg")

    def test_the_mark_is_the_same_everywhere(self):
        files = [BRAND / "isotype.svg", BRAND / "imagotype.svg", SQUARE]
        for name in ("mark:defs", "mark"):
            want = block(files[0], name)
            for f in files[1:]:
                with self.subTest(file=f.name, block=name):
                    self.assertEqual(block(f, name), want)

    def test_the_wordmark_is_the_same_everywhere(self):
        want = block(BRAND / "imagotype.svg", "wordmark")
        self.assertEqual(block(BRAND / "logotype.svg", "wordmark"), want)

    def test_one_node_radius(self):
        radii = re.findall(r'<circle id="node"[^>]* r="([0-9.]+)"', (BRAND / "isotype.svg").read_text())
        self.assertEqual(len(radii), 1, "the node radius is set once")

    def test_the_web_ui_copies_match(self):
        self.assertEqual((UI / "isotype.svg").read_bytes(), (BRAND / "isotype.svg").read_bytes())
        self.assertEqual((UI / "logo.svg").read_bytes(), SQUARE.read_bytes())


if __name__ == "__main__":
    unittest.main()
