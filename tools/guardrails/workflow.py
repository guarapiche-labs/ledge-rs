#!/usr/bin/env python3
"""Workflow guardrail engine shared by Antigravity, Claude Code, and pi.

Mechanically enforces the hard boundaries in AGENTS.md across agent harnesses:
  - no-human-commit-or-sign: Agents create commits only via `git agent <commit|rebase|cherry-pick|
                             revert|merge|am|pull>` (bot identity, never signed with the human key);
                             raw commit-creating git commands and signing are blocked.
  - no-pr-merge:             Agents open PRs; only the human approves and merges.
  - no-direct-main-push:     Agents push feature branches, never directly to main/master.
  - no-unsigned-agent-push:  Agents push via `git agent-push` so GitHub signs commits as the App.
  - no-package-publish:      Agents never publish packages or cut GitHub releases.
  - no-ci-cancel:            Agents never cancel running GitHub Actions workflows.
  - no-hook-bypass:          Agents never pass --no-verify or unset core.hooksPath.
  - no-secret-key-access:    Agents never read ~/.ssh/, ~/.config/*piagent*/, or dump tokens.
  - no-adr-manual-accept:    New ADRs/Amendments start as Proposed; adr-accept.yml marks Accepted.

Exit codes:
  0  allowed (for `antigravity-hook`, always 0 with JSON decision on stdout)
  2  blocked (reason printed to stderr)
  1  engine error (fails closed in every harness adapter)
"""

from __future__ import annotations

import json
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

_CMD_START = (
    r"(?:^|[;&|()\n`{]|&&|\|\||\$\()\s*"
    r"(?:[A-Za-z_][A-Za-z0-9_]*=(?:\"[^\"]*\"|'[^']*'|\$\([^)]*\)|\S+)\s+)*"
    r"(?:(?:sudo|env|command|exec|nohup|nice|time|xargs|timeout\s+[0-9.]+[smhd]?)\s+)*"
)

# Optional `git` top-level flags before the subcommand (`-C dir`, `-c k=v`, `--git-dir=...`, etc.).
_GIT_GLOBAL_OPTS = (
    r"(?:(?:-[Cc]|--git-dir|--work-tree)\s+(?:\"[^\"]*\"|'[^']*'|\S+)\s+"
    r"|--[a-z-]+(?:=(?:\"[^\"]*\"|'[^']*'|\S+))?\s+|-[Ppphv]\s+)*"
)
_GIT = rf"{_CMD_START}git\s+{_GIT_GLOBAL_OPTS}"
# Subcommand boundary: `merge` but not `merge-base`, `commit` but not `commit-tree`.
_END = r"(?![\w-])"
# Rest of the current simple command (stops at separators).
_REST = r"[^\n;&|]*"


@dataclass(frozen=True)
class ShellRule:
    id: str
    pattern: re.Pattern[str]
    why: str
    # "command": matched against the command with quoted text and heredoc bodies masked out
    #            (plus any nested shell code), so prose like `-m "why not git push"` is not flagged.
    # "raw":     matched against the raw command line (API paths and mutations that may legitimately
    #            appear inside quotes, e.g. `gh api graphql -f query='mutation { mergePullRequest ...'`).
    scope: str = "command"


_COMMIT_CREATING_WHY = (
    "Commit-creating git commands (commit, rebase, cherry-pick, revert, merge, am, pull) would "
    "author or sign as the human; run them as `git agent <subcommand> ...` (or `git agent-commit`). "
    "`git pull --ff-only` and `git merge --ff-only` create no commits and are fine (AGENTS.md)."
)

