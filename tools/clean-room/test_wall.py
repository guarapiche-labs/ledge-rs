"""Tests for the clean-room wall. Run: python3 -m unittest discover tools/clean-room"""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import wall  # noqa: E402

WALL = str(Path(__file__).parent / "wall.py")

# Engine runs in these tests log to a scratch file, never to the user's own log.
_SCRATCH = tempfile.mkdtemp(prefix="wall-test-")
os.environ["LEDGE_CLEAN_ROOM_LOG"] = os.path.join(_SCRATCH, "verdicts.jsonl")

MUST_BLOCK = [
    "git clone https://github.com/treeverse/lakeFS.git",
    "git clone git@github.com:treeverse/lakeFS",
    "cd /tmp && git fetch https://github.com/treeverse/lakefs main",
    "gh repo clone treeverse/lakeFS",
    "gh search code 'Graveler' --repo treeverse/lakeFS",
    "gh search code merge --owner treeverse",
    "gh api repos/treeverse/lakeFS/contents/pkg/graveler",
    "gh api repos/treeverse/lakeFS/tarball/v1.80.0",
    "gh api repos/treeverse/lakeFS/pulls/10536/files",
    "curl https://api.github.com/repos/treeverse/lakeFS/git/trees/master",
    "curl -L https://github.com/{T}/{L}/archive/refs/tags/v1.86.0.tar.gz",
    "https://github.com/{T}/{L}/blob/master/pkg/graveler/graveler.go",
    "https://github.com/{T}/{L}/tree/v1.86.0/pkg",
    "https://github.com/{T}/{L}/blob/master/api/swagger.yml",
    "https://github.com/{T}/{L}/pull/10536/files",
    "https://github.com/{T}/{L}/commit/abc123",
    "https://raw.githubusercontent.com/treeverse/lakeFS/master/pkg/kv/store.go",
    "https://codeload.github.com/{T}/{L}/zip/master",
    "go get github.com/treeverse/lakefs@v1.86.0",
    "go mod download github.com/treeverse/lakefs",
    "/home/u/go/pkg/mod/github.com/treeverse/lake!f!s@v1.86.0/pkg/graveler",
    "https://pkg.go.dev/github.com/{T}/{L}/pkg/graveler",
    "https://deepwiki.com/treeverse/lakeFS",
    "https://sourcegraph.com/github.com/treeverse/lakeFS",
    "https://github1s.com/treeverse/lakeFS",
    "pip download lakefs-sdk==1.86.0",
    "uv pip install lakefs",
    "uv run --with lakefs python x.py",
    "npm pack @treeverse/lakefs-client",
    ".venv/lib/python3.12/site-packages/lakefs_sdk/api/branches_api.py",
    'import "github.com/{T}/{L}/pkg/graveler"',
    "Licensor: {T}, Inc.",
    "curl -O https://docs.lakefs.io/assets/v1.89/swagger.yml",
    "curl http://localhost:8000/swagger.json",
    "cat lakefs-openapi.yaml",
    "docker run treeverse/lakefs:1.87.0 run --quickstart",
    "docker run treeverse/lakefs:latest run",
    "docker pull treeverse/lakefs",
    "docker run -it treeverse/lakefs:2.0.1",
    "curl -LO https://github.com/{T}/{L}/releases/download/v1.90.0/{L}_1.90.0_Linux_x86_64.tar.gz",
]

MUST_ALLOW = [
    "https://docs.lakefs.io/concepts/architecture/",
    "https://lakefs.io/blog/",
    "https://github.com/treeverse/lakeFS",
    "https://github.com/{T}/{L}/pull/10536",
    "https://github.com/{T}/{L}/blob/master/LICENSE",
    "https://github.com/{T}/{L}/blob/master/README.md",
    "https://raw.githubusercontent.com/treeverse/lakeFS/master/LICENSE",
    "gh api repos/treeverse/lakeFS/releases/latest",
    "gh api repos/treeverse/lakeFS/readme",
    "cargo add deltalake-lakefs",
    "git clone https://github.com/delta-io/delta-rs",
    "ledge is lakeFS-compatible",
    "pip install lakefsx",
    "crates/ledge-rs-server/openapi.yaml",
]

