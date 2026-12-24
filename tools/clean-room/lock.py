#!/usr/bin/env python3
"""The wall lock: agents can't change the clean-room wall without a human's signed override.

The wall (tools/clean-room/wall.py), the workflow guardrails, their harness
adapters, the git hooks and the clean-room policy are PROTECTED against agent
writes, in two layers:

* tool calls  `check-tool`, `claude-hook`, `antigravity-hook`. A seatbelt:
              shell indirection can get past it.
* commits     `check-staged`, run by .githooks/pre-commit. An agent commit that
              changes a protected path needs an active override.

An override is a countersign override (countersign design 0005, ADR 0005), so
countersign can take this over unchanged:

* the human runs `lock.py unlock --for 30m --reason "..."` at a real terminal;
* it signs canonical JSON {rule, repo, not_before, not_after, reason, nonce,
  created_by} with `ssh-keygen -Y sign -n countersign-override`, using the
  human's passphrase-protected key with ssh-agent and askpass bypassed;
* it verifies the signature against the trust anchor
  ~/.config/countersign/credentials/human/allowed_signers;
* and stores {payload_bytes, signature} in
  ~/.local/state/countersign/overrides/<id>.json.

Agents can't create an override (no terminal, no passphrase), and the lock
blocks them from running `unlock` and from writing countersign's config or
state. Anyone may revoke an override, which only makes the lock stricter.

Speaks countersign's extra-engine protocol: `check-tool` reads
{"tool": ..., "input": {...}} on stdin and exits 0 to allow, non-zero to block.
Stdlib only, Python >= 3.9. Policy: CLEAN_ROOM.md, "Changing the wall".
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import shlex
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path

RULE = "clean-room-wall-lock"
# Never overridable: countersign's own trust anchor, overrides and audit log,
# and the human-only unlock command.
RULE_STATE = "countersign-state"
RULE_HUMAN_ONLY = "human-only-command"

# Relative to the repository root; a trailing slash protects a whole directory.
PROTECTED = (
    "tools/clean-room/",
    "tools/guardrails/",
    ".pi/",
    ".claude/",
    ".agents/",
    ".githooks/",
    "CLEAN_ROOM.md",
    ".github/CODEOWNERS",
)

NAMESPACE = "countersign-override"
MAX_SECONDS = 8 * 3600
FRESH_SECONDS = 120


def repo_root() -> Path:
    return Path(os.environ.get("LEDGE_LOCK_REPO_ROOT") or Path(__file__).resolve().parents[2])


def config_dir() -> Path:
    base = os.environ.get("XDG_CONFIG_HOME") or str(Path.home() / ".config")
    return Path(base) / "countersign"


def state_dir() -> Path:
    base = os.environ.get("XDG_STATE_HOME") or str(Path.home() / ".local" / "state")
    return Path(base) / "countersign"


def anchor_path() -> Path:
    return config_dir() / "credentials" / "human" / "allowed_signers"


def overrides_dir() -> Path:
    return state_dir() / "overrides"


def audit(event: str, **fields: object) -> None:
    """countersign's audit log: a local record for the human (best effort)."""
    try:
        path = state_dir() / "audit.log"
        path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        entry = {"ts": _now_text(), "event": event, "source": "ledge-rs lock.py", **fields}
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry, sort_keys=True) + "\n")
    except OSError as e:
        print(f"wall lock: audit log not written: {e!r}", file=sys.stderr)


def _now_text(now: datetime | None = None) -> str:
    return (now or datetime.now(timezone.utc)).strftime("%Y-%m-%dT%H:%M:%SZ")


def _parse_time(text: str) -> float:
    return datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()


def canonical(payload: dict) -> bytes:
    """The exact bytes that are signed and stored; never re-serialized for verification."""
    return json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def repo_slug() -> str | None:
    """owner/repo of `origin`, the repository an override is scoped to."""
    try:
        url = subprocess.run(
            ["git", "-C", str(repo_root()), "remote", "get-url", "origin"],
            capture_output=True, text=True, timeout=10, check=True,
        ).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    m = re.search(r"github\.com[:/]([\w.-]+/[\w.-]+?)(?:\.git)?/?$", url)
    return m.group(1) if m else None


