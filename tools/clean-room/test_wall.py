"""Tests for the clean-room wall. Run: python3 -m unittest discover tools/clean-room"""

import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import wall  # noqa: E402

WALL = str(Path(__file__).parent / "wall.py")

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
    "curl -L https://github.com/treeverse/lakeFS/archive/refs/tags/v1.86.0.tar.gz",
    "https://github.com/treeverse/lakeFS/blob/master/pkg/graveler/graveler.go",
    "https://github.com/treeverse/lakeFS/tree/v1.86.0/pkg",
    "https://github.com/treeverse/lakeFS/blob/master/api/swagger.yml",
    "https://github.com/treeverse/lakeFS/pull/10536/files",
    "https://github.com/treeverse/lakeFS/commit/abc123",
    "https://raw.githubusercontent.com/treeverse/lakeFS/master/pkg/kv/store.go",
    "https://codeload.github.com/treeverse/lakeFS/zip/master",
    "go get github.com/treeverse/lakefs@v1.86.0",
    "go mod download github.com/treeverse/lakefs",
    "/home/u/go/pkg/mod/github.com/treeverse/lake!f!s@v1.86.0/pkg/graveler",
    "https://pkg.go.dev/github.com/treeverse/lakefs/pkg/graveler",
    "https://deepwiki.com/treeverse/lakeFS",
    "https://sourcegraph.com/github.com/treeverse/lakeFS",
    "https://github1s.com/treeverse/lakeFS",
    "pip download lakefs-sdk==1.86.0",
    "uv pip install lakefs",
    "uv run --with lakefs python x.py",
    "npm pack @treeverse/lakefs-client",
    ".venv/lib/python3.12/site-packages/lakefs_sdk/api/branches_api.py",
    'import "github.com/treeverse/lakefs/pkg/graveler"',
    "Licensor: Treeverse, Inc.",
    "curl -O https://docs.lakefs.io/assets/v1.89/swagger.yml",
    "curl http://localhost:8000/swagger.json",
    "cat lakefs-openapi.yaml",
    "docker run treeverse/lakefs:1.87.0 run --quickstart",
    "docker run treeverse/lakefs:latest run",
    "docker pull treeverse/lakefs",
    "docker run -it treeverse/lakefs:2.0.1",
    "curl -LO https://github.com/treeverse/lakeFS/releases/download/v1.90.0/lakeFS_1.90.0_Linux_x86_64.tar.gz",
]

MUST_ALLOW = [
    "https://docs.lakefs.io/concepts/architecture/",
    "https://docs.lakefs.io/reference/api.html",
    "https://lakefs.io/blog/",
    "https://github.com/treeverse/lakeFS",
    "https://github.com/treeverse/lakeFS/pull/10536",
    "https://github.com/treeverse/lakeFS/blob/master/LICENSE",
    "https://github.com/treeverse/lakeFS/blob/master/README.md",
    "https://raw.githubusercontent.com/treeverse/lakeFS/master/LICENSE",
    "gh api repos/treeverse/lakeFS/releases/latest",
    "gh api repos/treeverse/lakeFS/readme",
    "docker run --rm -p 8000:8000 treeverse/lakefs:1.86.0 run --quickstart",
    "uv pip install lakefs-spec",
    "cargo add deltalake-lakefs",
    "git clone https://github.com/delta-io/delta-rs",
    "ledge is lakeFS-compatible",
    "pip install lakefsx",
    "docker run treeverse/lakefs:1.86.0 run --quickstart",
    "docker run treeverse/lakefs:1.8.2",
    "curl -LO https://github.com/treeverse/lakeFS/releases/download/v1.86.0/lakeFS_1.86.0_Linux_x86_64.tar.gz",
    "crates/ledge-rs-server/openapi.yaml",
]


class WallRules(unittest.TestCase):
    def test_blocks(self):
        for text in MUST_BLOCK:
            with self.subTest(text=text):
                self.assertTrue(wall.find(text), f"should block: {text}")

    def test_allows(self):
        for text in MUST_ALLOW:
            with self.subTest(text=text):
                self.assertEqual(wall.find(text), [], f"should allow: {text}")


def run(cmd, payload):
    data = payload if isinstance(payload, str) else json.dumps(payload)
    return subprocess.run([sys.executable, WALL, cmd], input=data, capture_output=True, text=True)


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
        self.assertEqual(run("check-text", 'import "github.com/treeverse/lakefs/pkg/kv"').returncode, 2)

    def test_claude_hook_events(self):
        pre = {"hook_event_name": "PreToolUse", "tool_name": "WebFetch",
               "tool_input": {"url": "https://github.com/treeverse/lakeFS/tree/master/pkg"}}
        self.assertEqual(run("claude-hook", pre).returncode, 2)
        prompt = {"hook_event_name": "UserPromptSubmit", "prompt": "Licensed Work: lakeFS ..."}
        self.assertEqual(run("claude-hook", prompt).returncode, 2)
        ok = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}}
        self.assertEqual(run("claude-hook", ok).returncode, 0)

    def test_bad_input_fails_closed(self):
        self.assertEqual(run("check-tool", "not json").returncode, 1)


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
                                                    "result": 'import "github.com/treeverse/lakefs/pkg/kv"', "error": ""})
        self.assertEqual(code, 0)
        self.assertTrue(out["overwriteResult"].startswith("[REDACTED"))

    def test_pre_invocation_blocks_pasted_source(self):
        code, out = run_antigravity("PreInvocation", {"invocationNum": 0, "lastUserInput": "Licensor: Treeverse ..."})
        self.assertEqual(code, 0)
        self.assertEqual(out["terminationBehavior"], "terminate")
        code, out = run_antigravity("PreInvocation", {"invocationNum": 0, "lastUserInput": "fix the tests"})
        self.assertEqual(out, {})

    def test_garbage_input_denies(self):
        p = subprocess.run([sys.executable, WALL, "antigravity-hook"], input="{not json", capture_output=True, text=True)
        self.assertEqual(p.returncode, 0)
        self.assertEqual(json.loads(p.stdout)["decision"], "deny")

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