# Newer fixtures use placeholders, so neither this file nor the agent editing it
# spells a blocked string (the wall checks every tool call, including edits to
# this file). {T} is the upstream organisation, {L} the product name, and {RID}
# a GitHub API path by numeric repository ID.
_PLACEHOLDERS = {"{T}": "tree" + "verse", "{L}": "lake" + "fs", "{RID}": "repositories/" + "123456"}


def expand(text):
    for key, value in _PLACEHOLDERS.items():
        text = text.replace(key, value)
    return text


# Gian, 2026-12-22 (#231): no lakeFS release of any version is used, plus the
# bypasses an external review of the wall found.
MUST_BLOCK_EXPANDED = [
    # container images, any version, tag, digest or registry
    "docker run --rm -p 8000:8000 {T}/{L}:1.86.0 run --quickstart",
    "docker run {T}/{L}:1.8.2",
    "docker run docker.io/{T}/{L}:1.86.0",
    "docker pull docker.io/{T}/{L}:latest",
    "podman pull ghcr.io/{T}/{L}",
    "docker run {T}/{L}:master",
    "docker run {T}/{L}:2",
    "docker pull {T}/{L}@sha256:0123abcd",
    "docker run {T}/{L}-enterprise:1.0.0",
    "kind load docker-image {T}/{L}",
    "services:\n  lake:\n    image: {T}/{L}\n",
    "FROM {T}/{L}:1.80.0\n",
    # release binaries, archives, charts and packages
    "curl -LO https://github.com/{T}/{L}/releases/download/v1.86.0/{L}_1.86.0_Linux_x86_64.tar.gz",
    "curl -LO https://github.com/{T}/{L}/releases/latest/download/checksums.txt",
    "gh release download v1.86.0 -R {T}/{L}",
    "gh api repos/{T}/{L}/releases/assets/123",
    "tar xzf {L}_1.80.0_linux_amd64.tar.gz",
    "helm repo add {L} https://charts.{L}.io",
    "helm install demo {L}/{L}",
    "brew install {L}",
    # GitHub diffs, patches, GraphQL and API routes
    "curl https://github.com/{T}/{L}/pull/10536.diff",
    "curl https://github.com/{T}/{L}/pull/10536.patch",
    "curl https://patch-diff.githubusercontent.com/raw/{T}/{L}/pull/10536.diff",
    "gh pr diff 10536 --repo https://github.com/{T}/{L}",
    "gh pr checkout 10536 -R {T}/{L}",
    "gh pr view 10536 -R {T}/{L} --json files",
    "gh pr view 10536 --json commits,files -R {T}/{L}",
    "gh api graphql -f query='{ repository(owner:\"{T}\", name:\"{L}\") { object(expression:\"master:x\") { ... on Blob { text } } } }'",
    "curl -H 'Accept: application/vnd.github.v3.diff' https://api.github.com/repos/{T}/{L}/pulls/10536",
    "curl https://api.github.com/{RID}/contents/README.md",
    "git archive --remote=https://github.com/{T}/{L}.git HEAD",
    # forks and sibling repositories
    "git clone https://github.com/someuser/{L}",
    "https://github.com/{T}/{L}-samples/blob/main/x.py",
    "https://raw.githubusercontent.com/someuser/{L}/main/x.go",
    # disguises
    "curl https://raw.githubusercontent.com/{T}/lake%46S/master/x.go",
    "git \\\nclone https://github.com/{T}/{L}",
    "git clone https://github.com/tree'verse'/{L}",
    # client packages and wrappers that install them
    "uv pip install {L}-spec",
    "pip install {L}-enterprise-sdk",
    "uvx --from {L} python -c 1",
    "conda install -c conda-forge {L}-sdk",
    "npx @{T}/{L}-client",
    "curl https://pypi.org/pypi/{L}-sdk/json",
    "curl https://files.pythonhosted.org/packages/ab/cd/{L}_sdk-1.0.0.tar.gz",
    "curl https://cdn.jsdelivr.net/gh/{T}/{L}@master/README.md",
    "curl -O https://{T}-clients-us-east.s3.amazonaws.com/hadoop/x.jar",
    "mvn dependency:get -Dartifact=io.{L}:hadoop-{L}-assembly:0.2.4",
    ".venv/lib/python3.12/site-packages/{L}_spec/__init__.py",
    # generated reference docs
    "https://docs.{L}.io/reference/api.html",
    "https://docs.{L}.io/latest/reference/api/",
    "https://pydocs-sdk.{L}.io/",
    # content: source text, by fingerprint (#233)
    'import (\n\t"context"\n\n\t"github.com/{T}/{L}"\n)\n',
    "module github.com/{T}/{L}\n\ngo 1.22\n",
    "// comment\npackage graveler\n\nimport \"context\"\n",
    "// Copyright (c) 2021 {T} Labs Ltd.\n",
    "# Copyright 2020-2024, {T}\n",
    "openapi: 3.0.0\ninfo:\n  title: {L} API\n",
    '{"openapi": "3.0.0", "info": {"title": "{L} API"}}',
    '"""\n    {L} API\n\n    The version of the OpenAPI document: 1.0.0\n    Generated by OpenAPI Generator (https://openapi-generator.tech)\n"""',
    # looking inside a binary
    "strings ./{L} | grep -i commit",
    "objdump -d /usr/local/bin/{L}",
    "go tool objdump ./{L}",
]