# ---- what is protected ---------------------------------------------------------


@dataclass(frozen=True)
class Hit:
    rule: str
    detail: str


def protected_rule(path_text: str, cwd: str | Path, root: Path | None = None) -> str | None:
    """The rule that protects this path (in `root`, by default this engine's repository), or None."""
    s = path_text.strip().strip("'\"")
    if not s or "\n" in s or len(s) > 4096:
        return None
    home = str(Path.home())
    s = re.sub(r"^(\$HOME|\$\{HOME\})(?=/|$)", home, s)
    s = os.path.expanduser(s)
    p = Path(s) if os.path.isabs(s) else Path(cwd) / s
    root = (root or repo_root()).resolve()
    for cand in {Path(os.path.normpath(p)), Path(os.path.realpath(p))}:
        for ext in (config_dir(), state_dir()):
            ext = Path(os.path.normpath(ext.expanduser()))
            if cand == ext or ext in cand.parents:
                return RULE_STATE
        try:
            rel = cand.relative_to(root).as_posix()
        except ValueError:
            continue
        for prot in PROTECTED:
            if prot.endswith("/") and (rel + "/").startswith(prot):
                return RULE
            if rel == prot:
                return RULE
    return None


# Tool names that change files, and the argument names that carry their paths.
_WRITE_TOOL = re.compile(r"write|edit|replace|create|delete|remove|move|rename|patch|notebook|insert|append|save", re.I)
_PATH_KEY = re.compile(r"path|file|target|dest|source|dir", re.I)
_SHELL_KEYS = ("command", "CommandLine", "cmd", "script")

_DELIMS = {";", "&&", "||", "|", "&", "(", ")", "|&", ";;"}
_REDIRECTS = {">", ">>", ">|", "&>", "&>>"}
_WRAPPERS = {"sudo", "env", "command", "nohup", "time", "exec", "doas", "nice", "stdbuf"}
_ANY_ARG = {"mv", "rm", "rmdir", "unlink", "shred", "truncate", "touch", "chmod", "chown", "ln", "tee", "patch", "mkdir"}
_LAST_ARG = {"cp", "install", "rsync", "scp"}
_INTERPRETERS = {"python", "python3", "node", "deno", "bun", "perl", "ruby", "sh", "bash", "zsh"}
# What may stand before `lock.py` in a command that runs it.
_LAUNCHERS = _INTERPRETERS | {"uv", "run", "uvx", "poetry", "pdm", "pipx", "exec", "nohup", "timeout"}
# Writing from inside an interpreter, a heredoc or an inline script.
_WRITE_API = re.compile(
    r"write_text|write_bytes|\.write\(|open\([^)]*['\"][wax+]|writeFile|appendFile|createWriteStream|"
    r"shutil\.(copy|move)|os\.(replace|rename|remove|unlink)|rmtree|unlinkSync|renameSync|copyFile"
)
_PATHISH = re.compile(r"[\w./~${}-]*(?:clean-room|guardrails|\.pi|\.claude|\.agents|\.githooks|CLEAN_ROOM\.md|CODEOWNERS|countersign)[\w./-]*")


def _tokens(line: str) -> list[str]:
    lex = shlex.shlex(line, posix=True, punctuation_chars=";&|()<>")
    lex.whitespace_split = True
    lex.commenters = ""
    try:
        return list(lex)
    except ValueError:  # unbalanced quotes: fall back to plain words
        return line.split()


def _segments(tokens: list[str]) -> list[list[str]]:
    segs, cur = [], []
    for t in tokens:
        if t in _DELIMS:
            if cur:
                segs.append(cur)
            cur = []
        else:
            cur.append(t)
    if cur:
        segs.append(cur)
    return segs


def _runs_unlock(args: list[str]) -> bool:
    """`lock.py unlock` in command position (run directly or by an interpreter), not in prose."""
    for i, a in enumerate(args):
        if os.path.basename(a) == "lock.py":
            following = [x for x in args[i + 1 :] if not x.startswith("-")]
            return bool(following) and following[0] == "unlock"
        if not (a.startswith("-") or os.path.basename(a) in _LAUNCHERS):
            return False
    return False


