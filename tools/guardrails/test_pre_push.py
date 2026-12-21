"""Tests for .githooks/pre-push (main-push guard and human-vs-bot signature checks).

Commits are built with `git commit-tree` and hand-crafted signature headers, so no real
signing key is needed; the hook only inspects committers and signature headers.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

HOOK = Path(__file__).resolve().parents[2] / ".githooks" / "pre-push"
ZERO = "0" * 40
BOT = ("gfvioli-piagent[bot]", "370413297+gfvioli-piagent[bot]@users.noreply.github.com")
HUMAN = ("Human", "human@example.com")
GITHUB = ("GitHub", "noreply@github.com")
FAKE_SSH_SIG = "gpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lH\n -----END SSH SIGNATURE-----\n"


@unittest.skipUnless(shutil.which("git"), "git not installed")
class PrePushHookTests(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.repo),
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        self.git("init", "-q", "-b", "main")
        self.git("config", "commit.gpgsign", "false")
        self.tree = self.git("mktree", stdin="").strip()

    def git(self, *args: str, stdin: str | None = None, env: dict | None = None) -> str:
        return subprocess.run(
            ["git", *args], cwd=self.repo, env={**self.env, **(env or {})},
            input=stdin, check=True, capture_output=True, text=True,
        ).stdout

    def commit(self, committer: tuple[str, str], *, ssh_signed: bool = False) -> str:
        env = {
            "GIT_AUTHOR_NAME": BOT[0], "GIT_AUTHOR_EMAIL": BOT[1],
            "GIT_COMMITTER_NAME": committer[0], "GIT_COMMITTER_EMAIL": committer[1],
        }
        sha = self.git("commit-tree", self.tree, "-m", "chore: x", env=env).strip()
        if not ssh_signed:
            return sha
        raw = self.git("cat-file", "commit", sha)
        header, _, body = raw.partition("\n\n")
        return self.git("hash-object", "-t", "commit", "-w", "--stdin",
                        stdin=f"{header}\n{FAKE_SSH_SIG}\n{body}").strip()

    def push(self, sha: str, ref: str = "refs/heads/feat/x", remote_oid: str = ZERO,
             env: dict | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["sh", str(HOOK), "origin", "https://example.invalid/repo.git"],
            cwd=self.repo, env={**self.env, **(env or {})},
            input=f"refs/heads/feat/x {sha} {ref} {remote_oid}\n",
            capture_output=True, text=True,
        )

    def test_hook_is_executable(self) -> None:
        self.assertTrue(os.access(HOOK, os.X_OK), "git silently skips non-executable hooks")

    def test_bot_committed_unsigned_commit_passes(self) -> None:
        self.git("config", "commit.gpgsign", "true")
        self.assertEqual(self.push(self.commit(BOT)).returncode, 0)

    def test_bot_committed_commit_with_ssh_signature_is_rejected(self) -> None:
        res = self.push(self.commit(BOT, ssh_signed=True))
        self.assertEqual(res.returncode, 1)
        self.assertIn("SSH signature", res.stderr)

    def test_human_committed_unsigned_commit_rejected_only_when_signing_is_on(self) -> None:
        sha = self.commit(HUMAN)
        self.assertEqual(self.push(sha).returncode, 0)
        self.git("config", "commit.gpgsign", "true")
        res = self.push(sha)
        self.assertEqual(res.returncode, 1)
        self.assertIn("not validly signed", res.stderr)

    def test_github_committed_commit_passes(self) -> None:
        self.git("config", "commit.gpgsign", "true")
        self.assertEqual(self.push(self.commit(GITHUB)).returncode, 0)

    def test_direct_push_to_existing_main_is_blocked_unless_allowed(self) -> None:
        old = self.commit(BOT)
        new = self.commit(BOT)
        self.assertEqual(self.push(new, "refs/heads/main", old).returncode, 1)
        self.assertEqual(self.push(new, "refs/heads/main", old, env={"ALLOW_MAIN_PUSH": "1"}).returncode, 0)


if __name__ == "__main__":
    unittest.main()
