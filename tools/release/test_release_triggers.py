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


def release_job(name: str) -> str:
    """The text of one job in release.yml."""
    text = read("release.yml").split(f"\n  {name}:\n", 1)[1]
    return re.split(r"(?m)^  \S", text, maxsplit=1)[0]


def job_if(name: str) -> str:
    return re.search(r"(?m)^    if: (.*)$", release_job(name)).group(1)


def job_needs(name: str) -> set[str]:
    listed = re.search(r"(?m)^    needs: \[(.*)\]$", release_job(name)).group(1)
    return {n.strip() for n in listed.split(",")}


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
        for name in ("crates", "pypi"):
            condition = job_if(name)
            self.assertIn("github.ref_type == 'tag'", condition, name)
            self.assertIn("startsWith(github.ref_name, 'v')", condition, name)
            self.assertNotIn("event_name", condition, name)
        k8s = read("k8s.yml")
        job = k8s.split("\n  publish:", 1)[1].split("\n    needs:", 1)[0]
        self.assertIn("workflow_dispatch", job)
        self.assertIn("refs/tags/v", job)

    def test_nothing_is_published_before_everything_is_built(self):
        # 0.1.4 was tagged, and then one crate didn't compile.
        self.assertEqual(job_needs("crates"), {"package", "wheels", "sdist"})
        self.assertEqual(job_needs("pypi"), {"crates"})

    def test_the_release_pr_builds_everything_and_can_publish_nothing(self):
        for name in ("package", "wheels", "sdist", "ready"):
            self.assertIn("startsWith(github.head_ref, 'release-please--')", job_if(name), name)
            self.assertNotIn("id-token", release_job(name), name)
        # Without `always()`, a failed build would skip this job, and a
        # skipped check counts as passed.
        self.assertIn("always()", job_if("ready"))
        self.assertEqual(job_needs("ready"), job_needs("crates"))


if __name__ == "__main__":
    unittest.main()