def shell_hits(command: str, cwd: str | Path) -> list[Hit]:
    hits: list[Hit] = []
    text = re.sub(r"\\\r?\n", " ", command)

    def check(arg: str, why: str) -> None:
        rule = protected_rule(arg, cwd)
        if rule:
            hits.append(Hit(rule, f"{why}: {arg}"))

    interpreter_seen = False
    for line in text.splitlines():
        for seg in _segments(_tokens(line)):
            # Redirections first: `... > protected`.
            args: list[str] = []
            i = 0
            while i < len(seg):
                t = seg[i]
                if t in _REDIRECTS and i + 1 < len(seg):
                    check(seg[i + 1], "redirect into")
                    i += 2
                    continue
                if t.startswith((">", ">>")) and len(t.lstrip(">")) > 0 and t not in _REDIRECTS:
                    check(t.lstrip(">"), "redirect into")
                args.append(t)
                i += 1
            while args and (re.match(r"^\w+=", args[0]) or os.path.basename(args[0]) in _WRAPPERS):
                args = args[1:]
            if not args:
                continue
            name = os.path.basename(args[0])
            rest = [a for a in args[1:] if not a.startswith("-") or a == "-"]
            if name in _INTERPRETERS:
                interpreter_seen = True
            if _runs_unlock(args):
                hits.append(Hit(RULE_HUMAN_ONLY, "lock.py unlock needs the human at a terminal"))
            if name in ("sh", "bash", "zsh", "dash") and "-c" in args[1:-1]:
                # `bash -c '...'`: check the inner script like a command line of its own.
                hits.extend(shell_hits(args[args.index("-c", 1) + 1], cwd))
            if name in _ANY_ARG:
                for a in rest:
                    check(a, name)
            elif name in _LAST_ARG and rest:
                check(rest[-1], name)
            elif name == "dd":
                for a in rest:
                    if a.startswith("of="):
                        check(a[3:], "dd of")
            elif name in ("sed", "perl") and any(a.startswith("-i") or a == "--in-place" for a in args[1:]):
                for a in rest:
                    check(a, f"{name} -i")
            elif name == "git":
                sub = next((a for a in args[1:] if not a.startswith("-")), "")
                if sub in ("checkout", "restore", "rm", "mv"):
                    for a in rest[1:]:
                        check(a, f"git {sub}")
    if interpreter_seen and _WRITE_API.search(text):
        # A script that writes files (#253): a protected path counts where a
        # script could write to it. That's a whole string literal, also a
        # fragment it builds a path from (`'clean-room'`, `'CODEOWNERS'`), or
        # an argument the script is given. Not prose inside a longer string,
        # and not the script an interpreter runs (`python3 tools/clean-room/wall.py`).
        for lit in _string_literals(text):
            if _PATHISH.fullmatch(lit):
                rule = protected_rule(lit, cwd) or RULE
                hits.append(Hit(rule, f"script writes to: {lit}"))
        for arg in _interpreter_args(text):
            check(arg, "script writes to")
    return list({(h.rule, h.detail): h for h in hits}.values())


_LITERAL = re.compile(r"(['\"])([^'\"\n]+)\1")


def _string_literals(text: str) -> list[str]:
    """Quoted strings in `text`, without their quotes (shell or script)."""
    return [m.group(2).strip() for m in _LITERAL.finditer(text)]


def _interpreter_args(text: str) -> list[str]:
    """Arguments given to interpreter commands in `text`, after the script
    they run: `python3 x.py ARG`, `python3 - ARG`, `python3 -c CODE ARG`,
    `python3 -m MOD ARG`."""
    out: list[str] = []
    for line in text.splitlines():
        for seg in _segments(_tokens(line)):
            args = [t for t in seg if t not in _REDIRECTS and not t.startswith("<")]
            while args and (re.match(r"^\w+=", args[0]) or os.path.basename(args[0]) in _WRAPPERS):
                args = args[1:]
            if not args or os.path.basename(args[0]) not in _INTERPRETERS:
                continue
            i = 1
            while i < len(args):
                a = args[i]
                if a in ("-c", "-e", "-m"):  # code or module: the next token
                    i += 2
                    break
                if a == "-" or not a.startswith("-"):  # stdin or the script file
                    i += 1
                    break
                i += 1
            out.extend(a for a in args[i:] if not a.startswith("-"))
    return out