SHELL_RULES: tuple[ShellRule, ...] = (
    ShellRule(
        "no-human-commit-or-sign",
        re.compile(
            rf"(?:{_GIT}(?:commit|rebase|cherry-pick|revert|am){_END}"
            rf"|{_GIT}(?:merge|pull){_END}(?!{_REST}\s--ff-only\b)"
            rf"|{_GIT}tag{_END}{_REST}\s(?:-[asuFm]\b|--(?:annotate|sign|local-user|message|file)\b)"
            rf"|{_CMD_START}ssh-keygen\s+{_REST}-Y\s+sign\b)"
        ),
        _COMMIT_CREATING_WHY,
    ),
    ShellRule(
        "no-pr-merge",
        re.compile(rf"{_CMD_START}gh\s+pr\s+merge\b"),
        "Agents propose pull requests; only the human merges them (AGENTS.md).",
    ),
    ShellRule(
        "no-pr-merge",
        re.compile(r"\bmergePullRequest\b|repos/[^/\s]+/[^/\s]+/pulls/\d+/merge\b"),
        "Agents propose pull requests; only the human merges them (AGENTS.md).",
        scope="raw",
    ),
    ShellRule(
        "no-direct-main-push",
        re.compile(
            rf"{_GIT}(?:push|agent-push){_END}{_REST}(?:[\s:+])(?<!--base\s)"
            r"(?:refs/heads/)?(?:main|master)(?=$|[\s:;&|)])"
        ),
        "Never push directly to main/master; push a feature branch and open a PR (AGENTS.md).",
    ),
    ShellRule(
        "no-unsigned-agent-push",
        re.compile(rf"{_GIT}push{_END}"),
        "Agents must push via `git agent-push` (or `git agent-push --force-with-lease`) so commits are signed on GitHub as gfvioli-piagent[bot] (`Verified`), never unsigned or with a human key (AGENTS.md).",
    ),
    ShellRule(
        "no-package-publish",
        re.compile(
            rf"{_CMD_START}(?:cargo\s+publish|uv\s+publish|twine\s+upload|"
            r"npm\s+publish|pnpm\s+publish|yarn\s+publish|gh\s+release\s+create)\b"
        ),
        "Never publish packages or create releases autonomously (AGENTS.md).",
    ),
    ShellRule(
        "no-ci-cancel",
        re.compile(rf"{_CMD_START}gh\s+run\s+cancel\b"),
        "Never cancel running CI workflows (AGENTS.md).",
    ),
    ShellRule(
        "no-hook-bypass",
        re.compile(
            rf"(?:{_GIT}{_REST}\s--no-verify\b"
            r"|core\.hooksPath\s+(?:\"\"|''|--unset)"
            r"|--unset(?:-all)?\s+core\.hooksPath\b)"
        ),
        "Never bypass git hooks (--no-verify) or disable core.hooksPath (AGENTS.md).",
    ),
)

# --- Shell masking -----------------------------------------------------------------------------
# Shell rules must fire on commands that would actually run, not on prose inside quoted
# arguments or heredoc bodies (commit messages, PR bodies, grep patterns). Quoted text and heredoc
# bodies are blanked out, except code that the shell will still execute, which is re-checked:
#   - `$(...)` / backticks inside double quotes or unquoted heredocs,
#   - the argument of `bash|sh|zsh|dash|ksh -c '...'` and `eval '...'`,
#   - heredoc bodies on a line that invokes a shell (`bash <<EOF`, `cat <<EOF | sh`).
# This is a guardrail against honest mistakes, not a sandbox: it does not try to defeat
# deliberate obfuscation (e.g. `'git' commit`, or a Python subprocess).

_SHELLS = r"(?:bash|sh|zsh|dash|ksh)"
_SHELL_C_BEFORE = re.compile(
    rf"(?:(?:^|[\s;&|(`{{]){_SHELLS}(?:\s+-[A-Za-z]+)*\s+-[A-Za-z]*c[A-Za-z]*\s*"
    r"|(?:^|[\s;&|(`{])eval\s+)$"
)
_SHELL_ON_LINE = re.compile(rf"(?:^|[\s;&|(`{{]){_SHELLS}(?=$|[\s;&|)<])|(?:^|[\s;&|(`{{])eval\b")
_HEREDOC_RE = re.compile(
    r"<<(-?)[ \t]*(?:'([^'\n]*)'|\"([^\"\n]*)\"|\\?([A-Za-z_][A-Za-z0-9_]*))"
)
_MAX_NESTING = 5


