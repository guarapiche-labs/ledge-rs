#!/usr/bin/env python3
"""The clean-room wall: one rule engine, many adapters.

ledge-rs is written from public documentation and black-box behavior only.
This engine decides whether an action would let lakeFS *source code* cross
into the project, in either direction:

* access rules   - a tool call (shell command, file read, URL fetch) that would
                   *reach* lakeFS source: git clones, GitHub source views, Go
                   module caches, SDK packages, code-search mirrors.
* content rules  - text that *is* lakeFS source: Go import paths of the lakeFS
                   module, the BSL header of the licensed work.

Adapters (all call this file, so there is exactly one rule set):

* pi           .pi/extensions/clean-room-wall.ts   (tool_call, tool_result, input)
* Claude Code  .claude/settings.json hooks          (PreToolUse, PostToolUse, UserPromptSubmit)
* Antigravity  .agents/hooks.json                   (PreToolUse, PostToolUse, PreInvocation)
* git          .githooks/pre-commit                 (staged files)
* CI           .github/workflows/ci.yml             (whole tree)

Stdlib only, Python >= 3.9. Exit codes: 0 allow, 2 block, 1 engine error.
Every adapter must treat anything other than 0 as "block" (fail closed).
Exception: `antigravity-hook` always exits 0 and puts the decision in JSON on
stdout, because Antigravity ignores (fails open on) non-zero exits.

See CLEAN_ROOM.md for the policy this file enforces.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

# The two spellings of the upstream repository path, case-insensitive.
_REPO = r"treeverse/lakefs"
# A URL-ish token ends at whitespace, quotes, brackets or shell operators.
_TOKEN_END = re.compile(r"""[\s'"`<>()\[\]{}|;&,]""")


@dataclass(frozen=True)
class Rule:
    id: str
    kind: str  # "access" or "content"
    pattern: re.Pattern[str]
    why: str
    # If the whole matched token fully matches one of these, it is allowed.
    allow: tuple[re.Pattern[str], ...] = ()


def _r(p: str) -> re.Pattern[str]:
    return re.compile(p, re.IGNORECASE)


# Public, non-source pages on GitHub that the project cites on purpose.
_ALLOWED_GITHUB_FILES = (
    _r(rf"(https?://)?(www\.)?github\.com/{_REPO}/(blob|raw)/[^/\s]+/(LICENSE|README\.md)(#[\w-]*)?/?"),
    _r(rf"(https?://)?raw\.githubusercontent\.com/{_REPO}/[^/\s]+/(LICENSE|README\.md)"),
)

RULES: tuple[Rule, ...] = (
    # ---- access: GitHub views of the source tree -------------------------
    Rule(
        "github-source-view",
        "access",
        _r(
            rf"github\.com/{_REPO}/"
            r"(tree|blob|raw|blame|commits?|compare|archive|zipball|tarball|find|search|"
            r"pull/\d+/(files|commits|changes))\b"
        ),
        "GitHub page that shows lakeFS source or diffs",
        _ALLOWED_GITHUB_FILES,
    ),
    Rule(
        "github-raw",
        "access",
        _r(rf"raw\.githubusercontent\.com/{_REPO}/"),
        "raw lakeFS source file",
        _ALLOWED_GITHUB_FILES,
    ),
    Rule(
        "github-codeload",
        "access",
        _r(rf"codeload\.github\.com/{_REPO}"),
        "lakeFS source archive download",
    ),
    Rule(
        "github-api-source",
        "access",
        _r(
            rf"(^|[\s/'\"=])repos/{_REPO}/"
            r"(contents|git/|tarball|zipball|commits|compare|pulls/\d+/(files|commits))"
        ),
        "GitHub API call that returns lakeFS source or diffs",
    ),
    Rule(
        "git-clone",
        "access",
        _r(rf"\bgit\b[^\n|;&]*\b(clone|fetch|pull|submodule|subtree|remote\s+add)\b[^\n|;&]*{_REPO}"),
        "cloning or fetching the lakeFS repository",
    ),
    Rule(
        "gh-cli-source",
        "access",
        _r(rf"\bgh\s+(repo\s+(clone|fork|sync)|search\s+code|browse)\b[^\n|;&]*{_REPO}"),
        "gh CLI command that fetches or searches lakeFS source",
    ),
    Rule(
        "gh-search-code-owner",
        "access",
        _r(r"\bgh\s+search\s+code\b[^\n|;&]*(--(repo|owner)[=\s]+|(repo|org|user):)treeverse\b"),
        "code search scoped to the lakeFS organisation",
    ),
    # ---- access: Go module ecosystem --------------------------------------
    Rule(
        "go-module",
        "access",
        _r(r"\bgo\s+(get|install|mod\s+download|mod\s+vendor|doc|run)\b[^\n|;&]*github\.com/treeverse/"),
        "downloading lakeFS as a Go module",
    ),
    Rule(
        "go-module-cache",
        "access",
        # The Go module cache escapes upper case as '!', e.g. lake!f!s.
        _r(r"pkg/mod/(cache/download/)?github\.com/treeverse/"),
        "reading lakeFS from the Go module cache",
    ),
    Rule(
        "go-proxy-or-pkgsite",
        "access",
        _r(r"(proxy\.golang\.org|pkg\.go\.dev|goproxy\.\w+)/github\.com/treeverse/"),
        "Go proxy or pkg.go.dev pages generated from lakeFS source",
    ),
    # ---- access: mirrors and AI/code-search views of the repository ------
    Rule(
        "source-mirror",
        "access",
        _r(
            r"(sourcegraph\.com|grep\.app|github1s\.com|githubbox\.com|uithub\.com|"
            r"gitingest\.com|deepwiki\.com|codesandbox\.io/p/github|gitee\.com|"
            r"gitlab\.com|bitbucket\.org|codeberg\.org)\S*treeverse"
        ),
        "mirror, code search or AI summary of lakeFS source",
    ),
    # ---- access: published client packages (their source is lakeFS code) -
    Rule(
        "client-package-install",
        "access",
        _r(
            r"\b(pip3?\s+(download|install)|uv\s+(pip\s+install|add|run\s+--with)|poetry\s+add|"
            r"pipx\s+install|pdm\s+add|npm\s+(i|install|pack)|yarn\s+add|pnpm\s+add)\b"
            r"[^\n|;&]*(?<![\w-])(lakefs|lakefs[-_]sdk|lakefs[-_]client|@treeverse/[\w-]+)(?![\w-])"
        ),
        "installing a lakeFS client package whose source is lakeFS code",
    ),
    Rule(
        "client-package-path",
        "access",
        _r(r"site-packages/(lakefs|lakefs_sdk|lakefs_client)(/|\b)|node_modules/@treeverse/"),
        "reading an installed lakeFS client package",
    ),
    Rule(
        "maven-client",
        "access",
        _r(r"maven2?/io/lakefs/|\bio\.lakefs:[\w-]+-(sources|javadoc)\b"),
        "downloading lakeFS Java/Hadoop client sources",
    ),
    # ---- access: API specs and post-license-change releases (decided 2026-12-17)
    Rule(
        "openapi-spec",
        "access",
        # ledge's own future spec is named openapi.yaml, so only swagger.* is
        # blocked generally; openapi.* only next to a lakeFS name.
        _r(r"\bswagger\.(ya?ml|json)\b|(lakefs|treeverse)\S*\bopenapi\.(ya?ml|json)\b"),
        "lakeFS OpenAPI spec file (not used, from any host or version)",
    ),
    Rule(
        "lakefs-release-1.87-plus",
        "access",
        _r(
            r"(?<![/\w.-])treeverse/lakefs(?::(latest|v?1\.(8[7-9]|9\d|[1-9]\d{2,})|v?[2-9]\d*\.)|(?![\w:.-]))"
            r"|github\.com/treeverse/lakefs/releases/download/v?(1\.(8[7-9]|9\d|[1-9]\d{2,})|[2-9]\d*\.)"
        ),
        "lakeFS release 1.87.0 or later, or an untagged/latest image (only pre-1.87.0 releases may be run)",
    ),
    # ---- content: text that is lakeFS source ------------------------------
    Rule(
        "go-import-path",
        "content",
        _r(rf"github\.com/{_REPO}/(pkg|cmd|modules|webui|clients|esti|contrib|tools|api)/"),
        "lakeFS Go module import path (indicates lakeFS source text)",
    ),
    Rule(
        "bsl-header",
        "content",
        _r(r"Licensor:\s+Treeverse|Licensed\s+Work:\s+lakeFS"),
        "Business Source License header of the lakeFS licensed work",
    ),
)

ACCESS_RULES = tuple(r for r in RULES if r.kind == "access")
CONTENT_RULES = tuple(r for r in RULES if r.kind == "content")

# Files that must spell the patterns out to enforce them.
SCAN_EXCLUDE = {
    "tools/clean-room/wall.py",
    "tools/clean-room/test_wall.py",
}


@dataclass(frozen=True)
class Hit:
    rule: Rule
    text: str


def _token_at(text: str, start: int) -> str:
    """Extend a match to the whole URL/path token it sits in."""
    s = start
    while s > 0 and not _TOKEN_END.match(text[s - 1]):
        s -= 1
    e = start
    while e < len(text) and not _TOKEN_END.match(text[e]):
        e += 1
    return text[s:e]


def find(text: str, rules: tuple[Rule, ...] = RULES) -> list[Hit]:
    hits: list[Hit] = []
    for rule in rules:
        for m in rule.pattern.finditer(text):
            if rule.allow:
                token = _token_at(text, m.start()).rstrip(".")
                if any(a.fullmatch(token) for a in rule.allow):
                    continue
            hits.append(Hit(rule, m.group(0).strip()))
            break  # one hit per rule is enough to explain a block
    return hits


def _flatten(value: object) -> str:
    """All strings inside a tool input, joined, so every field is checked."""
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        return "\n".join(_flatten(v) for v in value.values())
    if isinstance(value, (list, tuple)):
        return "\n".join(_flatten(v) for v in value)
    return ""


def explain(hits: list[Hit], where: str) -> str:
    lines = [f"Blocked by the ledge-rs clean-room wall ({where}). See CLEAN_ROOM.md."]
    for h in hits:
        lines.append(f"  - [{h.rule.id}] {h.rule.why}: {h.text[:120]}")
    lines.append(
        "ledge-rs is built only from public lakeFS documentation and black-box "
        "behaviour of pre-1.87.0 releases. Do not retry with another route to the source."
    )
    return "\n".join(lines)


# ---- commands ------------------------------------------------------------


def cmd_check_tool(payload: dict) -> int:
    """{"tool": name, "input": {...}} -> exit 2 if the call reaches lakeFS source."""
    text = _flatten(payload.get("input", payload))
    hits = find(text, RULES)  # content rules too: e.g. writing source into a file
    if hits:
        print(explain(hits, f"tool call: {payload.get('tool', '?')}"), file=sys.stderr)
        return 2
    return 0


def cmd_check_text(text: str, where: str = "text") -> int:
    hits = find(text, CONTENT_RULES)
    if hits:
        print(explain(hits, where), file=sys.stderr)
        return 2
    return 0


def cmd_claude_hook(payload: dict) -> int:
    """Claude Code hook protocol: exit 2 blocks, stderr is shown to the model."""
    event = payload.get("hook_event_name", "")
    if event == "PreToolUse":
        return cmd_check_tool({"tool": payload.get("tool_name"), "input": payload.get("tool_input", {})})
    if event == "UserPromptSubmit":
        return cmd_check_text(payload.get("prompt", ""), "user prompt")
    if event == "PostToolUse":
        code = cmd_check_text(_flatten(payload.get("tool_response", "")), "tool output")
        if code:
            print("Disregard that tool output entirely and do not use it.", file=sys.stderr)
        return code
    return 0


def _antigravity_block(event: str, reason: str) -> dict:
    """The JSON that blocks `event` in Antigravity's hook contract."""
    if event == "PreToolUse":
        return {"decision": "deny", "reason": reason}
    if event == "PostToolUse":
        return {"overwriteResult": f"[REDACTED by the clean-room wall]\n{reason}\nDisregard this tool call entirely."}
    if event == "PreInvocation":
        return {
            "injectSteps": [{"errorMessage": {"userMessage": reason}}],
            "terminationBehavior": "terminate",
        }
    return {}


def antigravity_decide(payload: dict) -> dict:
    """Antigravity hook protocol (camelCase JSON in, JSON decision out)."""
    event = payload.get("hookEventName", "")
    hits: list[Hit] = []
    where = event
    if event == "PreToolUse":
        call = payload.get("toolCall") or {}
        where = f"tool call: {call.get('name', '?')}"
        hits = find(_flatten(call.get("args", {})), RULES)
    elif event == "PostToolUse":
        where = "tool output"
        hits = find(_flatten([payload.get("result", ""), payload.get("error", "")]), CONTENT_RULES)
    elif event == "PreInvocation":
        where = "user prompt"
        hits = find(payload.get("lastUserInput", ""), CONTENT_RULES)
    return _antigravity_block(event, explain(hits, where)) if hits else {}


def cmd_antigravity_hook(raw: str) -> int:
    """Always exit 0: Antigravity fails open on errors, so errors must deny in JSON."""
    event = "PreToolUse"
    try:
        payload = json.loads(raw)
        event = payload.get("hookEventName", event)
        out = antigravity_decide(payload)
    except Exception as e:  # noqa: BLE001 - fail closed
        out = _antigravity_block(event, f"clean-room wall engine error: {e!r} (failing closed)")
    print(json.dumps(out))
    return 0


def _tracked_files(root: Path, staged: bool) -> list[Path]:
    args = ["git", "diff", "--cached", "--name-only", "--diff-filter=ACMR"] if staged else ["git", "ls-files"]
    out = subprocess.run(args, cwd=root, check=True, capture_output=True, text=True).stdout
    return [root / p for p in out.splitlines() if p]


def cmd_scan(root: Path, staged: bool) -> int:
    failures = 0
    for path in _tracked_files(root, staged):
        rel = path.relative_to(root).as_posix()
        if rel in SCAN_EXCLUDE or not path.is_file():
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue  # binary files cannot carry readable source links
        hits = find(text, RULES)
        if hits:
            failures += 1
            print(explain(hits, rel), file=sys.stderr)
    if failures:
        print(f"\nclean-room scan: {failures} file(s) blocked", file=sys.stderr)
        return 2
    print("clean-room scan: clean")
    return 0


USAGE = """usage: wall.py <command>
  check-tool     stdin: {"tool": ..., "input": {...}}
  check-text     stdin: raw text
  claude-hook    stdin: Claude Code hook JSON
  antigravity-hook  stdin: Antigravity hook JSON (always exits 0; decision on stdout)
  scan [--staged]  scan git-tracked (or staged) files under the repo root
  rules          list rules"""


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(USAGE, file=sys.stderr)
        return 1
    cmd = argv[1]
    try:
        if cmd == "check-tool":
            return cmd_check_tool(json.load(sys.stdin))
        if cmd == "check-text":
            return cmd_check_text(sys.stdin.read())
        if cmd == "claude-hook":
            return cmd_claude_hook(json.load(sys.stdin))
        if cmd == "antigravity-hook":
            return cmd_antigravity_hook(sys.stdin.read())
        if cmd == "scan":
            root = Path(__file__).resolve().parents[2]
            return cmd_scan(root, staged="--staged" in argv[2:])
        if cmd == "rules":
            for r in RULES:
                print(f"{r.kind:8} {r.id:24} {r.why}")
            return 0
    except Exception as e:  # noqa: BLE001 - fail closed, say why
        print(f"clean-room wall engine error: {e!r}", file=sys.stderr)
        return 1
    print(USAGE, file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
