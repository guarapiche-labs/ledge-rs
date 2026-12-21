import json
import tempfile
import unittest
from pathlib import Path

from workflow import cmd_antigravity_hook, evaluate_tool_call


class WorkflowGuardTests(unittest.TestCase):
    def test_blocks_human_commit_and_signing_but_allows_git_agent_commit(self) -> None:
        for cmd in (
            'git commit -s -m "feat: x"',
            'git -C ~/code/mine/foo commit -m "feat: x"',
            'git tag -s v0.1.0 -m "release"',
            "ssh-keygen -Y sign -f key -n git file",
        ):
            hits = evaluate_tool_call("run_command", {"CommandLine": cmd})
            self.assertTrue(any(h.rule_id == "no-human-commit-or-sign" for h in hits), cmd)

        for allowed in (
            'git agent-commit -m "feat(core): add foo"',
            'git -C ~/code/mine/foo agent-commit -m "docs: update status"',
        ):
            hits = evaluate_tool_call("run_command", {"CommandLine": allowed})
            self.assertEqual(hits, [], f"unexpected block for: {allowed} -> {hits}")

    def test_blocks_raw_commit_creating_commands_but_allows_git_agent_forms(self) -> None:
        for cmd in (
            "git rebase origin/main",
            "git rebase --continue",
            "git -C ../x rebase -i HEAD~3",
            "git cherry-pick abc123",
            "git revert --no-edit HEAD",
            "git merge feat/x",
            "git merge --no-ff feat/x",
            "git am < fix.patch",
            "git pull",
            "git pull --rebase origin main",
            "git checkout main && git pull",
            "git tag -a v1 -m release",
            "git tag -m release v1",
            "timeout 60 git commit -m x",
            "FOO=1 git cherry-pick x",
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == "no-human-commit-or-sign" for h in hits), cmd)

        for cmd in (
            "git agent rebase origin/main",
            "git agent rebase --continue",
            "git -C ../x agent cherry-pick abc123",
            "git agent revert --no-edit HEAD",
            "git agent merge --no-ff feat/x",
            "git agent pull",
            "git agent am < fix.patch",
            "git pull --ff-only",
            "git checkout main && git pull --ff-only origin main",
            "git merge --ff-only origin/main",
            "git merge-base HEAD origin/main",
            "git commit-tree -h",
            "git rebase-helper",
            "git tag --list",
            "git tag",
            "git log --format=%G? origin/main..HEAD",
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertEqual(hits, [], f"unexpected block for: {cmd} -> {hits}")

    def test_quoted_prose_and_heredoc_bodies_are_not_commands(self) -> None:
        for cmd in (
            'grep -rn "signingkey\\|git push" docs',
            "rg 'git commit|git rebase' AGENTS.md",
            'git agent commit -m "docs: explain why git push and gh pr merge are blocked"',
            'echo "run git rebase origin/main; then git agent-push"',
            "cat > /tmp/pr.md <<'EOF'\nAgents never run `git commit` or `git push origin main`.\ngh pr merge is human-only.\nEOF",
            "cat > /tmp/pr.md <<EOF\nUse git rebase via git agent.\nEOF\nls",
            'GH_TOKEN=$(~/.local/bin/gh-app-token) gh pr create --title "ci: block git push" --body-file /tmp/pr.md',
            "git agent-push --base main",
            "git agent-push origin docs/main-readme",
            "git agent-push origin feat/remaster",
            'git agent commit -m "docs: document gh-app-token usage"',
            "cat > /tmp/pr.md <<'EOF'\nUse GH_TOKEN=$(gh-app-token) gh pr create.\nEOF",
            "rg gh-app-token AGENTS.md scripts/",
            "GH_TOKEN=$(gh-app-token) ./scripts/board.py sync",
            'GH_TOKEN="$(~/.local/bin/gh-app-token)" scripts/board.py status 185 "In progress"',
            "# Make sure parameter expansion $# and URLs https://example.com/a#L1 work\necho $#",
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertEqual(hits, [], f"unexpected block for: {cmd} -> {hits}")

    def test_shell_comments_with_apostrophes_do_not_mask_following_commands(self) -> None:
        for cmd, rule in (
            ("# Verify branch isn't stale\ngit commit -m wip", "no-human-commit-or-sign"),
            ("git status # don't merge yet\ngh pr merge 186", "no-pr-merge"),
            ("cat <<EOF | sh # run script; don't skip\ngit push origin main\nEOF", "no-direct-main-push"),
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == rule for h in hits), f"{cmd} -> {hits}")

    def test_executed_nested_shell_code_is_still_checked(self) -> None:
        for cmd, rule in (
            ('bash -c "git commit -m x"', "no-human-commit-or-sign"),
            ("sh -lc 'cd repo && git push origin feat/x'", "no-unsigned-agent-push"),
            ('eval "git rebase main"', "no-human-commit-or-sign"),
            ('echo "$(git commit -m x)"', "no-human-commit-or-sign"),
            ('echo "`gh pr merge 3`"', "no-pr-merge"),
            ("bash <<'EOF'\ngit cherry-pick abc\nEOF", "no-human-commit-or-sign"),
            ("cat <<EOF | sh\ngit push origin main\nEOF", "no-direct-main-push"),
            ("cat > x <<EOF\n$(gh run cancel 1)\nEOF", "no-ci-cancel"),
            ("bash -c 'sh -c \"git revert HEAD\"'", "no-human-commit-or-sign"),
            ("gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'", "no-pr-merge"),
            ('cat "$HOME/.ssh/id_ed25519_signing"', "no-secret-key-access"),
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == rule for h in hits), f"{cmd} -> {hits}")

    def test_unknown_shell_argument_shape_is_still_checked(self) -> None:
        hits = evaluate_tool_call("shell", {"argv": ["git rebase main"], "opts": {"x": "git push"}})
        ids = {h.rule_id for h in hits}
        self.assertIn("no-human-commit-or-sign", ids)
        self.assertIn("no-unsigned-agent-push", ids)

    def test_cli_check_tool_round_trip(self) -> None:
        import subprocess
        import sys

        engine = str(Path(__file__).resolve().parent / "workflow.py")
        for command, code in (("git agent rebase origin/main", 0), ("git rebase origin/main", 2)):
            res = subprocess.run(
                [sys.executable, engine, "check-tool"],
                input=json.dumps({"tool": "bash", "input": {"command": command}}),
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, code, res.stderr)

    def test_direct_main_push_variants(self) -> None:
        for cmd in (
            "git push origin main",
            "git push origin HEAD:main",
            "git push --force origin +main",
            "git push origin refs/heads/master",
            "git agent-push origin main",
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == "no-direct-main-push" for h in hits), cmd)

    def test_hook_bypass_variants(self) -> None:
        for cmd in (
            "git agent rebase --no-verify main",
            "git agent commit --no-verify -m 'chore: x'",
            "git config --unset core.hooksPath",
            'git config core.hooksPath ""',
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == "no-hook-bypass" for h in hits), cmd)
        hits = evaluate_tool_call("bash", {"command": 'git agent commit -m "docs: never use --no-verify"'})
        self.assertEqual(hits, [])

    def test_blocks_pr_merge_commands(self) -> None:
        for cmd in (
            "gh pr merge 42 --squash",
            "GH_TOKEN=$(~/.local/bin/gh-app-token) gh pr merge 42",
            "git status && gh pr merge 12",
            "gh api repos/guarapiche-labs/ledge-rs/pulls/12/merge -X PUT",
        ):
            hits = evaluate_tool_call("run_command", {"CommandLine": cmd})
            self.assertTrue(any(h.rule_id == "no-pr-merge" for h in hits), cmd)

    def test_allows_pr_create_and_prose_agent_commits(self) -> None:
        for cmd in (
            'GH_TOKEN=$(~/.local/bin/gh-app-token) gh pr create --title "feat: x" --body-file /tmp/pr.md',
            'git agent-commit -m "docs: explain why gh pr merge is human-only"',
            "gh pr list --json number,mergeable",
        ):
            hits = evaluate_tool_call("run_command", {"CommandLine": cmd})
            self.assertEqual(hits, [], f"unexpected block for: {cmd} -> {hits}")

    def test_blocks_raw_git_push_and_main_push_but_allows_git_agent_push(self) -> None:
        hits_main = evaluate_tool_call("Bash", {"command": "git push origin main"})
        self.assertTrue(any(h.rule_id == "no-direct-main-push" for h in hits_main))

        hits_agent_main = evaluate_tool_call("Bash", {"command": "git agent-push origin main"})
        self.assertTrue(any(h.rule_id == "no-direct-main-push" for h in hits_agent_main))

        hits_raw_branch = evaluate_tool_call("Bash", {"command": "git push -u origin feat/audit-log"})
        self.assertTrue(any(h.rule_id == "no-unsigned-agent-push" for h in hits_raw_branch))

        self.assertEqual(
            evaluate_tool_call("Bash", {"command": "git agent-push"}),
            [],
        )
        self.assertEqual(
            evaluate_tool_call("Bash", {"command": "git agent-push --force-with-lease"}),
            [],
        )

    def test_blocks_publish_ci_cancel_and_no_verify(self) -> None:
        for cmd, expected in (
            ("cargo publish --allow-dirty", "no-package-publish"),
            ("uv publish", "no-package-publish"),
            ("gh release create v0.1.0", "no-package-publish"),
            ("gh run cancel 12345", "no-ci-cancel"),
            ("git agent-commit --no-verify -m 'chore: wip'", "no-hook-bypass"),
        ):
            hits = evaluate_tool_call("bash", {"command": cmd})
            self.assertTrue(any(h.rule_id == expected for h in hits), cmd)

    def test_blocks_ssh_and_secret_dirs_and_raw_token_dump(self) -> None:
        self.assertTrue(
            evaluate_tool_call("read_file", {"Path": "/home/gfvioli/.config/gfvioli-piagent/key.pem"}),
        )
        self.assertTrue(
            evaluate_tool_call("read_file", {"Path": "/home/gfvioli/.ssh/id_ed25519_signing"}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": "cat ~/.ssh/id_ed25519_signing"}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": "ls -la ~/.config/gfvioli-piagent"}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": "echo $(~/.local/bin/gh-app-token)"}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": 'echo "$(gh-app-token)"'}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": "gh-app-token"}),
        )
        self.assertTrue(
            evaluate_tool_call("bash", {"command": "TOK=$(gh-app-token); echo $TOK"}),
        )

    def test_every_app_credentials_dir_is_protected(self) -> None:
        for d in ("gfvioli-piagent", "gfvioli-personal-piagent", "gfvioli-piagent-personal", "acme-piagent"):
            for path in (f"/home/gfvioli/.config/{d}/private-key.pem", f"~/.config/{d}/app-id"):
                self.assertTrue(evaluate_tool_call("read", {"path": path}), path)
            self.assertTrue(evaluate_tool_call("bash", {"command": f"cat ~/.config/{d}/private-key.pem"}), d)
            self.assertTrue(evaluate_tool_call("bash", {"command": f"ls $HOME/.config/{d}"}), d)
        for path in ("/home/gfvioli/.config/git/config", "/home/gfvioli/.config/pianist/notes"):
            self.assertEqual(evaluate_tool_call("read", {"path": path}), [], path)

    def test_blocks_manual_adr_acceptance_but_allows_proposed_and_amendments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            adr_dir = Path(tmp) / "docs" / "adr"
            adr_dir.mkdir(parents=True)
            adr = adr_dir / "0001-sample.md"

            hits = evaluate_tool_call(
                "write_file",
                {
                    "Path": str(adr),
                    "Content": "# 0001. Sample\n\n- **Status:** Accepted\n",
                },
            )
            self.assertTrue(any(h.rule_id == "no-adr-manual-accept" for h in hits))

            hits = evaluate_tool_call(
                "write_file",
                {
                    "Path": str(adr),
                    "Content": "# 0001. Sample\n\n- **Status:** Proposed\n",
                },
            )
            self.assertEqual(hits, [])

            adr.write_text("# 0001. Sample\n\n- **Status:** Accepted (2026-12-20, gfvioli; #1)\n")
            hits = evaluate_tool_call(
                "write_file",
                {
                    "Path": str(adr),
                    "Content": (
                        "# 0001. Sample\n\n"
                        "- **Status:** Accepted (2026-12-20, gfvioli; #1)\n\n"
                        "## Amendment (2026-12-21, Proposed): clarify edge case\n"
                    ),
                },
            )
            self.assertEqual(hits, [])

    def test_antigravity_hook_fails_closed_on_bad_json(self) -> None:
        import io
        from contextlib import redirect_stdout

        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = cmd_antigravity_hook("{not-valid-json")
        self.assertEqual(rc, 0)
        decision = json.loads(buf.getvalue())
        self.assertEqual(decision["decision"], "deny")


if __name__ == "__main__":
    unittest.main()
