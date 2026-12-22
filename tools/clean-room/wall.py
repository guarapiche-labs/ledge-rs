#!/usr/bin/env python3
"""The clean-room wall: one rule engine, many adapters.

ledge-rs is written from public prose documentation only.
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
Exception: `claude-hook` exits 2 on engine errors too (Claude Code only blocks
on 2), and answers prompts and tool output with JSON on stdout and exit 0.
Exception: `antigravity-hook` always exits 0 and puts the decision in JSON on
stdout, because Antigravity ignores (fails open on) non-zero exits.

See CLEAN_ROOM.md for the policy this file enforces.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import unquote

try:  # POSIX; on Windows the verdict log is appended without a lock
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None  # type: ignore[assignment]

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


# Any GitHub repository whose name contains "lakefs": the upstream repository,
# its forks and sibling repositories, and third-party wrappers that bundle a
# Treeverse client (CLEAN_ROOM.md). Our own repositories never use the name.
_ANY_REPO = r"[\w.-]+/[\w.-]*lakefs[\w.-]*"

# Public, non-source pages on GitHub that the project cites on purpose.
_ALLOWED_GITHUB_FILES = (
    _r(
        rf"(https?://)?(www\.)?github\.com/{_REPO}/(blob|raw)/(refs/heads/)?[^/\s?#]+/(LICENSE|README\.md)"
        r"(\?(raw=true|plain=1))?(#[\w-]*)?/?"
    ),
    _r(rf"(https?://)?raw\.githubusercontent\.com/{_REPO}/(refs/heads/)?[^/\s?#]+/(LICENSE|README\.md)"),
)

# The first argument after a command and its flags (e.g. `strings -a ./x`).
_FIRST_ARG = r"\s+(-\S+\s+)*"

# Query syntax that reads files or blobs (object(...), expression:, `... on Blob`),
# so prose that merely mentions the API and blobs is not blocked.
_GQL_SYNTAX = r"(\bobject\s*\(|\bexpression\s*:|\bon\s+(Blob|Tree)\b|\bfiles\s*[({])"

RULES: tuple[Rule, ...] = (
    # ---- access: GitHub views of the source tree -------------------------
    Rule(
        "github-source-view",
        "access",
        _r(
            rf"github\.com/{_ANY_REPO}/"
            r"(tree|blob|raw|blame|commits?|compare|archive|zipball|tarball|find|search|"
            r"pull/\d+(/(files|commits|changes)|\.(diff|patch)))\b"
        ),
        "GitHub page that shows lakeFS source or diffs",
        _ALLOWED_GITHUB_FILES,
    ),
    Rule(
        "github-raw",
        "access",
        _r(rf"(raw|patch-diff)\.githubusercontent\.com/(raw/)?{_ANY_REPO}/"),
        "raw lakeFS source file, diff or patch",
        _ALLOWED_GITHUB_FILES,
    ),
    Rule(
        "github-codeload",
        "access",
        _r(rf"codeload\.github\.com/{_ANY_REPO}"),
        "lakeFS source archive download",
    ),
    Rule(
        "github-api-source",
        "access",
        _r(
            rf"(^|[\s/'\"=])(repos/{_ANY_REPO}|repositories/\d+)/"
            r"(contents|git/|tarball|zipball|commits|compare|pulls/\d+/(files|commits))"
        ),
        "GitHub API call that returns lakeFS source or diffs",
    ),
    Rule(
        "github-api-diff-media",
        "access",
        _r(
            r"application/vnd\.github[\w.+-]*\.(diff|patch|raw)\b[^\n]*lakefs"
            r"|lakefs[^\n]*application/vnd\.github[\w.+-]*\.(diff|patch|raw)\b"
        ),
        "GitHub API request for a lakeFS diff, patch or raw file",
    ),
    Rule(
        "github-graphql-source",
        "access",
        _r(
            rf"graphql[\s\S]{{0,400}}?lakefs[\s\S]{{0,400}}?{_GQL_SYNTAX}"
            rf"|graphql[\s\S]{{0,400}}?{_GQL_SYNTAX}[\s\S]{{0,400}}?lakefs"
        ),
        "GitHub GraphQL query for lakeFS files or diffs",
    ),
    Rule(
        "git-clone",
        "access",
        _r(
            r"\bgit\b[^\n|;&]*\b(clone|fetch|pull|submodule|subtree|archive|remote\s+(add|set-url))\b[^\n|;&]*"
            rf"({_REPO}|[\w.-]+\.\w+[:/]{_ANY_REPO})"
        ),
        "cloning, fetching or archiving the lakeFS repository or a fork",
    ),
    Rule(
        "gh-cli-source",
        "access",
        _r(
            r"\bgh\s+(repo\s+(clone|fork|sync)|search\s+code|browse|pr\s+(diff|checkout)|release\s+download)\b"
            rf"[^\n|;&]*{_ANY_REPO}"
        ),
        "gh CLI command that fetches lakeFS source, diffs or release assets",
    ),
    Rule(
        "gh-pr-files",
        "access",
        _r(
            rf"\bgh\s+pr\s+view\b[^\n|;&]*--json[=\s][^\n|;&]*\b(files|commits)\b[^\n|;&]*{_ANY_REPO}"
            rf"|\bgh\s+pr\s+view\b[^\n|;&]*{_ANY_REPO}[^\n|;&]*--json[=\s][^\n|;&]*\b(files|commits)\b"
        ),
        "gh CLI listing the files or commits of a lakeFS pull request",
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
            r"gitlab\.com|bitbucket\.org|codeberg\.org)\S*(treeverse|lakefs)"
        ),
        "mirror, code search or AI summary of lakeFS source",
    ),
    # ---- access: client packages (their source is lakeFS code) ------------
    # lakefs-spec is third-party, but it installs the Treeverse Python SDK.
    Rule(
        "client-package-install",
        "access",
        _r(
            r"\b(pip3?\s+(download|install|wheel)|uv\s+(pip\s+install|add|run\s+--with|tool\s+(install|run))|uvx|"
            r"poetry\s+add|pipx\s+(install|run)|pdm\s+add|(conda|mamba|micromamba)\s+install|"
            r"npm\s+(i|install|pack|exec)|npx|yarn\s+(add|dlx)|pnpm\s+(add|dlx)|bunx|bun\s+add|"
            r"brew\s+(install|fetch|tap))\b"
            r"[^\n|;&]*(?<![\w-])(lakefs|lakefs[-_](sdk|client|spec|enterprise[-_]sdk)|@?treeverse/[\w-]+)(?![\w-])"
        ),
        "installing a lakeFS client package, or a wrapper that installs one",
    ),
    Rule(
        "client-package-download",
        "access",
        _r(
            r"(pypi\.org/(pypi|simple|project)|files\.pythonhosted\.org|registry\.npmjs\.org|registry\.yarnpkg\.com|"
            r"unpkg\.com|cdn\.jsdelivr\.net/(npm|gh)|esm\.sh|repo1?\.maven\.org|repo\.maven\.apache\.org|"
            r"javadoc\.io|anaconda\.org)\S*(lakefs|treeverse)"
            r"|treeverse-clients[\w.-]*\.amazonaws\.com"
        ),
        "downloading a lakeFS client package or its docs from a registry or CDN",
    ),
    Rule(
        "client-package-path",
        "access",
        _r(
            r"site-packages/(lakefs|lakefs_sdk|lakefs_client|lakefs_spec|lakefs_enterprise\w*)(/|\b)"
            r"|node_modules/@(treeverse)/"
        ),
        "reading an installed lakeFS client package",
    ),
    Rule(
        "maven-client",
        "access",
        _r(
            r"maven2?/io/lakefs/|\bio\.lakefs:[\w-]+-(sources|javadoc)\b"
            r"|\b(mvnw?|gradlew?|coursier|cs|sbt)\b[^\n|;&]*\bio\.lakefs\b"
        ),
        "downloading lakeFS Java/Hadoop clients or their sources",
    ),
    # ---- access: API specs and generated reference docs (decided 2026-12-17)
    Rule(
        "openapi-spec",
        "access",
        # ledge's own future spec is named openapi.yaml, so only swagger.* is
        # blocked generally; openapi.* only next to a lakeFS name.
        _r(r"\bswagger\.(ya?ml|json)\b|(lakefs|treeverse)\S*\bopenapi\.(ya?ml|json)\b"),
        "lakeFS OpenAPI spec file (not used, from any host or version)",
    ),
    Rule(
        "generated-reference-docs",
        "access",
        _r(
            r"\bpydocs[\w-]*\.lakefs\.io|docs\.lakefs\.io/([\w.-]+/)?reference/api\b"
            r"|swagger-ui[^\n]*lakefs|lakefs[^\n]*swagger-ui"
        ),
        "API reference or SDK docs generated from the lakeFS spec or source",
    ),
    # ---- access: lakeFS releases, of any version (Gian, 2026-12-22) -------
    Rule(
        "lakefs-container-image",
        "access",
        _r(
            rf"{_REPO}[\w-]*(:\w|@sha256:)"
            r"|\b(docker\.io|registry-1\.docker\.io|index\.docker\.io|ghcr\.io|quay\.io|public\.ecr\.aws|"
            rf"gcr\.io|mirror\.gcr\.io)/(library/)?{_REPO}"
            r"|\b(docker|podman|nerdctl|crictl|ctr|skopeo|oras|cosign|crane|buildah|kind|k3d|minikube)\b"
            rf"[^\n|;&]*{_REPO}"
            rf"|\bimage:\s*['\"]?([\w.-]+(:\d+)?/)?{_REPO}"
            # Dockerfile instruction; case-sensitive so prose ("from ...") is fine.
            rf"|(^|\n)\s*(?-i:FROM)\s+([\w.-]+(:\d+)?/)?{_REPO}"
        ),
        "lakeFS container image (no lakeFS release is run or pulled, of any version)",
    ),
    Rule(
        "lakefs-enterprise",
        "access",
        _r(r"lakefs[-_]enterprise"),
        "lakeFS Enterprise image, package or chart",
    ),
    Rule(
        "lakefs-release-download",
        "access",
        _r(
            rf"github\.com/{_ANY_REPO}/releases/(latest/)?download/"
            rf"|repos/{_ANY_REPO}/releases/assets\b"
            r"|\blakefs_v?\d+\.\d+\.\d+_(linux|darwin|windows)"
            r"|\bcharts\.lakefs\.io\b"
            r"|\bhelm\s+(install|upgrade|pull|fetch|template|show)\b[^\n|;&]*\blakefs/"
        ),
        "lakeFS release binary, archive or Helm chart (no lakeFS release is used, of any version)",
    ),
    Rule(
        "binary-inspection",
        "access",
        _r(
            r"\b(strings|objdump|nm|readelf|otool|radare2|r2|rizin|ghidra\w*|jadx|javap|cfr|binwalk|decompile\w*|"
            rf"go\s+tool\s+(objdump|nm)|go\s+version\s+-m){_FIRST_ARG}\S*lakefs"
        ),
        "inspecting a lakeFS binary or archive",
    ),
    # ---- canary: proves the wall is live in a session (CLEAN_ROOM.md) ------
    Rule(
        "wall-canary",
        "access",
        _r(r"\bwall-canary:\d{4}\b"),
        "canary: the clean-room wall is active in this session (this block is expected)",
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
    Rule(
        "go-module-root",
        "content",
        # A quoted import of the module root, or its go.mod `module` line.
        _r(rf"\"github\.com/{_REPO}(/v\d+)?\"|(^|\n)\s*module\s+github\.com/{_REPO}\b"),
        "lakeFS Go module root import or go.mod line (indicates lakeFS source text)",
    ),
    Rule(
        "go-package-graveler",
        "content",
        # Graveler is the name the public architecture docs give lakeFS's versioning engine.
        _r(r"(^|\n)\s*package\s+graveler\b"),
        "Go package clause of lakeFS's versioning engine",
    ),
    Rule(
        "treeverse-copyright",
        "content",
        _r(r"\bcopyright\s+(\(c\)\s*|\u00a9\s*)?(\d{4}(\s*[-,]\s*\d{4})*,?\s+)?treeverse\b"),
        "Treeverse copyright header (indicates lakeFS source text)",
    ),
    Rule(
        "lakefs-openapi-document",
        "content",
        # The info block of the spec, or the header OpenAPI Generator writes into SDK files.
        _r(
            r"\btitle[\"']?\s*:\s*[\"']?lakeFS\s+API\b"
            r"|\blakeFS\s+API\b[\s\S]{0,600}?(The\s+version\s+of\s+the\s+OpenAPI\s+document|Generated\s+by:?\s+OpenAPI\s+Generator)"
        ),
        "lakeFS OpenAPI document or SDK code generated from it",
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


# Every rule needs one of these in the text to match (test_wall checks this).
_NAMES = re.compile(r"lakefs|treeverse|swagger|graveler|repositories/\d", re.IGNORECASE)


def _normalized(text: str) -> str:
    """Undo simple shell and URL disguises: line continuations, percent-encoding, quotes.

    Regexes cannot see through real indirection (variables, base64, scripts);
    this only closes the cheap tricks. See CLEAN_ROOM.md "Known limits".
    """
    t = re.sub(r"\\\r?\n", "", text)
    for _ in range(3):
        decoded = unquote(t)
        if decoded == t:
            break
        t = decoded
    # Quotes and backslashes inside a word: shell joins `a'b'c` and `a\bc` into abc.
    return re.sub(r"""['"]|\\(?=\S)""", "", t)


def find(text: str, rules: tuple[Rule, ...] = RULES) -> list[Hit]:
    hits: list[Hit] = []
    variants = [text]
    normalized = _normalized(text)
    # The raw text is always checked by every rule. The normalized copy only
    # matters if undoing a disguise revealed a name the rules look for.
    if normalized != text and _NAMES.search(normalized):
        variants.append(normalized)
    for rule in rules:
        for variant in variants:
            hit = _first_hit(rule, variant)
            if hit:
                hits.append(hit)
                break  # one hit per rule is enough to explain a block
    _SEEN.extend(hits)
    return hits


def _first_hit(rule: Rule, text: str) -> Hit | None:
    for m in rule.pattern.finditer(text):
        if rule.allow:
            token = _token_at(text, m.start()).rstrip(".")
            if any(a.fullmatch(token) for a in rule.allow):
                continue
        return Hit(rule, m.group(0).strip())
    return None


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
        "ledge-rs is built only from public lakeFS prose documentation; no lakeFS "
        "source or release of any version is used. Do not retry with another route."
    )
    return "\n".join(lines)


