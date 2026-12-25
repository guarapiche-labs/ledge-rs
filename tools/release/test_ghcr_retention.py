"""Tests for ghcr_retention.py (#295). Run: mise run tools:test (or unittest)."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import ghcr_retention as gr  # noqa: E402


def v(i, digest, *tags, created=None):
    return gr.Version(id=i, digest=f"sha256:{digest}", tags=tuple(tags), created=created or f"2026-12-{i:02}T00:00:00Z")


def build(n, digest_prefix, *tags, created):
    """One multi-arch build: its index, two images, an attestation manifest
    inside the index, and the provenance attestation with its bundle."""
    idx = f"{digest_prefix}0"
    versions = [
        v(n, idx, *tags, created=created),
        v(n + 100, f"{digest_prefix}a", created=created),
        v(n + 200, f"{digest_prefix}b", created=created),
        v(n + 300, f"{digest_prefix}c", created=created),
        v(n + 400, f"{digest_prefix}s", f"sha256-{idx}", created=created),
        v(n + 500, f"{digest_prefix}t", created=created),
    ]
    children = {
        f"sha256:{idx}": [f"sha256:{digest_prefix}a", f"sha256:{digest_prefix}b", f"sha256:{digest_prefix}c"],
        f"sha256:{digest_prefix}s": [f"sha256:{digest_prefix}t"],
    }
    return versions, children


class PlanTest(unittest.TestCase):
    def setUp(self):
        self.versions, self.manifests = [], {}
        for i, (prefix, tags) in enumerate(
            [
                ("aa", ("sha-0000001", "0.1.0")),  # a release: always kept
                ("bb", ("sha-0000002",)),
                ("cc", ("sha-0000003",)),
                ("dd", ("sha-0000004", "main")),  # main: always kept
            ],
            start=1,
        ):
            vs, ch = build(i, prefix, *tags, created=f"2026-12-{i:02}T00:00:00Z")
            self.versions += vs
            self.manifests.update(ch)
        # An orphan: an image whose index was deleted long ago.
        self.versions.append(v(99, "ee", created="2026-11-01T00:00:00Z"))

    def children(self, d):
        return self.manifests.get(d, [])

    def test_keeps_releases_main_and_the_newest_builds_with_their_children(self):
        p = gr.plan(self.versions, self.children, keep_sha=2)
        kept = {x.digest.removeprefix("sha256:") for x in p.keep}
        # releases (aa), main (dd), newest two sha-* (dd, cc): each whole tree
        for prefix in ("aa", "cc", "dd"):
            self.assertTrue({f"{prefix}{s}" for s in "0abcst"} <= kept, prefix)
        deleted = {x.digest.removeprefix("sha256:") for x in p.delete}
        self.assertEqual(deleted, {f"bb{s}" for s in "0abcst"} | {"ee"})

    def test_release_and_main_tags_are_never_deleted(self):
        p = gr.plan(self.versions, self.children, keep_sha=1)
        tags = {t for x in p.delete for t in x.tags}
        self.assertFalse(tags & {"0.1.0", "main", "latest"}, tags)
        self.assertIn("sha-0000002", tags)
        self.assertIn("sha-0000003", tags)

    def test_an_unreadable_kept_manifest_deletes_nothing(self):
        def broken(d):
            if d == "sha256:cc0":
                raise gr.Unreadable(d)
            return self.children(d)

        with self.assertRaises(gr.Unreadable):
            gr.plan(self.versions, broken, keep_sha=2)

    def test_report_lists_the_deletions(self):
        p = gr.plan(self.versions, self.children, keep_sha=3)
        text = gr.report(p, deleting=False)
        self.assertIn("would delete (dry run) 1", text)
        self.assertIn("(untagged)", text)
        self.assertIn("Kept tags: 0.1.0, main, sha-0000001", text)

    def test_main_refuses_a_keep_of_zero(self):
        with self.assertRaises(SystemExit):
            gr.main(["--org", "o", "--package", "p", "--keep", "0"])


if __name__ == "__main__":
    unittest.main()