def _substitutions(text: str) -> list[str]:
    """Return the bodies of `$(...)` and backtick command substitutions in `text`."""
    found: list[str] = []
    i, n = 0, len(text)
    while i < n:
        if text.startswith("$(", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text[j] == "(":
                    depth += 1
                elif text[j] == ")":
                    depth -= 1
                j += 1
            found.append(text[i + 2 : j - 1 if depth == 0 else n])
            i = j
        elif text[i] == "`":
            j = text.find("`", i + 1)
            j = n if j == -1 else j
            found.append(text[i + 1 : j])
            i = j + 1
        elif text[i] == "\\":
            i += 2
        else:
            i += 1
    return found


def _mask_shell(cmd: str) -> tuple[str, list[str]]:
    """Blank quoted text and heredoc bodies; return `(masked, nested_code_to_recheck)`."""
    out: list[str] = []
    nested: list[str] = []
    pending: list[tuple[str, bool, bool]] = []  # (delimiter, strip_tabs, quoted)
    i, n = 0, len(cmd)
    while i < n:
        c = cmd[i]
        if c == "\\" and i + 1 < n:
            out.append(cmd[i : i + 2])
            i += 2
        elif c == "#" and (i == 0 or cmd[i - 1] in " \t\n\r;&|(`{"):
            e = cmd.find("\n", i)
            e = n if e == -1 else e
            out.append(" " * (e - i))
            i = e
        elif c == "'":
            j = cmd.find("'", i + 1)
            j = n if j == -1 else j
            body = cmd[i + 1 : j]
            if _SHELL_C_BEFORE.search("".join(out[-64:])):
                nested.append(body)
            out.append("'" + re.sub(r"[^\n]", " ", body) + "'")
            i = j + 1
        elif c == '"':
            j = i + 1
            while j < n and cmd[j] != '"':
                j += 2 if cmd[j] == "\\" else 1
            body = cmd[i + 1 : min(j, n)]
            nested.extend(_substitutions(body))
            if _SHELL_C_BEFORE.search("".join(out[-64:])):
                nested.append(re.sub(r'\\(["\\$`])', r"\1", body))
            out.append('"' + re.sub(r"[^\n]", " ", body) + '"')
            i = j + 1
        elif cmd.startswith("<<", i) and not cmd.startswith("<<<", i) and (m := _HEREDOC_RE.match(cmd, i)):
            delim = next(g for g in m.groups()[1:] if g is not None)
            quoted = m.group(4) is None or "\\" in m.group(0)
            pending.append((delim, m.group(1) == "-", quoted))
            out.append(m.group(0))
            i = m.end()
        elif c == "\n" and pending:
            line = "".join(out).rsplit("\n", 1)[-1]
            feeds_shell = bool(_SHELL_ON_LINE.search(line))
            out.append("\n")
            i += 1
            for delim, strip_tabs, quoted in pending:
                body_lines: list[str] = []
                while i < n:
                    e = cmd.find("\n", i)
                    e = n if e == -1 else e
                    line_text = cmd[i:e]
                    i = e + 1
                    if (line_text.lstrip("\t") if strip_tabs else line_text) == delim:
                        break
                    body_lines.append(line_text)
                body = "\n".join(body_lines)
                if feeds_shell:
                    nested.append(body)
                elif not quoted:
                    nested.extend(_substitutions(body))
                out.append("\n" * (len(body_lines) + 1))
            pending = []
        else:
            out.append(c)
            i += 1
    return "".join(out), nested


def _command_views(cmd: str, depth: int = 0) -> list[str]:
    """The masked command plus masked views of every nested piece of executed shell code."""
    masked, nested = _mask_shell(cmd)
    views = [masked]
    if depth < _MAX_NESTING:
        for code in nested:
            views.extend(_command_views(code, depth + 1))
    return views


_SECRET_DIR_RE = re.compile(
    r"(?:~|\$HOME|/home/[^/\s'\"]+)/(?:\.config/[^/\s'\"]*piagent[^/\s'\"]*|\.ssh)(?:/|\b|$)"
)
# Any GitHub App credentials directory (`~/.config/*piagent*`, one per agent identity).
_SECRET_PATH_RE = re.compile(r"/\.config/[^/]*piagent[^/]*(?:/|$)")
_APP_TOKEN_BIN = r"(?:(?:~|\$HOME|/home/[^/\s\"')]+)/\.local/bin/)?gh-app-token"
_APP_TOKEN_EXEC_RE = re.compile(
    rf"{_CMD_START}(?:(?:{_SHELLS})\s+)?{_APP_TOKEN_BIN}{_END}"
)
_APP_TOKEN_ALLOWED_RE = re.compile(
    rf"GH_TOKEN=(?:\"\$\(\s*{_APP_TOKEN_BIN}\s*\)\"|\$\(\s*{_APP_TOKEN_BIN}\s*\))\s+"
    r"(?:gh|git|python3?|uv|curl|(?:\./)?scripts/[A-Za-z0-9_.-]+)\b"
)

_ADR_PATH_RE = re.compile(r"(?:^|/)docs/adr/(?!0000-)(\d{4}-[a-z0-9-]+\.md)$")
_STATUS_ACCEPTED_RE = re.compile(r"^- \*\*Status:\*\* Accepted\b", re.MULTILINE)
_AMENDMENT_ACCEPTED_RE = re.compile(
    r"^## Amendment \([^)\n]*#[0-9]+\)",
    re.MULTILINE,
)

SHELL_TOOLS = {"bash", "run_command", "shell", "exec", "terminal"}
WRITE_TOOLS = {"write", "write_file", "edit", "edit_file", "multi_edit", "create_file"}


@dataclass(frozen=True)
class Violation:
    rule_id: str
    why: str
    detail: str


def _extract_command(tool: str, args: dict) -> str | None:
    for key in ("command", "CommandLine", "cmd"):
        val = args.get(key)
        if isinstance(val, str):
            return val
    if tool.lower() in SHELL_TOOLS:
        # Unknown argument shape: check every string value, one per line (not a JSON dump, whose
        # quoting would hide the commands from the masked command views).
        return "\n".join(_string_values(args))
    return None


def _string_values(obj: object) -> list[str]:
    if isinstance(obj, str):
        return [obj]
    if isinstance(obj, dict):
        return [s for v in obj.values() for s in _string_values(v)]
    if isinstance(obj, (list, tuple)):
        return [s for v in obj for s in _string_values(v)]
    return []


def _extract_path(args: dict) -> str | None:
    for key in ("Path", "file_path", "path", "TargetFile"):
        val = args.get(key)
        if isinstance(val, str) and val:
            return val
    return None


def _extract_written_chunks(args: dict) -> list[str]:
    chunks: list[str] = []
    for key in ("Content", "content", "Replacement", "new_string", "newText"):
        val = args.get(key)
        if isinstance(val, str):
            chunks.append(val)
    edits = args.get("Edits") or args.get("edits")
    if isinstance(edits, list):
        for item in edits:
            if isinstance(item, dict):
                for key in ("Replacement", "new_string", "newText"):
                    val = item.get(key)
                    if isinstance(val, str):
                        chunks.append(val)
    return chunks


def _check_shell(cmd: str) -> list[Violation]:
    hits: list[Violation] = []
    views = _command_views(cmd)
    seen: set[str] = set()
    for rule in SHELL_RULES:
        if rule.id in seen:
            continue
        for target in ([cmd] if rule.scope == "raw" else views):
            m = rule.pattern.search(target)
            if m:
                hits.append(Violation(rule.id, rule.why, m.group(0).strip()[:120]))
                seen.add(rule.id)
                break

    m_sec = _SECRET_DIR_RE.search(cmd)
    if m_sec:
        hits.append(
            Violation(
                "no-secret-key-access",
                "Never read, list, or modify SSH keys (~/.ssh/) or app credentials (~/.config/*piagent*/) (AGENTS.md).",
                m_sec.group(0),
            )
        )
    else:
        scrubbed = _APP_TOKEN_ALLOWED_RE.sub("", cmd)
        for view in _command_views(scrubbed):
            if _APP_TOKEN_EXEC_RE.search(view):
                hits.append(
                    Violation(
                        "no-secret-key-access",
                        "Only invoke gh-app-token inline as `GH_TOKEN=$(~/.local/bin/gh-app-token) <gh|python3|scripts/...>`; never print or inspect raw tokens.",
                        "gh-app-token",
                    )
                )
                break
    return hits


def _check_path_and_edits(tool: str, args: dict) -> list[Violation]:
    hits: list[Violation] = []
    raw_path = _extract_path(args)
    if not raw_path:
        return hits

    expanded = os.path.expanduser(raw_path).replace("\\", "/")
    if _SECRET_PATH_RE.search(expanded) or "/.ssh/" in f"{expanded}/":
        hits.append(
            Violation(
                "no-secret-key-access",
                "Never access private keys or credentials in ~/.ssh/ or ~/.config/*piagent*/ (AGENTS.md).",
                raw_path,
            )
        )
        return hits

    norm = raw_path.replace("\\", "/")
    is_write = tool.lower() in WRITE_TOOLS or bool(_extract_written_chunks(args))
    if is_write and _ADR_PATH_RE.search(norm):
        disk_path = Path(expanded)
        existing = ""
        if disk_path.is_file():
            try:
                existing = disk_path.read_text(encoding="utf-8")
            except OSError:
                existing = ""

        already_accepted = bool(_STATUS_ACCEPTED_RE.search(existing))
        existing_amends = set(_AMENDMENT_ACCEPTED_RE.findall(existing))

        for chunk in _extract_written_chunks(args):
            if not already_accepted and _STATUS_ACCEPTED_RE.search(chunk):
                hits.append(
                    Violation(
                        "no-adr-manual-accept",
                        "Write new ADRs with `- **Status:** Proposed`; `.github/workflows/adr-accept.yml` marks them Accepted on human approval (AGENTS.md).",
                        raw_path,
                    )
                )
                break
            new_amends = set(_AMENDMENT_ACCEPTED_RE.findall(chunk)) - existing_amends
            if new_amends:
                hits.append(
                    Violation(
                        "no-adr-manual-accept",
                        "Write ADR amendments as `## Amendment (YYYY-MM-DD, Proposed): ...`; automation records approval (AGENTS.md).",
                        next(iter(new_amends)),
                    )
                )
                break

    return hits


def evaluate_tool_call(tool: str, args: dict) -> list[Violation]:
    hits: list[Violation] = []
    cmd = _extract_command(tool, args)
    if cmd is not None:
        hits.extend(_check_shell(cmd))
    hits.extend(_check_path_and_edits(tool, args))
    return hits


def format_violations(hits: list[Violation], where: str) -> str:
    lines = [f"Blocked by workflow guardrails ({where}):"]
    for h in hits:
        lines.append(f"  - [{h.rule_id}] {h.why} (matched: {h.detail})")
    return "\n".join(lines)


def cmd_check_tool(payload: dict) -> int:
    tool = str(payload.get("tool") or "?")
    args = payload.get("input")
    if not isinstance(args, dict):
        args = {}
    hits = evaluate_tool_call(tool, args)
    if hits:
        print(format_violations(hits, f"tool call: {tool}"), file=sys.stderr)
        return 2
    return 0


def cmd_claude_hook(payload: dict) -> int:
    if payload.get("hook_event_name") != "PreToolUse":
        return 0
    tool = str(payload.get("tool_name") or "?")
    args = payload.get("tool_input")
    if not isinstance(args, dict):
        args = {}
    hits = evaluate_tool_call(tool, args)
    if hits:
        print(format_violations(hits, f"tool call: {tool}"), file=sys.stderr)
        return 2
    return 0


def cmd_antigravity_hook(raw: str) -> int:
    """Always exit 0: Antigravity expects JSON decision on stdout."""
    try:
        payload = json.loads(raw)
        if payload.get("hookEventName") != "PreToolUse":
            print("{}")
            return 0
        call = payload.get("toolCall") or {}
        tool = str(call.get("name") or "?")
        args = call.get("args")
        if not isinstance(args, dict):
            args = {}
        hits = evaluate_tool_call(tool, args)
        if hits:
            out = {"decision": "deny", "reason": format_violations(hits, f"tool call: {tool}")}
        else:
            out = {}
    except Exception as exc:  # noqa: BLE001 - fail closed
        out = {
            "decision": "deny",
            "reason": f"workflow guardrail engine error: {exc!r} (failing closed)",
        }
    print(json.dumps(out))
    return 0


USAGE = """usage: workflow.py <command>
  check-tool        stdin: {"tool": ..., "input": {...}}
  claude-hook       stdin: Claude Code PreToolUse JSON
  antigravity-hook  stdin: Antigravity PreToolUse JSON (always exits 0; decision on stdout)
  rules             list active workflow guardrail rules"""


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(USAGE, file=sys.stderr)
        return 1
    cmd = argv[1]
    try:
        if cmd == "check-tool":
            return cmd_check_tool(json.load(sys.stdin))
        if cmd == "claude-hook":
            return cmd_claude_hook(json.load(sys.stdin))
        if cmd == "antigravity-hook":
            return cmd_antigravity_hook(sys.stdin.read())
        if cmd == "rules":
            listed: set[str] = set()
            for r in SHELL_RULES:
                if r.id not in listed:
                    listed.add(r.id)
                    print(f"{r.id:24} {r.why}")
            print(f"{'no-secret-key-access':24} Never read ~/.ssh/, ~/.config/*piagent*/, or raw app tokens.")
            print(f"{'no-adr-manual-accept':24} Never mark ADRs Accepted by hand; adr-accept.yml owns acceptance.")
            return 0
    except Exception as exc:  # noqa: BLE001 - fail closed
        print(f"workflow guardrail engine error: {exc!r}", file=sys.stderr)
        return 1
    print(USAGE, file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