# ---- verdict log (CLEAN_ROOM.md, "Evidence") -------------------------------

# Hits found while answering one hook call, for its log entry.
_SEEN: list[Hit] = []
# Engine errors an adapter turned into a deny itself (Antigravity), for the same entry.
_ENGINE_ERRORS: list[str] = []
_GENESIS = "0" * 64
_HOOK_COMMANDS = ("check-tool", "check-text", "check-prompt", "claude-hook", "antigravity-hook")


def log_path() -> Path | None:
    """Outside the repository and per user; LEDGE_CLEAN_ROOM_LOG overrides it ("off" disables)."""
    override = os.environ.get("LEDGE_CLEAN_ROOM_LOG")
    if override == "off":
        return None
    if override:
        return Path(override)
    state = os.environ.get("XDG_STATE_HOME") or str(Path.home() / ".local" / "state")
    return Path(state) / "ledge-rs" / "clean-room" / "verdicts.jsonl"


def _engine_hash() -> str:
    """The git blob hash of this file, so an entry names the exact rule set."""
    data = Path(__file__).read_bytes()
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def _last_line_hash(f) -> str:  # noqa: ANN001 - binary file object
    f.seek(0, os.SEEK_END)
    pos = f.tell()
    buf = b""
    while pos > 0:
        step = min(65536, pos)
        pos -= step
        f.seek(pos)
        buf = f.read(step) + buf
        body = buf.rstrip(b"\n")
        cut = body.rfind(b"\n")
        if cut != -1:
            return hashlib.sha256(body[cut + 1 :]).hexdigest()
    body = buf.rstrip(b"\n")
    return hashlib.sha256(body).hexdigest() if body else _GENESIS