def _strings_by_key(value: object, key: str = "") -> list[tuple[str, str]]:
    if isinstance(value, str):
        return [(key, value)]
    if isinstance(value, dict):
        return [kv for k, v in value.items() for kv in _strings_by_key(v, str(k))]
    if isinstance(value, (list, tuple)):
        return [kv for v in value for kv in _strings_by_key(v, key)]
    return []


def tool_hits(tool: str, args: object, cwd: str | Path) -> list[Hit]:
    """Would this tool call change a protected path?"""
    pairs = _strings_by_key(args)
    shell = [v for k, v in pairs if k in _SHELL_KEYS]
    if shell:
        return [h for c in shell for h in shell_hits(c, cwd)]
    if not _WRITE_TOOL.search(tool or ""):
        return []
    hits = []
    for k, v in pairs:
        if _PATH_KEY.search(k):
            rule = protected_rule(v, cwd)
            if rule:
                hits.append(Hit(rule, f"{tool}: {v}"))
    return hits


# ---- overrides -----------------------------------------------------------------


def _ssh_env() -> dict:
    """ssh-agent and askpass bypassed: only the passphrase typed at the terminal unlocks the key."""
    env = {k: v for k, v in os.environ.items() if k not in ("SSH_AUTH_SOCK", "SSH_ASKPASS", "DISPLAY")}
    env["SSH_ASKPASS_REQUIRE"] = "never"
    return env


def verify(payload_bytes: bytes, signature: str, anchor: Path) -> str | None:
    """The principal whose key signed `payload_bytes`, or None."""
    with tempfile.TemporaryDirectory() as d:
        sig = Path(d) / "payload.sig"
        sig.write_text(signature)
        try:
            found = subprocess.run(
                ["ssh-keygen", "-Y", "find-principals", "-s", str(sig), "-f", str(anchor)],
                capture_output=True, text=True, timeout=10, env=_ssh_env(),
            )
            for principal in found.stdout.split():
                ok = subprocess.run(
                    ["ssh-keygen", "-Y", "verify", "-n", NAMESPACE, "-I", principal, "-f", str(anchor), "-s", str(sig)],
                    input=payload_bytes, capture_output=True, timeout=10, env=_ssh_env(),
                )
                if ok.returncode == 0:
                    return principal
        except (OSError, subprocess.SubprocessError):
            return None
    return None


def active_override(rule: str = RULE, now: float | None = None) -> dict | None:
    """A valid override for `rule` in this repository, or None (the lock stays strict)."""
    anchor, folder = anchor_path(), overrides_dir()
    if not anchor.is_file() or not folder.is_dir():
        return None
    now = datetime.now(timezone.utc).timestamp() if now is None else now
    repo = (repo_slug() or "").lower()
    for f in sorted(folder.glob("*.json")):
        try:
            record = json.loads(f.read_text(encoding="utf-8"))
            payload_bytes = record["payload_bytes"].encode("utf-8")
            payload = json.loads(payload_bytes)
            start, end = _parse_time(payload["not_before"]), _parse_time(payload["not_after"])
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            continue
        if payload.get("rule") != rule:
            continue
        if payload.get("repo") != "*" and (not repo or str(payload.get("repo", "")).lower() != repo):
            continue
        if not (start <= now < end) or end - start > MAX_SECONDS:
            continue
        principal = verify(payload_bytes, record.get("signature", ""), anchor)
        if principal and principal == payload.get("created_by"):
            return {**payload, "id": f.stem}
    return None