MUST_ALLOW_EXPANDED = [
    # citing the upstream repository in prose or by issue number
    "See {T}/{L} issue #10536",
    "gh issue view 9760 -R {T}/{L}",
    "https://github.com/{T}/{L}/pull/10536",
    "https://github.com/{T}/{L}/releases/tag/v1.87.0",
    "gh api repos/{T}/{L}/pulls/10536",
    # the two files we may read, in their usual URL forms
    "https://github.com/{T}/{L}/blob/master/LICENSE?raw=true",
    "https://github.com/{T}/{L}/blob/master/README.md?plain=1",
    "https://raw.githubusercontent.com/{T}/{L}/refs/heads/master/LICENSE",
    # prose docs
    "https://docs.{L}.io/understand/model/",
    # our own work
    "gh pr diff 12",
    "git fetch origin compat/{L}-rest-54",
    "helm install ledge deploy/helm/ledge",
    "podman run ghcr.io/guarapiche-labs/ledge-rs:0.1.0",
    "https://github.com/delta-io/delta-rs/tree/main/crates/{L}",
    "error strings compatible with {L}",
    "from {T}/{L} we take only the ideas",
    "closes GraphQL file and blob queries against {T}/{L} in the wall",
    # content rules must not fire on prose or on our own code
    "the {L} API is described on the docs site",
    "Graveler is the name the {L} docs give its versioning engine",
    "// Copyright (c) 2026 the ledge-rs contributors",
    "openapi: 3.1.0\ninfo:\n  title: ledge\n",
    "module github.com/guarapiche-labs/ledge-rs-go\n",
]


class WallRules(unittest.TestCase):
    def test_blocks(self):
        for text in MUST_BLOCK:
            with self.subTest(text=text):
                self.assertTrue(wall.find(expand(text)), f"should block: {text}")

    def test_allows(self):
        for text in MUST_ALLOW:
            with self.subTest(text=text):
                self.assertEqual(wall.find(expand(text)), [], f"should allow: {text}")

    def test_blocks_expanded(self):
        for fixture in MUST_BLOCK_EXPANDED:
            with self.subTest(fixture=fixture):
                self.assertTrue(wall.find(expand(fixture)), f"should block: {fixture}")

    def test_every_blocked_fixture_names_a_known_name(self):
        # find() skips its normalized pass when no such name appears; a rule
        # that can match without one needs _NAMES widened first.
        for text in [expand(f) for f in MUST_BLOCK + MUST_BLOCK_EXPANDED]:
            with self.subTest(text=text):
                self.assertTrue(wall._NAMES.search(wall._normalized(text)))

    def test_allows_expanded(self):
        for fixture in MUST_ALLOW_EXPANDED:
            with self.subTest(fixture=fixture):
                hits = [h.rule.id for h in wall.find(expand(fixture))]
                self.assertEqual(hits, [], f"should allow: {fixture}")