def _append_entry(path: Path, entry: dict) -> None:
    """Append under an exclusive lock; each line carries the hash of the line before."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(fd, "r+b") as f:
        if fcntl is not None:
            fcntl.flock(f, fcntl.LOCK_EX)
        entry["prev"] = _last_line_hash(f)
        f.write(json.dumps(entry, sort_keys=True).encode() + b"\n")


def record(cmd: str, raw: str, verdict: str) -> None:
    """Log one decision: what was checked (as a hash), where, and the outcome.

    Never raises and never changes a verdict; a failure only warns on stderr.
    """
    try:
        path = log_path()
        if path is None:
            return
        payload: dict = {}
        if cmd in ("check-tool", "claude-hook", "antigravity-hook"):
            try:
                parsed = json.loads(raw)
                payload = parsed if isinstance(parsed, dict) else {}
            except ValueError:
                pass
        call = payload.get("toolCall") if isinstance(payload.get("toolCall"), dict) else {}
        default_event = {"check-tool": "tool_call", "check-text": "tool_result", "check-prompt": "input"}
        entry = {
            "v": 1,
            "ts": datetime.now(timezone.utc).isoformat(timespec="milliseconds"),
            "adapter": {"claude-hook": "claude-code", "antigravity-hook": "antigravity"}.get(
                cmd, os.environ.get("LEDGE_WALL_ADAPTER") or ("pi" if os.environ.get("PI_SESSION_ID") else "cli")
            ),
            "event": payload.get("hook_event_name") or payload.get("hookEventName") or default_event.get(cmd),
            "session": payload.get("session_id")
            or payload.get("conversationId")
            or os.environ.get("PI_SESSION_ID")
            or os.environ.get("CLAUDE_CODE_SESSION_ID"),
            "tool": payload.get("tool_name") or payload.get("tool") or call.get("name"),
            "input_sha256": hashlib.sha256(raw.encode("utf-8", "surrogatepass")).hexdigest(),
            "verdict": verdict,
            "rules": sorted({h.rule.id for h in _SEEN}),
            "engine": _engine_hash(),
        }
        _append_entry(path, entry)
    except Exception as e:  # noqa: BLE001 - logging must not change a verdict
        print(f"clean-room wall: verdict log not written: {e!r}", file=sys.stderr)


def cmd_verify_log(path: Path) -> int:
    """Check the hash chain of a verdict log; exit 2 at the first broken link."""
    prev, n = _GENESIS, 0
    with open(path, "rb") as f:
        for n, line in enumerate(f, 1):
            line = line.rstrip(b"\n")
            try:
                ok = json.loads(line).get("prev") == prev
            except ValueError:
                ok = False
            if not ok:
                print(f"verdict log {path}: chain broken at line {n}", file=sys.stderr)
                return 2
            prev = hashlib.sha256(line).hexdigest()
    print(f"verdict log {path}: {n} entries, chain intact (head {prev[:16]})")
    return 0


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
    """Tool output: only content rules (a page may mention a URL it doesn't fetch)."""
    hits = find(text, CONTENT_RULES)
    if hits:
        print(explain(hits, where), file=sys.stderr)
        return 2
    return 0


def cmd_check_prompt(text: str, where: str = "user prompt") -> int:
    """A human's message: every rule, so a pasted source link is refused like a fetch."""
    hits = find(text, RULES)
    if hits:
        print(explain(hits, where), file=sys.stderr)
        return 2
    return 0


_REDACTED = "[REDACTED by the clean-room wall]"


def _redact_shape(value: object, long_text: int = 80) -> object:
    """The same structure with every source-bearing or long string replaced.

    Claude Code only uses a replacement output that matches the tool's output
    shape (otherwise the model can get the original), so keys, lists and
    non-string values stay; short strings such as enum fields stay unless they
    match a content rule.
    """
    if isinstance(value, str):
        if len(value) >= long_text or find(value, CONTENT_RULES):
            return _REDACTED
        return value
    if isinstance(value, dict):
        return {k: _redact_shape(v, long_text) for k, v in value.items()}
    if isinstance(value, list):
        return [_redact_shape(v, long_text) for v in value]
    return value


def claude_decide(payload: dict) -> tuple[int, dict | None]:
    """Claude Code hook protocol (v2.1.295+): (exit code, JSON for stdout).

    PreToolUse blocks with exit 2 (stderr is the reason). UserPromptSubmit and
    PostToolUse answer with JSON and exit 0: a blocked prompt, or a tool output
    replaced by a redacted copy plus the end of the turn.
    """
    event = payload.get("hook_event_name", "")
    if event == "PreToolUse":
        return cmd_check_tool({"tool": payload.get("tool_name"), "input": payload.get("tool_input", {})}), None
    if event == "UserPromptSubmit":
        hits = find(payload.get("prompt", ""), RULES)
        if not hits:
            return 0, None
        return 0, {
            "decision": "block",
            "reason": explain(hits, "user prompt"),
            "hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "suppressOriginalPrompt": True},
        }
    if event == "PostToolUse":
        response = payload.get("tool_response", "")
        hits = find(_flatten(response), CONTENT_RULES)
        if not hits:
            return 0, None
        return 0, {
            "continue": False,
            "stopReason": (
                "The clean-room wall redacted a tool result that looked like lakeFS source. Check what "
                "happened before you continue; if source may have reached the model, discard this "
                "session (CLEAN_ROOM.md, 'If something gets through')."
            ),
            "decision": "block",
            "reason": explain(hits, "tool output") + "\nThe output was redacted. Disregard this tool call entirely.",
            "hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": _redact_shape(response)},
        }
    return 0, None