def decide(hits: list[Hit]) -> tuple[list[Hit], dict | None]:
    """Hits that still block after overrides, and the override that was used."""
    if not hits:
        return [], None
    override = active_override() if any(h.rule == RULE for h in hits) else None
    blocking = [h for h in hits if not (override and h.rule == RULE)]
    return blocking, override


def explain(hits: list[Hit], where: str) -> str:
    lines = [f"Blocked by the ledge-rs wall lock ({where}). See CLEAN_ROOM.md, 'Changing the wall'."]
    for h in hits:
        lines.append(f"  - [{h.rule}] {h.detail}")
    if any(h.rule == RULE for h in hits):
        lines.append(
            "Only Gian can unlock the wall, at his own terminal: "
            "python3 tools/clean-room/lock.py unlock --for 30m --reason '...'. Ask him; do not look for another route."
        )
    return "\n".join(lines)


def _blocked(tool: str, args: object, cwd: str | Path) -> str | None:
    blocking, override = decide(tool_hits(tool, args, cwd))
    if override:
        audit("override.used", rule=RULE, repo=override.get("repo"), id=override.get("id"), tool=tool)
    return explain(blocking, f"tool call: {tool}") if blocking else None


# ---- commands ------------------------------------------------------------------


def cmd_check_tool(payload: dict) -> int:
    reason = _blocked(str(payload.get("tool") or "?"), payload.get("input", {}), payload.get("cwd") or os.getcwd())
    if reason:
        print(reason, file=sys.stderr)
        return 2
    return 0


def cmd_claude_hook(payload: dict) -> int:
    """Claude Code: exit 2 blocks a PreToolUse call."""
    if payload.get("hook_event_name") != "PreToolUse":
        return 0
    reason = _blocked(str(payload.get("tool_name") or "?"), payload.get("tool_input", {}), payload.get("cwd") or os.getcwd())
    if reason:
        print(reason, file=sys.stderr)
        return 2
    return 0


def cmd_antigravity_hook(raw: str) -> int:
    """Antigravity fails open on errors: always exit 0 with an explicit decision."""
    try:
        payload = json.loads(raw)
        if payload.get("hookEventName") != "PreToolUse":
            out: dict = {}
        else:
            call = payload.get("toolCall") or {}
            cwd = payload.get("cwd") or os.getcwd()
            reason = _blocked(str(call.get("name") or "?"), call.get("args", {}), cwd)
            out = {"decision": "deny", "reason": reason} if reason else {}
    except Exception as e:  # noqa: BLE001 - fail closed
        out = {"decision": "deny", "reason": f"wall lock engine error: {e!r} (failing closed)"}
    print(json.dumps(out))
    return 0


def _is_agent_commit() -> bool:
    if any(os.environ.get(v) for v in ("PI_SESSION_ID", "CLAUDE_CODE_SESSION_ID", "LEDGE_AGENT_SESSION_ID")):
        return True
    ident = subprocess.run(["git", "var", "GIT_COMMITTER_IDENT"], capture_output=True, text=True).stdout
    return "[bot]" in ident


def cmd_check_staged() -> int:
    """pre-commit: an agent commit that changes the wall needs an active override."""
    if not _is_agent_commit():
        return 0
    # The repository being committed to (git runs hooks at its top level).
    top = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip()
    root = Path(top) if top else repo_root()
    names = subprocess.run(
        ["git", "-C", str(root), "diff", "--cached", "--name-only", "--diff-filter=ACDMRT", "-z"],
        capture_output=True, text=True, check=True,
    ).stdout.split("\0")
    touched = [n for n in names if n and protected_rule(str(root / n), root, root)]
    if not touched:
        return 0
    override = active_override()
    if override:
        audit("override.used", rule=RULE, repo=override.get("repo"), id=override.get("id"), files=touched)
        return 0
    print(explain([Hit(RULE, f"commit changes {n}") for n in touched], "agent commit"), file=sys.stderr)
    return 1


def _principal_for(pub_key: str, anchor: Path) -> str | None:
    """The anchor's principal for this public key (`type base64` must match)."""
    want = pub_key.split()[:2]
    for line in anchor.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        fields = shlex.split(line)
        for i in range(1, len(fields) - 1):
            if fields[i : i + 2] == want:
                return fields[0]
    return None