def run(cmd, payload, env=None):
    data = payload if isinstance(payload, str) else json.dumps(payload)
    return subprocess.run([sys.executable, WALL, cmd], input=data, capture_output=True, text=True, env=env)


class VerdictLog(unittest.TestCase):
    """CLEAN_ROOM.md "Evidence": an append-only, hash-chained record of every decision."""

    def setUp(self):
        self.log = Path(tempfile.mkdtemp(prefix="wall-log-")) / "sub" / "verdicts.jsonl"
        self.env = {**os.environ, "LEDGE_CLEAN_ROOM_LOG": str(self.log), "PI_SESSION_ID": "sess-1"}

    def entries(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_every_hook_call_is_recorded_without_its_input(self):
        secret = "ls /home/someone/private-path"
        self.assertEqual(run("check-tool", {"tool": "bash", "input": {"command": secret}}, self.env).returncode, 0)
        blocked = {"tool": "bash", "input": {"command": expand("git clone https://github.com/{T}/{L}")}}
        self.assertEqual(run("check-tool", blocked, self.env).returncode, 2)
        run("check-text", "output", self.env)
        first, second, third = self.entries()
        self.assertEqual((first["verdict"], second["verdict"], third["verdict"]), ("allow", "block", "allow"))
        self.assertEqual(second["rules"], ["git-clone"])
        self.assertEqual((first["adapter"], first["session"], first["event"], first["tool"]),
                         ("pi", "sess-1", "tool_call", "bash"))
        self.assertEqual(third["event"], "tool_result")
        self.assertEqual(first["engine"], wall._engine_hash())
        self.assertNotIn("private-path", self.log.read_text())  # only a hash of the input
        self.assertEqual(oct(self.log.stat().st_mode & 0o777), oct(0o600))
        self.assertEqual(run("verify-log", "", self.env).returncode, 0)

    def test_harness_sessions_come_from_the_payload(self):
        run("claude-hook", {"hook_event_name": "PreToolUse", "session_id": "claude-9", "tool_name": "Bash",
                            "tool_input": {"command": "ls"}}, self.env)
        run("antigravity-hook", {"hookEventName": "PreToolUse", "conversationId": "ag-7",
                                 "toolCall": {"name": "run_command", "args": {}}}, self.env)
        run("antigravity-hook", "{not json", self.env)
        claude, ag, broken = self.entries()
        self.assertEqual((claude["adapter"], claude["session"], claude["tool"]), ("claude-code", "claude-9", "Bash"))
        self.assertEqual((ag["adapter"], ag["session"], ag["tool"]), ("antigravity", "ag-7", "run_command"))
        self.assertEqual(broken["verdict"], "error")  # denied by the adapter itself

    def test_canary_is_blocked_and_recorded(self):
        p = run("check-tool", {"tool": "bash", "input": {"command": "echo wall-canary:" + "1542"}}, self.env)
        self.assertEqual(p.returncode, 2)
        self.assertIn("wall-canary", p.stderr)
        self.assertEqual(self.entries()[-1]["rules"], ["wall-canary"])
        # The documented form (placeholder digits) is not itself a canary.
        self.assertEqual(wall.find("echo wall-canary:HHMM"), [])

    def test_tampering_breaks_the_chain(self):
        for _ in range(3):
            run("check-text", "x", self.env)
        lines = self.log.read_text().splitlines()
        lines[1] = lines[1].replace('"allow"', '"block"')
        self.log.write_text("\n".join(lines) + "\n")
        p = run("verify-log", "", self.env)
        self.assertEqual(p.returncode, 2)
        self.assertIn("line 3", p.stderr)

    def test_concurrent_writers_keep_the_chain(self):
        procs = [subprocess.Popen([sys.executable, WALL, "check-text"], stdin=subprocess.PIPE, env=self.env)
                 for _ in range(16)]
        for p in procs:
            p.communicate(b"x")
        self.assertEqual(len(self.entries()), 16)
        self.assertEqual(run("verify-log", "", self.env).returncode, 0)

    def test_logging_never_changes_a_verdict(self):
        env = {**self.env, "LEDGE_CLEAN_ROOM_LOG": "/dev/null/cannot/write"}
        self.assertEqual(run("check-text", "fine", env).returncode, 0)
        blocked = {"tool": "bash", "input": {"command": expand("git clone https://github.com/{T}/{L}")}}
        self.assertEqual(run("check-tool", blocked, env).returncode, 2)
        off = {**self.env, "LEDGE_CLEAN_ROOM_LOG": "off"}
        self.assertEqual(run("check-text", "fine", off).returncode, 0)
        self.assertFalse(self.log.exists())


class SessionTrailer(unittest.TestCase):
    """.githooks/prepare-commit-msg adds Agent-Session-ID inside an agent session only."""

    HOOK = str(Path(__file__).resolve().parents[2] / ".githooks" / "prepare-commit-msg")

    def run_hook(self, env_extra, source=None):
        d = tempfile.mkdtemp(prefix="trailer-")
        subprocess.run(["git", "init", "-q", d], check=True)
        msg = Path(d) / "MSG"
        msg.write_text("feat: x\n\nSigned-off-by: A <a@example.com>\n")
        env = {k: v for k, v in os.environ.items()
               if k not in ("PI_SESSION_ID", "CLAUDE_CODE_SESSION_ID", "LEDGE_AGENT_SESSION_ID")}
        args = [self.HOOK, str(msg)] + ([source] if source else [])
        subprocess.run(args, check=True, cwd=d, env={**env, **env_extra})
        return msg.read_text()

    def test_trailer(self):
        out = self.run_hook({"PI_SESSION_ID": "abc"}, "message")
        self.assertIn("Signed-off-by: A <a@example.com>\nAgent-Session-ID: abc\n", out)  # one trailer block
        self.assertIn("Agent-Session-ID: c1", self.run_hook({"CLAUDE_CODE_SESSION_ID": "c1"}))
        self.assertNotIn("Agent-Session-ID", self.run_hook({}))
        self.assertNotIn("Agent-Session-ID", self.run_hook({"PI_SESSION_ID": "abc"}, "merge"))

    def test_log_head_anchor(self):
        log = Path(tempfile.mkdtemp(prefix="anchor-")) / "verdicts.jsonl"
        env = {**os.environ, "LEDGE_CLEAN_ROOM_LOG": str(log)}
        run("check-text", "x", env)
        head = run("log-head", "", env).stdout.strip()
        self.assertEqual(len(head), 64)
        out = self.run_hook({"PI_SESSION_ID": "abc", "LEDGE_CLEAN_ROOM_LOG": str(log)})
        self.assertIn(f"Clean-Room-Log-Head: {head}", out)
        empty = str(log.parent / "none.jsonl")
        self.assertNotIn("Clean-Room-Log-Head", self.run_hook({"PI_SESSION_ID": "abc", "LEDGE_CLEAN_ROOM_LOG": empty}))


class WallAdapters(unittest.TestCase):
    def test_check_tool_nested_input(self):
        p = run("check-tool", {"tool": "bash", "input": {"command": "git clone https://github.com/treeverse/lakeFS"}})
        self.assertEqual(p.returncode, 2)
        self.assertIn("git-clone", p.stderr)

    def test_check_tool_allows(self):
        p = run("check-tool", {"tool": "bash", "input": {"command": "cargo test"}})
        self.assertEqual(p.returncode, 0, p.stderr)

    def test_check_text_ignores_access_only(self):
        # Mentioning a docs page in output is fine; only source text is redacted.
        self.assertEqual(run("check-text", "see https://docs.lakefs.io").returncode, 0)
        self.assertEqual(run("check-text", expand('import "github.com/{T}/{L}/pkg/kv"')).returncode, 2)

    def test_claude_hook_events(self):
        pre = {"hook_event_name": "PreToolUse", "tool_name": "WebFetch",
               "tool_input": {"url": expand("https://github.com/{T}/{L}/tree/master/pkg")}}
        self.assertEqual(run("claude-hook", pre).returncode, 2)
        prompt = {"hook_event_name": "UserPromptSubmit", "prompt": expand("Licensed Work: {L} ...")}
        self.assertPromptBlocked(run("claude-hook", prompt))
        ok = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}}
        self.assertEqual(run("claude-hook", ok).returncode, 0)

    def test_prompts_check_every_rule(self):
        # A link pasted into a prompt is refused like a fetch; the same text in
        # tool output (a page that merely mentions it) is not redacted.
        link = expand("see https://github.com/{T}/{L}/pull/10536.diff")
        self.assertEqual(run("check-prompt", link).returncode, 2)
        self.assertEqual(run("check-text", link).returncode, 0)
        self.assertEqual(run("check-prompt", "fix the tests").returncode, 0)
        prompt = {"hook_event_name": "UserPromptSubmit", "prompt": link}
        self.assertPromptBlocked(run("claude-hook", prompt))
        clean = run("claude-hook", {"hook_event_name": "UserPromptSubmit", "prompt": "fix the tests"})
        self.assertEqual((clean.returncode, clean.stdout), (0, ""))

    def assertPromptBlocked(self, p):
        # https://code.claude.com/docs/en/hooks (read 2026-12-22): JSON decision, exit 0.
        self.assertEqual(p.returncode, 0, p.stderr)
        out = json.loads(p.stdout)
        self.assertEqual(out["decision"], "block")
        self.assertTrue(out["hookSpecificOutput"]["suppressOriginalPrompt"])

    def test_claude_post_tool_use_redacts_keeping_shape(self):
        # Claude Code only uses a replacement that keeps the tool's output shape.
        source = expand('package kv\n\nimport "github.com/{T}/{L}/pkg/kv"\n') + "x" * 200
        response = {"stdout": source, "stderr": "", "interrupted": False, "isImage": False}
        p = run("claude-hook", {"hook_event_name": "PostToolUse", "tool_name": "Bash",
                                "tool_input": {"command": "cat x.go"}, "tool_response": response})
        self.assertEqual(p.returncode, 0, p.stderr)
        out = json.loads(p.stdout)
        self.assertIs(out["continue"], False)
        replaced = out["hookSpecificOutput"]["updatedToolOutput"]
        self.assertEqual(replaced, {"stdout": wall._REDACTED, "stderr": "", "interrupted": False, "isImage": False})
        self.assertNotIn("pkg/kv", p.stdout)
        # A plain string output (a failed call) is replaced by a string.
        p = run("claude-hook", {"hook_event_name": "PostToolUse", "tool_name": "Bash",
                                "tool_response": expand('import "github.com/{T}/{L}/pkg/kv"')})
        self.assertEqual(json.loads(p.stdout)["hookSpecificOutput"]["updatedToolOutput"], wall._REDACTED)
        # Clean output: no JSON, so Claude Code keeps the original.
        p = run("claude-hook", {"hook_event_name": "PostToolUse", "tool_name": "Bash",
                                "tool_response": {"stdout": "ok", "stderr": ""}})
        self.assertEqual((p.returncode, p.stdout), (0, ""))

    def test_claude_engine_error_blocks(self):
        # Claude Code treats exit 1 as a non-blocking error, so the wall must exit 2.
        self.assertEqual(run("claude-hook", "not json").returncode, 2)

    def test_bad_input_fails_closed(self):
        self.assertEqual(run("check-tool", "not json").returncode, 1)


