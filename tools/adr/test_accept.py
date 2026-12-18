"""Tests for accept.py."""

import tempfile
import unittest
from pathlib import Path

import accept

ADR = """# 0009: Something

- **Status:** Proposed
- **Date:** 2026-12-18

Text mentioning - **Status:** Proposed elsewhere is not a status line.
"""

INDEX = """| # | Decision | Status |
| --- | --- | --- |
| [0008](0008-rbac.md) | RBAC | Accepted |
| [0009](0009-something.md) | Something | Proposed |
"""


class AcceptTest(unittest.TestCase):
    def test_status_line(self) -> None:
        out = accept.accept_adr(ADR, "gfvioli", 90, "2026-12-19")
        self.assertIn("- **Status:** Accepted (2026-12-19, gfvioli; #90)\n", out)
        self.assertIn("Text mentioning - **Status:** Proposed elsewhere", out)

    def test_already_accepted_is_untouched(self) -> None:
        self.assertIsNone(accept.accept_adr(ADR.replace("Proposed\n", "Accepted\n", 1), "g", 1, "d"))

    def test_proposed_with_notes(self) -> None:
        out = accept.accept_adr("- **Status:** Proposed (needs Gian)\n", "g", 3, "2026-12-19")
        self.assertEqual(out, "- **Status:** Accepted (2026-12-19, g; #3)\n")

    def test_index_row(self) -> None:
        out = accept.accept_index(INDEX, "0009")
        self.assertIn("| [0009](0009-something.md) | Something | Accepted |", out)
        self.assertEqual(accept.accept_index(INDEX, "0007"), INDEX)

    def test_main_changes_only_proposed_adrs(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            adr = Path(d) / "docs" / "adr"
            adr.mkdir(parents=True)
            (adr / "0009-something.md").write_text(ADR)
            (adr / "0008-rbac.md").write_text("- **Status:** Accepted\n")
            (adr / "README.md").write_text(INDEX)
            other = Path(d) / "notes.md"
            other.write_text(ADR)
            files = [str(adr / "0009-something.md"), str(adr / "0008-rbac.md"), str(other)]
            accept.main(["--approver", "gfvioli", "--pr", "90", "--date", "2026-12-19", *files])
            self.assertIn("Accepted (2026-12-19, gfvioli; #90)", (adr / "0009-something.md").read_text())
            self.assertEqual((adr / "0008-rbac.md").read_text(), "- **Status:** Accepted\n")
            self.assertEqual(other.read_text(), ADR)
            self.assertIn("| Something | Accepted |", (adr / "README.md").read_text())


if __name__ == "__main__":
    unittest.main()
