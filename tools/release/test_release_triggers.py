"""Release tags start the publishing workflows (#303). Run: python3 -m unittest discover -s tools/release

release-please creates tags with GITHUB_TOKEN, and GitHub starts no workflows
for that token's `push` events; v0.1.0's tag published nothing until it was
re-created by hand. `workflow_dispatch` is the exception, so release-please
dispatches the publishing workflows on each new tag, and they publish for a
`v*` ref whether it came from a push or a dispatch.
"""

import re
import unittest
from pathlib import Path

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"


def read(name: str) -> str:
    return (WORKFLOWS / name).read_text()


class ReleaseTriggers(unittest.TestCase):
    def test_release_please_dispatches_the_publishing_workflows(self):
        wf = read("release-please.yml")
        self.assertRegex(wf, r"(?m)^  actions: write\b")
        step = wf.split("name: Publish the release", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("steps.rp.outputs.release_created", step)
        self.assertIn('--ref "$TAG"', step)
        for target in ("release.yml", "k8s.yml", "docs.yml"):
            self.assertIn(target, step)
            self.assertIn("workflow_dispatch", read(target), f"{target} must accept dispatches")

    def test_publishing_depends_on_the_ref_not_the_event(self):
        release = read("release.yml")
        publish = re.search(r"(?m)^  PUBLISH: (.*)$", release).group(1)
        self.assertIn("github.ref_type == 'tag'", publish)
        self.assertNotIn("event_name", publish)
        pypi = release.split("\n  pypi:", 1)[1].split("\n  ", 1)[0]
        self.assertNotIn("event_name == 'push'", pypi)
        k8s = read("k8s.yml")
        job = k8s.split("\n  publish:", 1)[1].split("\n    needs:", 1)[0]
        self.assertIn("workflow_dispatch", job)
        self.assertIn("refs/tags/v", job)


if __name__ == "__main__":
    unittest.main()