def claude_commands():
    """(event, command, handler) for every hook in .claude/settings.json."""
    cfg = json.loads((REPO / ".claude" / "settings.json").read_text())["hooks"]
    return [(event, h["command"], h) for event, groups in cfg.items() for g in groups for h in g["hooks"]]


class ClaudeCodeSettings(unittest.TestCase):
    """Contract from https://code.claude.com/docs/en/hooks (read 2026-12-22)."""

    def test_every_guard_hook_blocks_on_failure(self):
        cmds = claude_commands()
        self.assertEqual({e for e, _, _ in cmds}, {"PreToolUse", "PostToolUse", "UserPromptSubmit"})
        for event, command, handler in cmds:
            with self.subTest(event=event, command=command):
                self.assertEqual(handler.get("onFailure"), "block")  # Claude Code v2.1.295+
                self.assertEqual(handler.get("timeout"), 30)
                self.assertTrue(command.endswith("|| exit 2"), command)

    def test_missing_python_still_blocks(self):
        # Older versions ignore onFailure; `|| exit 2` still turns a crash into a block.
        env = {"PATH": "/nonexistent", "CLAUDE_PROJECT_DIR": str(REPO)}
        for event, command, _ in claude_commands():
            with self.subTest(event=event, command=command):
                p = subprocess.run(["/bin/sh", "-c", command], input="{}", capture_output=True, text=True, env=env)
                self.assertEqual(p.returncode, 2)

    def test_wall_verdicts_pass_through(self):
        env = {**os.environ, "CLAUDE_PROJECT_DIR": str(REPO)}
        wall_pre = next(c for e, c, _ in claude_commands() if e == "PreToolUse" and "clean-room" in c)
        blocked = {"hook_event_name": "PreToolUse", "tool_name": "Bash",
                   "tool_input": {"command": expand("git clone https://github.com/{T}/{L}")}}
        allowed = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}}
        for payload, code in [(blocked, 2), (allowed, 0)]:
            p = subprocess.run(["/bin/sh", "-c", wall_pre], input=json.dumps(payload),
                               capture_output=True, text=True, env=env)
            self.assertEqual(p.returncode, code, p.stderr)


