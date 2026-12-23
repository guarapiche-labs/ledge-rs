"""Tests for crates_to_publish.py. Run: python3 -m unittest discover -s tools/release"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import crates_to_publish as ctp  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
NAMES = ["a", "b", "c"]


def registry(versions: dict[str, set[str]]):
    """A fake crates.io: `versions` maps each existing crate to its versions."""

    def status(url: str) -> int:
        parts = url.removeprefix(ctp.API + "/").split("/")
        name = parts[0]
        if name not in versions:
            return 404
        if len(parts) == 1:
            return 200
        return 200 if parts[1] in versions[name] else 404

    return status


class CratesToPublish(unittest.TestCase):
    def test_the_real_workspace(self):
        version, names = ctp.workspace_crates(REPO)
        self.assertRegex(version, r"^\d+\.\d+\.\d+")
        self.assertEqual(
            sorted(names),
            [
                "ledge-rs-cli",
                "ledge-rs-client",
                "ledge-rs-core",
                "ledge-rs-server",
                "ledge-rs-tables",
                "ledge-rs-ui",
            ],
            "ledge-rs-py is publish = false",
        )

    def test_all_published_means_nothing_to_do(self):
        status = registry({n: {"0.1.0"} for n in NAMES})
        self.assertEqual(ctp.plan("0.1.0", NAMES, status), ([], NAMES, []))

    def test_a_new_version_of_existing_crates(self):
        status = registry({n: {"0.1.0"} for n in NAMES})
        self.assertEqual(ctp.plan("0.1.1", NAMES, status), (NAMES, [], []))

    def test_a_partly_published_release_resumes(self):
        status = registry({"a": {"0.1.0", "0.1.1"}, "b": {"0.1.0"}, "c": {"0.1.0", "0.1.1"}})
        self.assertEqual(ctp.plan("0.1.1", NAMES, status), (["b"], ["a", "c"], []))

    def test_never_published_crates_are_reported(self):
        status = registry({"a": {"0.1.0"}})
        self.assertEqual(ctp.plan("0.1.0", NAMES, status), ([], ["a"], ["b", "c"]))

    def test_other_answers_are_errors(self):
        with self.assertRaises(RuntimeError):
            ctp.plan("0.1.0", NAMES, lambda _url: 503)


if __name__ == "__main__":
    unittest.main()