def key_has_passphrase(private_key: Path) -> bool:
    """ssh-keygen can't read the key with an empty passphrase."""
    p = subprocess.run(
        ["ssh-keygen", "-y", "-P", "", "-f", str(private_key)],
        capture_output=True, timeout=10, env=_ssh_env(), stdin=subprocess.DEVNULL,
    )
    return p.returncode != 0


def _signing_key(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).expanduser()
    configured = subprocess.run(
        ["git", "config", "--get", "user.signingkey"], capture_output=True, text=True
    ).stdout.strip()
    if not configured or configured.startswith("key::"):
        raise SystemExit("unlock: pass --key PATH (git's user.signingkey is not a key file)")
    path = Path(configured).expanduser()
    return path.with_suffix("") if path.suffix == ".pub" else path


def _duration(text: str) -> int:
    m = re.fullmatch(r"(\d+)([mh])", text)
    if not m:
        raise SystemExit("unlock: --for takes minutes or hours, such as 30m or 2h")
    seconds = int(m.group(1)) * (60 if m.group(2) == "m" else 3600)
    if not 0 < seconds <= MAX_SECONDS:
        raise SystemExit("unlock: --for must be more than 0 and at most 8h")
    return seconds


def cmd_unlock(argv: list[str]) -> int:
    """Human-only: sign an override at the terminal (countersign design 0005)."""
    ap = argparse.ArgumentParser(prog="lock.py unlock")
    ap.add_argument("--for", dest="duration", default="60m")
    ap.add_argument("--reason", required=True)
    ap.add_argument("--all-repos", action="store_true")
    ap.add_argument("--key", help="private signing key (default: git's user.signingkey without .pub)")
    args = ap.parse_args(argv)
    seconds = _duration(args.duration)

    try:
        # A raw read-write descriptor: Python's "r+" text mode needs a seekable file,
        # which a terminal isn't. Text goes out through a write-only wrapper, and
        # ssh-keygen gets the same descriptor (read-write) for its passphrase prompt.
        tty_fd = os.open("/dev/tty", os.O_RDWR | os.O_NOCTTY)
    except OSError as e:
        print(f"unlock: this is a human-only action and needs an interactive terminal ({e})", file=sys.stderr)
        return 1
    tty = os.fdopen(tty_fd, "w", encoding="utf-8")
    with tty:
        anchor = anchor_path()
        if not anchor.is_file():
            print(f"unlock: no trust anchor at {anchor}; see CLEAN_ROOM.md, 'Changing the wall'", file=sys.stderr)
            return 1
        key = _signing_key(args.key)
        pub = key.with_name(key.name + ".pub")
        if not key.is_file() or not pub.is_file():
            print(f"unlock: signing key {key} (and {pub.name}) not found", file=sys.stderr)
            return 1
        if not key_has_passphrase(key):
            print("unlock: refusing a signing key without a passphrase", file=sys.stderr)
            return 1
        principal = _principal_for(pub.read_text(encoding="utf-8"), anchor)
        if not principal:
            print(f"unlock: {pub} is not in the trust anchor {anchor}", file=sys.stderr)
            return 1
        repo = "*" if args.all_repos else repo_slug()
        if not repo:
            print("unlock: can't tell this repository's owner/repo from `origin`; use --all-repos", file=sys.stderr)
            return 1
        now = datetime.now(timezone.utc).replace(microsecond=0)
        payload = {
            "created_by": principal,
            "nonce": secrets.token_hex(32),
            "not_after": _now_text(now + timedelta(seconds=seconds)),
            "not_before": _now_text(now),
            "reason": args.reason,
            "repo": repo,
            "rule": RULE,
        }
        payload_bytes = canonical(payload)
        digest = hashlib.sha256(payload_bytes).hexdigest()
        tty.write(
            "\nUnlock the clean-room wall for agents\n"
            f"  rule:    {RULE}\n  repo:    {repo}\n"
            f"  until:   {payload['not_after']} ({args.duration})\n  reason:  {args.reason}\n"
            f"  digest:  {digest[:16]}\n"
            "ssh-keygen will now ask for the passphrase of your signing key.\n\n"
        )
        tty.flush()
        with tempfile.TemporaryDirectory() as d:
            msg = Path(d) / "override.json"
            msg.write_bytes(payload_bytes)
            signed = subprocess.run(
                ["ssh-keygen", "-Y", "sign", "-n", NAMESPACE, "-f", str(key), str(msg)],
                stdin=tty, stdout=tty, stderr=tty, env=_ssh_env(), timeout=300,
            )
            sig_path = msg.with_name(msg.name + ".sig")
            if signed.returncode != 0 or not sig_path.is_file():
                print("unlock: signing failed; nothing was unlocked", file=sys.stderr)
                return 1
            signature = sig_path.read_text()
        if datetime.now(timezone.utc).timestamp() - _parse_time(payload["not_before"]) > FRESH_SECONDS:
            print("unlock: the signature took more than 120 s; nothing was unlocked", file=sys.stderr)
            return 1
        if verify(payload_bytes, signature, anchor) != principal:
            print("unlock: the signature does not verify against the trust anchor", file=sys.stderr)
            return 1
        folder = overrides_dir()
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        out = folder / f"{digest[:16]}.json"
        fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump({"payload_bytes": payload_bytes.decode("utf-8"), "signature": signature}, f)
        audit("override.created", rule=RULE, repo=repo, id=out.stem, not_after=payload["not_after"], reason=args.reason)
        print(f"unlocked: {RULE} for {repo} until {payload['not_after']} (override {out.stem})")
    return 0