REPO = Path(__file__).resolve().parents[2]


def antigravity_commands():
    """The hook commands exactly as configured in .agents/hooks.json."""
    cfg = json.loads((REPO / ".agents" / "hooks.json").read_text())["ledge-rs-clean-room-wall"]
    return {
        "PreToolUse": cfg["PreToolUse"][0]["hooks"][0]["command"],
        "PostToolUse": cfg["PostToolUse"][0]["hooks"][0]["command"],
        "PreInvocation": cfg["PreInvocation"][0]["command"],
    }


def run_antigravity(event, payload, env=None):
    """Run a hook the way Antigravity does: `sh -c <command>`, JSON on stdin, exit 0 + JSON stdout."""
    payload = {"hookEventName": event, "cwd": str(REPO), "workspacePaths": [str(REPO)], **payload}
    p = subprocess.run(["/bin/sh", "-c", antigravity_commands()[event]], input=json.dumps(payload),
                       capture_output=True, text=True, cwd=REPO, env=env)
    return p.returncode, json.loads(p.stdout)


class AntigravityAdapter(unittest.TestCase):
    """Payload shapes follow https://antigravity.google/docs/hooks (read 2026-12-17)."""

    def test_pre_tool_use_denies_source_access(self):
        code, out = run_antigravity("PreToolUse", {"toolCall": {"id": "t1", "name": "run_command", "args": {
            "CommandLine": "git clone https://github.com/treeverse/lakeFS", "WaitMsBeforeAsync": 5000}}})
        self.assertEqual(code, 0)  # Antigravity ignores non-zero exits
        self.assertEqual(out["decision"], "deny")
        self.assertIn("git-clone", out["reason"])

    def test_pre_tool_use_allows_normal_work(self):
        code, out = run_antigravity("PreToolUse", {"toolCall": {"id": "t2", "name": "read_file", "args": {
            "Path": str(REPO / "README.md")}}})
        self.assertEqual((code, out), (0, {}))

    def test_post_tool_use_redacts_source(self):
        code, out = run_antigravity("PostToolUse", {"toolCall": {"id": "t3", "name": "run_command", "args": {}},
                                                    "result": expand('import "github.com/{T}/{L}/pkg/kv"'), "error": ""})
        self.assertEqual(code, 0)
        self.assertTrue(out["overwriteResult"].startswith("[REDACTED"))

    def test_pre_invocation_blocks_pasted_source(self):
        code, out = run_antigravity("PreInvocation", {"invocationNum": 0, "lastUserInput": expand("Licensor: {T} ...")})
        self.assertEqual(code, 0)
        self.assertEqual(out["terminationBehavior"], "terminate")
        code, out = run_antigravity("PreInvocation", {"invocationNum": 0, "lastUserInput": "fix the tests"})
        self.assertEqual(out, {})

    def test_pre_invocation_blocks_pasted_source_link(self):
        link = expand("read https://github.com/{T}/{L}/pull/10536.diff")
        code, out = run_antigravity("PreInvocation", {"invocationNum": 0, "lastUserInput": link})
        self.assertEqual(code, 0)
        self.assertEqual(out["terminationBehavior"], "terminate")

    def test_garbage_input_denies(self):
        p = subprocess.run([sys.executable, WALL, "antigravity-hook"], input="{not json", capture_output=True, text=True)
        self.assertEqual(p.returncode, 0)
        self.assertEqual(json.loads(p.stdout)["decision"], "deny")

    def test_hooks_json_shape(self):
        # Antigravity silently drops a hooks.json it can't read, which fails open.
        cfg = json.loads((REPO / ".agents" / "hooks.json").read_text())
        for name, hook in cfg.items():
            with self.subTest(hook=name):
                self.assertLessEqual(set(hook), {"enabled", "PreToolUse", "PostToolUse", "PreInvocation"})
                self.assertNotIn(False, [hook.get("enabled", True)])
                for event in ("PreToolUse", "PostToolUse"):
                    for group in hook.get(event, []):
                        self.assertEqual(set(group), {"matcher", "hooks"})
                        self.assertEqual(group["matcher"], "*")
                        for handler in group["hooks"]:
                            self.assertHandler(handler)
                for handler in hook.get("PreInvocation", []):  # a flat list, no matcher
                    self.assertHandler(handler)
        wall_hook = cfg["ledge-rs-clean-room-wall"]
        self.assertEqual(set(wall_hook), {"PreToolUse", "PostToolUse", "PreInvocation"})

    def assertHandler(self, handler):
        self.assertEqual(set(handler), {"type", "command", "timeout"})
        self.assertEqual(handler["type"], "command")
        self.assertEqual(handler["timeout"], 30)
        fallback = handler["command"].split(" || echo ", 1)[1]
        self.assertTrue(fallback.startswith("'") and fallback.endswith("'"))
        self.assertIsInstance(json.loads(fallback[1:-1]), dict)

    def test_malformed_payload_denies_in_the_right_shape(self):
        # A truncated payload still names its event; the deny must fit that event.
        for event, key in [("PostToolUse", "overwriteResult"), ("PreInvocation", "terminationBehavior"),
                           ("PreToolUse", "decision")]:
            with self.subTest(event=event):
                raw = '{"hookEventName": "%s", "result": "trunc' % event
                p = subprocess.run([sys.executable, WALL, "antigravity-hook"], input=raw,
                                   capture_output=True, text=True)
                self.assertEqual(p.returncode, 0)
                self.assertIn(key, json.loads(p.stdout))

    def test_missing_python_still_denies(self):
        # sh finds no python3 on PATH: the `|| echo` fallback must still deny.
        env = {"PATH": "/nonexistent"}
        for event, key in [("PreToolUse", "decision"), ("PostToolUse", "overwriteResult"),
                           ("PreInvocation", "terminationBehavior")]:
            with self.subTest(event=event):
                code, out = run_antigravity(event, {"toolCall": {"name": "x", "args": {}}}, env=env)
                self.assertEqual(code, 0)
                self.assertIn(key, out)


if __name__ == "__main__":
    unittest.main()