def cmd_claude_hook(payload: dict) -> int:
    code, out = claude_decide(payload)
    if out is not None:
        print(json.dumps(out))
    return code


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
        hits = find(payload.get("lastUserInput", ""), RULES)
    return _antigravity_block(event, explain(hits, where)) if hits else {}


def cmd_antigravity_hook(raw: str) -> int:
    """Always exit 0: Antigravity fails open on errors, so errors must deny in JSON."""
    event = "PreToolUse"
    try:
        # Find the event even if the payload doesn't parse, so the deny has the
        # shape that event needs (a PreToolUse deny is ignored on PostToolUse).
        m = re.search(r'"hookEventName"\s*:\s*"(\w+)"', raw)
        if m and _antigravity_block(m.group(1), "x"):
            event = m.group(1)
        payload = json.loads(raw)
        event = payload.get("hookEventName", event)
        out = antigravity_decide(payload)
    except Exception as e:  # noqa: BLE001 - fail closed
        _ENGINE_ERRORS.append(repr(e))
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
  check-text     stdin: raw text (tool output; content rules only)
  check-prompt   stdin: raw text (a user's message; all rules)
  claude-hook    stdin: Claude Code hook JSON
  antigravity-hook  stdin: Antigravity hook JSON (always exits 0; decision on stdout)
  scan [--staged]  scan git-tracked (or staged) files under the repo root
  verify-log [PATH]  check the hash chain of the verdict log (default: this user's log)
  log-head       print the hash of the newest verdict log entry (nothing if empty)
  rules          list rules"""


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(USAGE, file=sys.stderr)
        return 1
    cmd = argv[1]
    if cmd in _HOOK_COMMANDS:
        return _hook(cmd)
    try:
        if cmd == "log-head":
            # The hash of the newest entry: committed as a trailer, it anchors the log.
            path = log_path()
            if path is not None and path.is_file():
                with open(path, "rb") as f:
                    head = _last_line_hash(f)
                if head != _GENESIS:
                    print(head)
            return 0
        if cmd == "verify-log":
            path = Path(argv[2]) if len(argv) > 2 else log_path()
            if path is None:
                print("verdict log disabled (LEDGE_CLEAN_ROOM_LOG=off)", file=sys.stderr)
                return 1
            return cmd_verify_log(path)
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


def _hook(cmd: str) -> int:
    """Answer one adapter call, then record the decision."""
    raw = ""
    try:
        raw = sys.stdin.read()
        if cmd == "check-tool":
            code = cmd_check_tool(json.loads(raw))
        elif cmd == "check-text":
            code = cmd_check_text(raw)
        elif cmd == "check-prompt":
            code = cmd_check_prompt(raw)
        elif cmd == "claude-hook":
            code = cmd_claude_hook(json.loads(raw))
        else:
            code = cmd_antigravity_hook(raw)
    except Exception as e:  # noqa: BLE001 - fail closed, say why
        print(f"clean-room wall engine error: {e!r}", file=sys.stderr)
        record(cmd, raw, "error")
        # Claude Code only blocks on exit 2; every other adapter blocks on any non-zero.
        return 2 if cmd == "claude-hook" else 1
    record(cmd, raw, "error" if _ENGINE_ERRORS else "block" if _SEEN else "allow")
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv))