def cmd_status() -> int:
    override = active_override()
    if override:
        print(f"unlocked: {RULE} for {override['repo']} until {override['not_after']} "
              f"(override {override['id']}, by {override['created_by']}: {override['reason']})")
    else:
        print(f"locked: {RULE} (no valid override; trust anchor {anchor_path()})")
    return 0


def cmd_revoke(override_id: str) -> int:
    """Anyone may revoke: deleting an override only makes the lock stricter."""
    if not re.fullmatch(r"[0-9a-f]{16}", override_id):
        print("revoke: override IDs are 16 hex characters", file=sys.stderr)
        return 1
    path = overrides_dir() / f"{override_id}.json"
    if not path.is_file():
        print(f"revoke: no override {override_id}", file=sys.stderr)
        return 1
    path.unlink()
    audit("override.revoked", rule=RULE, id=override_id)
    print(f"revoked override {override_id}")
    return 0


USAGE = """usage: lock.py <command>
  check-tool        stdin: {"tool": ..., "input": {...}}  (countersign extra-engine protocol)
  claude-hook       stdin: Claude Code PreToolUse JSON (exit 2 blocks)
  antigravity-hook  stdin: Antigravity PreToolUse JSON (always exits 0; decision on stdout)
  check-staged      pre-commit: an agent commit changing the wall needs an override
  unlock --for 30m --reason TEXT [--all-repos] [--key PATH]   human-only, at a terminal
  status            is the wall unlocked right now?
  revoke ID         delete an override
  rules             list what is protected"""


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
        if cmd == "check-staged":
            return cmd_check_staged()
        if cmd == "unlock":
            return cmd_unlock(argv[2:])
        if cmd == "status":
            return cmd_status()
        if cmd == "revoke" and len(argv) == 3:
            return cmd_revoke(argv[2])
        if cmd == "rules":
            print(f"{RULE} (overridable): " + ", ".join(PROTECTED))
            print(f"{RULE_STATE} (never): {config_dir()}, {state_dir()}")
            print(f"{RULE_HUMAN_ONLY} (never): lock.py unlock")
            return 0
    except SystemExit:
        raise
    except Exception as e:  # noqa: BLE001 - fail closed, say why
        print(f"wall lock engine error: {e!r}", file=sys.stderr)
        return 2  # Claude Code only blocks on 2; every other caller blocks on non-zero
    print(USAGE, file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
