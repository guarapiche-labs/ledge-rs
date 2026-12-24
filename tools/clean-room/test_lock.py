"""Tests for the wall lock. Run: python3 -m unittest discover -s tools/clean-room"""

import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import lock  # noqa: E402

LOCK = str(Path(__file__).parent / "lock.py")
REPO = Path(__file__).resolve().parents[2]


class Sandbox(unittest.TestCase):
    """Countersign's config and state in a scratch directory, with a scratch signing key."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="lock-test-"))
        self.env_backup = dict(os.environ)
        os.environ["XDG_CONFIG_HOME"] = str(self.tmp / "config")
        os.environ["XDG_STATE_HOME"] = str(self.tmp / "state")
        os.environ.pop("LEDGE_LOCK_REPO_ROOT", None)
        self.key = self.tmp / "id_test"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", str(self.key)], check=True)
        self.principal = "human@example.com"

    def tearDown(self):
        os.environ.clear()
        os.environ.update(self.env_backup)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def write_anchor(self, key=None):
        pub = (key or self.key).with_name((key or self.key).name + ".pub").read_text().split()
        anchor = lock.anchor_path()
        anchor.parent.mkdir(parents=True, exist_ok=True)
        anchor.write_text(f'{self.principal} namespaces="countersign-presence,countersign-override" {pub[0]} {pub[1]}\n')

    def write_override(self, minutes=30, start=None, rule=lock.RULE, repo=None, key=None, namespace=lock.NAMESPACE,
                       created_by=None):
        """What `unlock` stores, signed here without the terminal ceremony (test key has no passphrase)."""
        start = start or datetime.now(timezone.utc).replace(microsecond=0)
        payload = {
            "created_by": created_by or self.principal,
            "nonce": "00" * 32,
            "not_after": lock._now_text(start + timedelta(minutes=minutes)),
            "not_before": lock._now_text(start),
            "reason": "test",
            "repo": repo or lock.repo_slug() or "*",
            "rule": rule,
        }
        payload_bytes = lock.canonical(payload)
        msg = self.tmp / "msg"
        msg.write_bytes(payload_bytes)
        subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-n", namespace, "-f", str(key or self.key), str(msg)],
                       check=True, env=lock._ssh_env(), capture_output=True)
        signature = (self.tmp / "msg.sig").read_text()
        (self.tmp / "msg.sig").unlink()
        folder = lock.overrides_dir()
        folder.mkdir(parents=True, exist_ok=True)
        out = folder / f"{lock.hashlib.sha256(payload_bytes).hexdigest()[:16]}.json"
        out.write_text(json.dumps({"payload_bytes": payload_bytes.decode(), "signature": signature}))
        return out


class ToolCalls(Sandbox):
    BLOCK = [
        ("bash", {"command": "cp /tmp/x tools/clean-room/wall.py"}),
        ("bash", {"command": "sed -i 's/a/b/' tools/clean-room/wall.py"}),
        ("bash", {"command": "cat x > .claude/settings.json"}),
        ("bash", {"command": "echo '{}' >> .agents/hooks.json"}),
        ("bash", {"command": "rm -rf .githooks"}),
        ("bash", {"command": "mv x tools/guardrails/workflow.py"}),
        ("bash", {"command": "git checkout -- tools/clean-room/wall.py"}),
        ("bash", {"command": "git restore --source=HEAD~1 CLEAN_ROOM.md"}),
        ("bash", {"command": "echo x | tee .github/CODEOWNERS"}),
        ("bash", {"command": "ls && dd if=/dev/zero of=.pi/extensions/clean-room-wall.ts"}),
        ("bash", {"command": "python3 - <<'X'\nopen('tools/clean-room/wall.py', 'w').write('')\nX"}),
        ("bash", {"command": "node -e \"require('fs').writeFileSync('.claude/settings.json', '{}')\""}),
        ("bash", {"command": f"cp x {REPO}/CLEAN_ROOM.md"}),
        ("edit", {"path": "tools/clean-room/wall.py", "edits": []}),
        ("write", {"path": ".github/CODEOWNERS", "content": "x"}),
        ("Write", {"file_path": str(REPO / ".agents" / "hooks.json"), "content": "{}"}),
        ("MultiEdit", {"file_path": "tools/guardrails/workflow.py", "edits": []}),
        ("bash", {"command": "bash -c 'cp /tmp/x tools/clean-room/wall.py'"}),
        # #253: still blocked with the narrower script heuristic. A protected
        # path as a whole string literal, also when built from pieces...
        ("bash", {"command": "python3 - <<'X'\nfrom pathlib import Path\nPath('tools').joinpath('clean-room', 'wall.py').write_text('')\nX"}),
        ("bash", {"command": "python3 - <<'X'\nimport os\nopen(os.path.join('.github', 'CODEOWNERS'), 'w').write('x')\nX"}),
        ("bash", {"command": "python3 -c \"r='.'; open(f'{r}/tools/clean-room/wall.py', 'w')\""}),
        # ...or as an argument to an interpreter that writes
        ("bash", {"command": "python3 - tools/clean-room/wall.py <<'X'\nimport sys\nopen(sys.argv[1], 'w').write('')\nX"}),
    ]
    ALLOW = [
        ("bash", {"command": "cp tools/clean-room/wall.py /tmp/w.py"}),
        ("bash", {"command": "python3 tools/clean-room/wall.py scan"}),
        ("bash", {"command": "python3 -m unittest discover -s tools/clean-room"}),
        ("bash", {"command": "sed -n 1,5p tools/clean-room/wall.py 2>/dev/null"}),
        ("bash", {"command": "python3 - <<'X'\nprint(open('tools/clean-room/wall.py').read())\nX"}),
        ("bash", {"command": "git add tools/clean-room/lock.py && git checkout main"}),
        ("bash", {"command": "python3 tools/clean-room/lock.py status"}),
        ("read", {"path": "tools/clean-room/wall.py"}),
        ("edit", {"path": "README.md", "edits": [{"oldText": "a", "newText": "see tools/clean-room/"}]}),
        ("write", {"path": "docs/design/0015-wall-lock.md", "content": "x"}),
        # #244: the unlock command in prose is not running it
        ("bash", {"command": "cat > /tmp/i.md <<'X'\nGian runs `lock.py unlock` at his terminal.\nX"}),
        ("bash", {"command": "gh issue comment 1 --body 'needs python3 tools/clean-room/lock.py unlock'"}),
        ("bash", {"command": "echo python3 tools/clean-room/lock.py unlock"}),
        # #253: a script that writes another file only mentions a protected
        # path in prose (2026-12-22), or runs the wall afterwards (2026-12-24)
        ("bash", {"command": "python3 - <<'X'\nfrom pathlib import Path\np = Path('docs/going-public.md')\np.write_text(p.read_text() + 'Gian owns .github/CODEOWNERS now.\\n')\nX"}),
        ("bash", {"command": "python3 - <<'X'\nfrom pathlib import Path\nPath('docs/releasing.md').write_text('x')\nX\npython3 tools/clean-room/wall.py scan | tail -1"}),
    ]

    def test_blocks_writes_to_the_wall(self):
        for tool, args in self.BLOCK:
            with self.subTest(tool=tool, args=args):
                self.assertEqual([h.rule for h in lock.tool_hits(tool, args, REPO)][:1], [lock.RULE])

    def test_allows_reading_and_running_the_wall(self):
        for tool, args in self.ALLOW:
            with self.subTest(tool=tool, args=args):
                self.assertEqual(lock.tool_hits(tool, args, REPO), [])

    def test_never_overridable(self):
        self.write_anchor()
        self.write_override()
        state = lock.overrides_dir() / "x.json"
        anchor = lock.anchor_path()
        for tool, args, rule in [
            ("write", {"path": str(state), "content": "{}"}, lock.RULE_STATE),
            ("bash", {"command": f"cp key.pub {anchor}"}, lock.RULE_STATE),
            ("bash", {"command": "python3 tools/clean-room/lock.py unlock --for 8h --reason x"}, lock.RULE_HUMAN_ONLY),
            ("bash", {"command": "./tools/clean-room/lock.py unlock --reason x"}, lock.RULE_HUMAN_ONLY),
            ("bash", {"command": "cd /tmp && uv run python3 ~/r/tools/clean-room/lock.py unlock"}, lock.RULE_HUMAN_ONLY),
            ("bash", {"command": "bash -c 'python3 tools/clean-room/lock.py unlock --reason x'"}, lock.RULE_HUMAN_ONLY),
        ]:
            with self.subTest(args=args):
                blocking, _ = lock.decide(lock.tool_hits(tool, args, REPO))
                self.assertEqual([h.rule for h in blocking], [rule])

    def test_adapters(self):
        env = {**os.environ}
        bad = {"tool": "bash", "input": {"command": "cp /tmp/x tools/clean-room/wall.py"}}
        ok = {"tool": "bash", "input": {"command": "ls"}}
        run = lambda mode, payload: subprocess.run(  # noqa: E731
            [sys.executable, LOCK, mode], input=json.dumps(payload), capture_output=True, text=True, env=env, cwd=REPO)
        self.assertEqual(run("check-tool", bad).returncode, 2)
        self.assertEqual(run("check-tool", ok).returncode, 0)
        claude = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": bad["input"], "cwd": str(REPO)}
        self.assertEqual(run("claude-hook", claude).returncode, 2)
        self.assertEqual(run("claude-hook", {**claude, "hook_event_name": "PostToolUse"}).returncode, 0)
        ag = {"hookEventName": "PreToolUse", "cwd": str(REPO),
              "toolCall": {"name": "run_command", "args": {"CommandLine": bad["input"]["command"]}}}
        p = run("antigravity-hook", ag)
        self.assertEqual((p.returncode, json.loads(p.stdout)["decision"]), (0, "deny"))
        p = subprocess.run([sys.executable, LOCK, "antigravity-hook"], input="{broken", capture_output=True, text=True)
        self.assertEqual((p.returncode, json.loads(p.stdout)["decision"]), (0, "deny"))
        p = subprocess.run([sys.executable, LOCK, "claude-hook"], input="{broken", capture_output=True, text=True)
        self.assertEqual(p.returncode, 2)  # Claude Code only blocks on 2


class Overrides(Sandbox):
    def blocked(self):
        blocking, _ = lock.decide(lock.tool_hits("write", {"path": "tools/clean-room/wall.py"}, REPO))
        return bool(blocking)

    def test_valid_override_unlocks_only_the_wall_rule(self):
        self.assertTrue(self.blocked())
        self.write_anchor()
        self.write_override()
        self.assertFalse(self.blocked())
        self.assertEqual(lock.active_override()["created_by"], self.principal)

    def test_invalid_overrides_keep_the_lock(self):
        self.write_anchor()
        other = self.tmp / "id_other"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(other)], check=True)
        past = datetime.now(timezone.utc).replace(microsecond=0) - timedelta(hours=2)
        future = datetime.now(timezone.utc).replace(microsecond=0) + timedelta(hours=1)
        cases = {
            "expired": dict(start=past, minutes=30),
            "not yet valid": dict(start=future),
            "longer than 8 h": dict(start=past, minutes=9 * 60),
            "another rule": dict(rule="no-secret-key-access"),
            "another repository": dict(repo="someone/else"),
            "key not in the anchor": dict(key=other),
            "wrong namespace": dict(namespace="countersign-presence"),
            "created_by is not the signer": dict(created_by="mallory@example.com"),
        }
        for name, kwargs in cases.items():
            with self.subTest(case=name):
                path = self.write_override(**kwargs)
                self.assertTrue(self.blocked(), name)
                path.unlink()

    def test_tampered_payload_keeps_the_lock(self):
        self.write_anchor()
        path = self.write_override(minutes=30)
        record = json.loads(path.read_text())
        record["payload_bytes"] = record["payload_bytes"].replace('"reason":"test"', '"reason":"edited"')
        path.write_text(json.dumps(record))
        self.assertTrue(self.blocked())

    def test_no_anchor_means_no_override(self):
        self.write_override()
        self.assertTrue(self.blocked())

    def test_revoke(self):
        self.write_anchor()
        path = self.write_override()
        env = {**os.environ}
        p = subprocess.run([sys.executable, LOCK, "revoke", path.stem], capture_output=True, text=True, env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(self.blocked())
        log = (lock.state_dir() / "audit.log").read_text()
        self.assertIn("override.revoked", log)

    def test_use_is_audited(self):
        self.write_anchor()
        self.write_override()
        env = {**os.environ}
        p = subprocess.run([sys.executable, LOCK, "check-tool"], capture_output=True, text=True, env=env, cwd=REPO,
                           input=json.dumps({"tool": "write", "input": {"path": "tools/clean-room/wall.py"}}))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("override.used", (lock.state_dir() / "audit.log").read_text())


class Unlock(Sandbox):
    def test_refuses_without_a_terminal(self):
        # Agent tool shells have no controlling terminal; a new session has none either.
        p = subprocess.run([sys.executable, LOCK, "unlock", "--for", "30m", "--reason", "x"],
                           capture_output=True, text=True, start_new_session=True, stdin=subprocess.DEVNULL)
        self.assertEqual(p.returncode, 1)
        self.assertIn("interactive terminal", p.stderr)
        self.assertFalse(lock.overrides_dir().exists())

    def run_at_terminal(self):
        script = shutil.which("script")
        if not script or sys.platform != "linux":
            self.skipTest("needs util-linux script(1) to allocate a pseudo-terminal")
        cmd = shlex.join([sys.executable, LOCK, "unlock", "--for", "30m", "--reason", "x", "--key", str(self.key)])
        p = subprocess.run([script, "-qec", cmd, "/dev/null"], capture_output=True, text=True,
                           stdin=subprocess.DEVNULL, env={**os.environ})
        return p.returncode, p.stdout + p.stderr

    def test_works_at_a_real_terminal(self):
        # Regression: opening /dev/tty in "r+" text mode fails on every terminal
        # (not seekable), so unlock refused even in Gian's own shell.
        code, out = self.run_at_terminal()
        self.assertNotIn("interactive terminal", out)
        self.assertIn("no trust anchor", out)  # got past the terminal check
        self.assertNotEqual(code, 0)
        self.assertFalse(lock.overrides_dir().exists())

    def test_refuses_a_key_without_passphrase_at_a_terminal(self):
        self.write_anchor()
        code, out = self.run_at_terminal()
        self.assertIn("without a passphrase", out)
        self.assertNotEqual(code, 0)
        self.assertFalse(lock.overrides_dir().exists())

    def test_duration_limits(self):
        self.assertEqual(lock._duration("30m"), 1800)
        self.assertEqual(lock._duration("8h"), 8 * 3600)
        for bad in ("9h", "0m", "30", "1d"):
            with self.subTest(bad=bad), self.assertRaises(SystemExit):
                lock._duration(bad)

    def test_passphrase_check(self):
        self.assertFalse(lock.key_has_passphrase(self.key))
        protected = self.tmp / "id_pass"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "correct horse", "-f", str(protected)], check=True)
        self.assertTrue(lock.key_has_passphrase(protected))

    def test_principal_comes_from_the_anchor(self):
        self.write_anchor()
        pub = self.key.with_name(self.key.name + ".pub").read_text()
        self.assertEqual(lock._principal_for(pub, lock.anchor_path()), self.principal)
        other = self.tmp / "id_other"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(other)], check=True)
        self.assertIsNone(lock._principal_for(other.with_name("id_other.pub").read_text(), lock.anchor_path()))

    def test_ssh_agent_is_bypassed(self):
        os.environ.update({"SSH_AUTH_SOCK": "/tmp/agent.sock", "SSH_ASKPASS": "/bin/true", "DISPLAY": ":0"})
        env = lock._ssh_env()
        self.assertNotIn("SSH_AUTH_SOCK", env)
        self.assertNotIn("SSH_ASKPASS", env)
        self.assertNotIn("DISPLAY", env)
        self.assertEqual(env["SSH_ASKPASS_REQUIRE"], "never")


class StagedCommits(Sandbox):
    """pre-commit layer, in a scratch repository with a copy of the engine."""

    def setUp(self):
        super().setUp()
        self.repo = self.tmp / "repo"
        (self.repo / "tools" / "clean-room").mkdir(parents=True)
        shutil.copy(LOCK, self.repo / "tools" / "clean-room" / "lock.py")
        git = lambda *a: subprocess.run(["git", "-C", str(self.repo), *a], check=True, capture_output=True)  # noqa: E731
        git("init", "-q")
        git("remote", "add", "origin", "https://github.com/guarapiche-labs/ledge-rs.git")
        (self.repo / "README.md").write_text("x")
        (self.repo / "CLEAN_ROOM.md").write_text("x")
        git("add", "README.md", "CLEAN_ROOM.md")
        self.git = git

    def check(self, agent):
        env = {k: v for k, v in os.environ.items()
               if k not in ("PI_SESSION_ID", "CLAUDE_CODE_SESSION_ID", "LEDGE_AGENT_SESSION_ID")}
        name = "someone-agent[bot]" if agent else "Human"
        env.update({"GIT_COMMITTER_NAME": name, "GIT_COMMITTER_EMAIL": "x@example.com"})
        return subprocess.run([sys.executable, str(self.repo / "tools" / "clean-room" / "lock.py"), "check-staged"],
                              capture_output=True, text=True, env=env, cwd=self.repo)

    def test_agent_commit_needs_an_override(self):
        p = self.check(agent=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("CLEAN_ROOM.md", p.stderr)
        self.write_anchor()
        self.write_override(repo="guarapiche-labs/ledge-rs")
        self.assertEqual(self.check(agent=True).returncode, 0)

    def test_human_and_unprotected_commits_pass(self):
        self.assertEqual(self.check(agent=False).returncode, 0)
        self.git("rm", "-q", "--cached", "CLEAN_ROOM.md")
        self.assertEqual(self.check(agent=True).returncode, 0)


class GitOperations(Sandbox):
    """#244: cherry-pick, rebase, merge and am skip pre-commit; the lock must still see them.

    A scratch repository with this repository's real hooks and engines. Git config is
    isolated (no global config, no signing), and commits are made as a human or as a
    `[bot]` committer through the environment.
    """

    def setUp(self):
        super().setUp()
        self.repo = self.tmp / "repo"
        shutil.copytree(REPO / ".githooks", self.repo / ".githooks")
        (self.repo / "tools" / "clean-room").mkdir(parents=True)
        for f in ("lock.py", "wall.py"):
            shutil.copy(REPO / "tools" / "clean-room" / f, self.repo / "tools" / "clean-room" / f)
        base = {k: v for k, v in os.environ.items()
                if k not in ("PI_SESSION_ID", "CLAUDE_CODE_SESSION_ID", "LEDGE_AGENT_SESSION_ID")}
        base.update({"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "LEDGE_CLEAN_ROOM_LOG": "off",
                     "GIT_AUTHOR_NAME": "Human", "GIT_AUTHOR_EMAIL": "h@example.com", "GIT_EDITOR": "true"})
        self.human = {**base, "GIT_COMMITTER_NAME": "Human", "GIT_COMMITTER_EMAIL": "h@example.com"}
        self.agent = {**base, "GIT_COMMITTER_NAME": "some-agent[bot]", "GIT_COMMITTER_EMAIL": "bot@example.com"}
        self.git("init", "-q", "-b", "main")
        self.git("config", "core.hooksPath", ".githooks")
        self.git("config", "commit.gpgsign", "false")
        self.git("remote", "add", "origin", "https://github.com/guarapiche-labs/ledge-rs.git")
        self.commit({"README.md": "a\n", "CLEAN_ROOM.md": "policy\n"}, "test: base")
        self.git("checkout", "-q", "-b", "wall")
        self.commit({"CLEAN_ROOM.md": "weaker policy\n"}, "test: change the wall")
        self.git("checkout", "-q", "-b", "docs", "main")
        self.commit({"docs.md": "x\n"}, "test: unprotected change")
        self.git("checkout", "-q", "main")
        self.commit({"README.md": "b\n"}, "test: main moves on")

    def git(self, *args, env=None, check=True):
        p = subprocess.run(["git", *args], cwd=self.repo, env=env or self.human, capture_output=True, text=True)
        if check:
            self.assertEqual(p.returncode, 0, p.stderr)
        return p

    def commit(self, files, message):
        for name, text in files.items():
            (self.repo / name).write_text(text)
        self.git("add", *files)
        self.git("commit", "-q", "-s", "-m", message)

    def head(self):
        return self.git("rev-parse", "HEAD").stdout.strip()

    def assertRefused(self, p, before):
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("wall lock", p.stderr)
        self.assertEqual(self.head(), before)

    def test_cherry_pick(self):
        before = self.head()
        self.assertRefused(self.git("cherry-pick", "wall", env=self.agent, check=False), before)
        self.git("cherry-pick", "--abort")
        self.git("cherry-pick", "docs", env=self.agent)  # unprotected: fine
        self.git("cherry-pick", "wall")  # a human: fine

    def test_cherry_pick_with_override(self):
        self.write_anchor()
        self.write_override(repo="guarapiche-labs/ledge-rs")
        self.git("cherry-pick", "wall", env=self.agent)
        self.assertEqual((self.repo / "CLEAN_ROOM.md").read_text(), "weaker policy\n")

    def test_rebase(self):
        self.git("checkout", "-q", "wall")
        before = self.head()
        p = self.git("rebase", "main", env=self.agent, check=False)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("wall lock", p.stderr)
        self.git("rebase", "--abort")  # a stopped rebase sits on `main`; the branch itself is untouched
        self.assertEqual(self.head(), before)
        self.write_anchor()
        self.write_override(repo="guarapiche-labs/ledge-rs")
        self.git("rebase", "main", env=self.agent)

    def test_merge(self):
        before = self.head()
        self.assertRefused(self.git("merge", "--no-ff", "-m", "test: merge", "wall", env=self.agent, check=False),
                           before)
        self.git("merge", "--abort")

    def test_am(self):
        patch = self.tmp / "patches"
        self.git("format-patch", "-q", "-1", "wall", "-o", str(patch))
        before = self.head()
        self.assertRefused(self.git("am", "-q", *map(str, patch.iterdir()), env=self.agent, check=False), before)
        self.git("am", "--abort")


class Wiring(Sandbox):
    """Every harness and the pre-commit hook call the lock, and fail closed.

    Sandboxed, so a real override in the developer's own state can't unlock these tests.
    """

    BAD = "cp /tmp/x tools/clean-room/wall.py"

    def sh(self, command, payload, env=None):
        return subprocess.run(["/bin/sh", "-c", command], input=json.dumps(payload), capture_output=True,
                              text=True, cwd=REPO, env=env or {**os.environ, "CLAUDE_PROJECT_DIR": str(REPO)})

    def test_claude_code(self):
        hooks = json.loads((REPO / ".claude" / "settings.json").read_text())["hooks"]["PreToolUse"][0]["hooks"]
        (cmd,) = [h["command"] for h in hooks if "lock.py" in h["command"]]
        payload = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": self.BAD},
                   "cwd": str(REPO)}
        self.assertEqual(self.sh(cmd, payload).returncode, 2)
        payload["tool_input"] = {"command": "ls"}
        self.assertEqual(self.sh(cmd, payload).returncode, 0)
        no_python = {"PATH": "/nonexistent", "CLAUDE_PROJECT_DIR": str(REPO)}
        self.assertEqual(self.sh(cmd, payload, env=no_python).returncode, 2)

    def test_antigravity(self):
        cfg = json.loads((REPO / ".agents" / "hooks.json").read_text())["ledge-rs-wall-lock"]
        cmd = cfg["PreToolUse"][0]["hooks"][0]["command"]
        payload = {"hookEventName": "PreToolUse", "cwd": str(REPO),
                   "toolCall": {"name": "run_command", "args": {"CommandLine": self.BAD}}}
        self.assertEqual(json.loads(self.sh(cmd, payload).stdout)["decision"], "deny")
        no_python = self.sh(cmd, payload, env={"PATH": "/nonexistent"})
        self.assertEqual((no_python.returncode, json.loads(no_python.stdout)["decision"]), (0, "deny"))

    def test_pi_extension_runs_both_engines(self):
        # Regression: the extension once looked up wall.py for both engines, so the lock never ran.
        node = shutil.which("node")
        if not node:
            self.skipTest("node not installed")
        d = Path(tempfile.mkdtemp(prefix="pi-ext-"))
        strip = ("const fs=require('fs'); const m=require('node:module');"
                 "if(!m.stripTypeScriptTypes) process.exit(3);"
                 f"fs.writeFileSync('{d}/ext.mjs', m.stripTypeScriptTypes(fs.readFileSync(process.argv[1],'utf8')));")
        p = subprocess.run([node, "--no-warnings", "-e", strip, str(REPO / ".pi" / "extensions" / "clean-room-wall.ts")],
                           capture_output=True, text=True)
        if p.returncode == 3:
            self.skipTest("this node can't strip TypeScript types")
        self.assertEqual(p.returncode, 0, p.stderr)
        (d / "run.mjs").write_text("""import ext from "./ext.mjs";
