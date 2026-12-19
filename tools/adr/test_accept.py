"""Tests for accept.py."""

import base64
import json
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
        assert out is not None
        self.assertIn("- **Status:** Accepted (2026-12-19, gfvioli; #90)\n", out)
        self.assertIn("Text mentioning - **Status:** Proposed elsewhere", out)

    def test_already_accepted_is_untouched(self) -> None:
        self.assertIsNone(accept.accept_adr(ADR.replace("Proposed\n", "Accepted\n", 1), "g", 1, "d"))

    def test_proposed_with_notes(self) -> None:
        out = accept.accept_adr("- **Status:** Proposed (needs Gian)\n", "g", 3, "2026-12-19")
        self.assertEqual(out, "- **Status:** Accepted (2026-12-19, g; #3)\n")

    def test_amendment_on_accepted_adr(self) -> None:
        accepted = (
            "# 0009: Signed commits\n\n"
            "- **Status:** Accepted (2026-12-19, gfvioli; #111)\n\n"
            "## Amendment (Proposed): Canonical author omission\n\n"
            "Details.\n"
        )
        out = accept.accept_adr(accepted, "gfvioli", 156, "2026-12-20")
        assert out is not None
        self.assertIn("- **Status:** Accepted (2026-12-19, gfvioli; #111)\n", out)
        self.assertIn("## Amendment (2026-12-20, gfvioli; #156): Canonical author omission\n", out)

    def test_dated_amendment_preserves_date(self) -> None:
        accepted = (
            "- **Status:** Accepted (2026-12-17, gfvioli; #1)\n\n"
            "## Amendment (2026-12-19, Proposed)\n"
        )
        out = accept.accept_adr(accepted, "gfvioli", 156, "2026-12-21")
        assert out is not None
        self.assertIn("## Amendment (2026-12-19, gfvioli; #156)\n", out)

    def test_index_row(self) -> None:
        out = accept.accept_index(INDEX, "0009")
        self.assertIn("| [0009](0009-something.md) | Something | Accepted |", out)
        self.assertEqual(accept.accept_index(INDEX, "0007"), INDEX)

    def test_supersedes_updates_old_adr_and_index(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            adr = root / "docs" / "adr"
            adr.mkdir(parents=True)
            (adr / "0007-rsa.md").write_text(
                "# 0007: RSA\n\n- **Status:** Accepted (2026-12-17, Gian)\n"
            )
            (adr / "0010-aws-lc.md").write_text(
                "# 0010: AWS-LC\n\n"
                "- **Status:** Proposed\n"
                "- **Supersedes:** [0007](0007-rsa.md)\n"
            )
            (adr / "README.md").write_text(
                "| # | Decision | Status |\n"
                "| --- | --- | --- |\n"
                "| [0007](0007-rsa.md) | RSA | Accepted |\n"
                "| [0010](0010-aws-lc.md) | AWS-LC | Proposed |\n"
            )
            gql_out = root / "gql.json"
            accept.main(
                [
                    "--approver",
                    "gfvioli",
                    "--pr",
                    "200",
                    "--date",
                    "2026-12-19",
                    "--graphql-input",
                    str(gql_out),
                    "--repo",
                    "guarapiche-labs/ledge-rs",
                    "--branch",
                    "main",
                    "--head-oid",
                    "a" * 40,
                    "--repo-root",
                    str(root),
                    str(adr / "0010-aws-lc.md"),
                ]
            )
            self.assertIn(
                "- **Status:** Accepted (2026-12-19, gfvioli; #200)",
                (adr / "0010-aws-lc.md").read_text(),
            )
            self.assertIn(
                "- **Status:** Superseded by [0010](0010-aws-lc.md) (2026-12-19, gfvioli; #200)",
                (adr / "0007-rsa.md").read_text(),
            )
            readme = (adr / "README.md").read_text()
            self.assertIn(
                "| [0007](0007-rsa.md) | RSA | Superseded by [0010](0010-aws-lc.md) |",
                readme,
            )
            self.assertIn("| [0010](0010-aws-lc.md) | AWS-LC | Accepted |", readme)

            req = json.loads(gql_out.read_text())
            self.assertIn("createCommitOnBranch", req["query"])
            payload = req["variables"]["input"]
            self.assertEqual(payload["expectedHeadOid"], "a" * 40)
            self.assertIn("Signed-off-by: github-actions[bot]", payload["message"]["body"])
            paths = [a["path"] for a in payload["fileChanges"]["additions"]]
            self.assertEqual(
                paths,
                ["docs/adr/0010-aws-lc.md", "docs/adr/0007-rsa.md", "docs/adr/README.md"],
            )
            decoded = base64.b64decode(payload["fileChanges"]["additions"][0]["contents"]).decode()
            self.assertIn("Accepted (2026-12-19, gfvioli; #200)", decoded)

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