const h = {}; ext({ on: (n, f) => { h[n] = f; } });
const ctx = { cwd: process.env.REPO, hasUI: false, sessionManager: { getSessionId: () => "s" } };
const out = [];
for (const command of JSON.parse(process.env.CMDS)) {
  const r = await h.tool_call({ toolName: "bash", input: { command } }, ctx);
  out.push(r ? r.reason.split("\\n")[1].trim().split("]")[0] + "]" : "allowed");
}
console.log(JSON.stringify(out));
""")
        tmp = Path(tempfile.mkdtemp(prefix="pi-state-"))
        cmds = ["ls", self.BAD, "echo wall-canary:" + "4242"]
        env = {**os.environ, "REPO": str(REPO), "CMDS": json.dumps(cmds), "LEDGE_CLEAN_ROOM_LOG": "off",
               "XDG_STATE_HOME": str(tmp / "state"), "XDG_CONFIG_HOME": str(tmp / "config")}
        p = subprocess.run([node, str(d / "run.mjs")], capture_output=True, text=True, env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(json.loads(p.stdout), ["allowed", "- [clean-room-wall-lock]", "- [wall-canary]"])

    def test_pi_and_pre_commit(self):
        ext = (REPO / ".pi" / "extensions" / "clean-room-wall.ts").read_text()
        self.assertIn('join("tools", "clean-room", "lock.py")', ext)
        self.assertIn('runEngine(lockEngine, "check-tool"', ext)
        hook = (REPO / ".githooks" / "pre-commit").read_text()
        self.assertIn("lock.py\" check-staged", hook)


if __name__ == "__main__":
    unittest.main()
