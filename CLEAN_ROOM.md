# The clean-room wall

ledge-rs reimplements the *ideas* of lakeFS (branches, commits, diff and merge over object storage) without using any of its *code*. This document is the policy. [`tools/clean-room/wall.py`](tools/clean-room/wall.py) is the enforcement. If the two disagree, fix whichever one is wrong in the same pull request.

> This is an engineering policy, not legal advice. It should be reviewed by a lawyer before the project's first public release.

## Why a wall

- From release 1.87.0, lakeFS (server and clients) is under the Business Source License 1.1. Releases before 1.87.0 remain Apache-2.0. See the [license change pull request](https://github.com/treeverse/lakeFS/pull/10536) and the [LICENSE](https://github.com/treeverse/lakeFS/blob/master/LICENSE).
- The [lakeFS README](https://github.com/treeverse/lakeFS/blob/master/README.md) says Treeverse considers sharing lakeFS source with an AI agent a license violation and reserves the right to take legal action.
- ledge-rs is written mostly by AI agents. An agent cannot "unsee" what is put in its context, so the only safe rule is that **no lakeFS source ever enters an agent's context**, from any version, under any license.

Note that older lakeFS releases are Apache-2.0, so copying from them would probably be legal. We still forbid it, and we don't run them either. The point of ledge-rs is new engineering work that can be shown to be independent.

## The rules

1. **Allowed sources.** Use only these:
   - the public prose documentation at `docs.lakefs.io` and `lakefs.io`;
   - the lakeFS `README` and `LICENSE` files;
   - discussion pages on GitHub (issues, release notes, pull request conversations), but never diffs.
2. **Forbidden: source in any form.** This covers lakeFS source code of any version, and anything derived from it:
   - git clones;
   - GitHub tree, blob, blame, commit and diff views;
   - source archives;
   - Go module downloads and caches, and `pkg.go.dev`;
   - the source of published client packages (Python SDK, Java/Hadoop clients, npm packages), and installing them or any package that installs them;
   - code search engines and mirrors;
   - AI-generated summaries of the repository (for example DeepWiki);
   - OpenAPI spec files (the "swagger" YAML/JSON files) of any version, from any host, and the pages generated from them: the docs site's API reference page and the generated SDK docs. API compatibility comes from the prose docs only.
3. **Never paste lakeFS source into any AI tool.** This includes the tools used to build ledge-rs, any other AI tool, and AI tools used outside the project.
4. **Cite your sources.** Every design note in [`docs/design/`](docs/design/) lists the public pages its behavior came from. This is how we can show independent creation later.
5. **Use the name for description only.** Call ledge-rs "lakeFS-compatible" when describing it. Never use the lakeFS name or logo as ledge-rs branding, and never in a crate, package, binary, image or domain name. The README and the docs home page say that ledge-rs is independent and not affiliated with or endorsed by Treeverse.
6. **No lakeFS releases, of any version.** Nobody working on ledge-rs runs, downloads, pulls or installs a lakeFS release: no binaries, archives, container images, Helm charts or packages, and that includes the Apache-2.0 releases before 1.87.0. Release *notes* are discussion pages and stay allowed (rule 1). (Decided 2026-12-17 to allow black-box runs of releases before 1.87.0; tightened by Gian on 2026-12-22 to none at all, #231.)

Third-party code that integrates with lakeFS but is **not** Treeverse code is outside the wall, as long as it doesn't install or bundle a Treeverse client package. delta-rs's `deltalake-lakefs` crate is an example (its dependencies include no Treeverse package; checked 2026-12-22 for 1.0.0). Read its own documentation and license as usual. `lakefs-spec` is **not** outside the wall: it installs the Treeverse Python SDK, so it is forbidden like the SDK itself.

## Enforcement: one engine, five adapters

The engine has two kinds of rules:

- **Access rules** match actions that would *reach* lakeFS source: URLs, `git`/`gh`/`go`/`pip` commands, and file paths into module or package caches.
- **Content rules** match text that *is* lakeFS source: the lakeFS Go module path in imports or `go.mod`, the package clause of its versioning engine, Treeverse copyright headers, the header of its Business Source License, and its OpenAPI document or SDK code generated from it.

Tool output is checked against the content rules only, since a page may mention a link without fetching it. A message from a human is checked against **every** rule, so a pasted link to the source is refused just like a fetch.

`python3 tools/clean-room/wall.py rules` lists the current rules.

| Adapter | When | Effect |
| --- | --- | --- |
| **pi** `.pi/extensions/clean-room-wall.ts` | every tool call | blocked if it matches any rule |
| | every tool result | replaced with a redaction notice if it contains source |
| | every user message | not sent if it contains source or a link to it |
| **Claude Code** `.claude/settings.json` | `PreToolUse` | blocked |
| | `UserPromptSubmit` | prompt discarded if it contains source or a link to it |
| | `PostToolUse` | output replaced with a redacted copy of the same shape (`updatedToolOutput`), and the turn ends so a human can check what happened |
| **Antigravity** `.agents/hooks.json` | `PreToolUse` | `{"decision": "deny"}` |
| | `PostToolUse` | output replaced with a redaction notice (`overwriteResult`) |
| | `PreInvocation` | the turn is terminated if the last user message contains source or a link to it |
| **git** `.githooks/pre-commit` | each commit | staged files that link to or contain source are refused |
| **CI** `clean-room` job | each push and pull request | the whole tree is scanned, and the engine's own tests run |

All adapters **fail closed**. If the engine is missing, crashes or times out, the action is blocked. Two harnesses let a failing hook through by default, so their adapters compensate:

- **Claude Code** only blocks on exit code 2 and treats any other failure as non-blocking. Every hook sets `"onFailure": "block"` (Claude Code **v2.1.295+**), so a crash, a missing `python3` or a timeout (30 s) blocks. As a backstop on older versions, each command ends in `|| exit 2`, and the engine exits 2 on its own errors. `PostToolUse` can't undo a tool that already ran, so a failure there only warns the model.
- **Antigravity** ignores hooks that fail (non-zero exit, timeout, invalid JSON) and lets the action through. Its adapter always exits 0 and returns an explicit deny or redact decision, even on internal errors, in the shape of the event it was called for, even when the payload is malformed. Each hook command ends in `|| echo '<deny JSON>'`, which covers the case where `python3` itself cannot start. CI checks the shape of `.agents/hooks.json`, because Antigravity silently drops a file it can't read.

The one remaining gap is an Antigravity hook *timeout* (30 s), which it still treats as "allow". The engine normally answers in about 30 ms.

### Setting up your harness

Each harness only loads project hooks after you trust the workspace. Check that the wall is active before you start work:

| Harness | Enable | Check |
| --- | --- | --- |
| pi | Trust the project when asked, then `/reload` | The footer shows `🧱 clean-room wall` |
| Claude Code **v2.1.295+** | Accept the project's hooks when asked | `/hooks` lists `wall.py claude-hook` |
| Antigravity (App, IDE or CLI) | Trust every folder in the workspace (hooks are blocked in Restricted Mode) | CLI: `/hooks`. App/IDE: … › Customizations › Hooks lists `ledge-rs-clean-room-wall` |

Antigravity needs **App v2.38.0+ or CLI v1.5.22+**. Older versions do not send tool output to `PostToolUse`, so output redaction silently does nothing. All three harnesses load `AGENTS.md` (Claude Code through `CLAUDE.md`).

### Evidence

If ledge-rs is ever challenged, we need to show that the wall was active when each change was written. Agent session transcripts are kept privately by the maintainer. The wall adds three things that tie them to the code:

- **A verdict log.** Every decision of the engine in an agent harness (each tool call, tool result and prompt) is appended to a log outside the repository: `~/.local/state/ledge-rs/clean-room/verdicts.jsonl` (or under `$XDG_STATE_HOME`; `LEDGE_CLEAN_ROOM_LOG` overrides the path). An entry holds the time, adapter, event, session ID, tool, the SHA-256 of what was checked (never the text itself), the verdict, the matching rule IDs, and the git blob hash of `wall.py`. Each entry carries the hash of the one before it, so `python3 tools/clean-room/wall.py verify-log` detects any rewritten or deleted entry. Writing the log never changes a verdict. The log stays private, like the transcripts.
- **A canary.** At the start of every agent session, the agent runs `echo wall-canary:HHMM` with the current time in place of `HHMM`. A dedicated rule blocks it. The logged block shows that the harness hooks were live in that session. If the call is *not* blocked, the wall is off: stop and fix the harness first.
- **Commit trailers.** In an agent session, `.githooks/prepare-commit-msg` adds `Agent-Session-ID:` (from `PI_SESSION_ID` or `CLAUDE_CODE_SESSION_ID`; set `LEDGE_AGENT_SESSION_ID` by hand for Antigravity) and `Clean-Room-Log-Head:`, the hash of the newest log entry. The pushed commit then fixes the state of the log at that moment, so even the newest entries can't be rewritten unnoticed later.

### Known limits

The wall is a seatbelt, not a vault:

- It recognises known routes to the source. It undoes cheap disguises before matching (percent-encoding, quotes inside a word, shell line continuations), but not real indirection such as variables, scripts or base64. It cannot recognise source text that has been retyped, renamed or translated into another language.
- It matches lakeFS names, so it can block our own work by mistake. Test fixtures in `tools/clean-room/test_wall.py` therefore use placeholders (`{T}/{L}`), and the wall's own rules avoid spelling a blocked string literally.
- Agents without an adapter are not covered. That includes other harnesses, web chat UIs, and agents run outside this repository.
- Antigravity hook timeouts fail open (see above).
- Claude Code before v2.1.295 ignores `onFailure`, so a hook *timeout* there lets the action through; a crash still blocks through `|| exit 2`.
- Humans can bypass the git hook with `--no-verify`. CI still catches this.

So the rules above bind every contributor, human or AI, whether or not a tool is watching. If you find a gap, add a rule and a test case to `tools/clean-room/test_wall.py` in the same pull request.

## Changing the wall

The wall's own files are **locked** against agents: `tools/clean-room/`, `tools/guardrails/`, `.pi/`, `.claude/`, `.agents/`, `.githooks/`, this file and `.github/CODEOWNERS`. A separate engine, `tools/clean-room/lock.py`, enforces this in two layers ([design 0015](docs/design/0015-wall-lock.md)):
- **Tool calls:** every harness blocks agent writes to those paths. This is a seatbelt: shell indirection can get past it.
- **Commits:** the git hooks refuse an agent commit that changes them. `pre-commit` covers plain commits, `prepare-commit-msg` covers `cherry-pick`, `rebase` and `merge`, and `pre-applypatch` covers `am`.

Humans edit these files as usual.

To let an agent work on the wall, **Gian unlocks it for a limited time** at his own terminal:

```sh
python3 tools/clean-room/lock.py unlock --for 30m --reason "#236: wire the lock into the adapters"
python3 tools/clean-room/lock.py status     # anyone: locked or unlocked, until when
python3 tools/clean-room/lock.py revoke <id> # anyone: lock again early
```

`unlock` signs an override with his passphrase-protected SSH signing key. It uses `ssh-keygen -Y sign -n countersign-override`, with ssh-agent bypassed, so the passphrase must be typed at the terminal. An override is limited to this repository (unless `--all-repos` is given) and lasts at most 8 h. Agents have no terminal and no passphrase, so they can't create one. The lock also blocks them from running `unlock` and from writing the trust anchor, the overrides and the audit log. The scheme and file layout are countersign's (design 0005), so countersign can take over when it is ready:

| File | Content |
| --- | --- |
| `~/.config/countersign/credentials/human/allowed_signers` | The trust anchor. Written by hand, once: `<email> namespaces="countersign-presence,countersign-override" <contents of your signing key's .pub file>` |
| `~/.local/state/countersign/overrides/<id>.json` | The signed overrides |
| `~/.local/state/countersign/audit.log` | Overrides created, used and revoked |

## For contributors

Every pull request includes this attestation (it is in the pull request template):

> I have not read lakeFS source code (any version) or used a lakeFS release while working on this change, no lakeFS source was given to any AI tool used for it, and the clean-room wall was active in every agent harness I used.

Contributors who *have* read lakeFS source in the past can still contribute. They disclose it in the pull request, and do not work on the areas they read.

## If something gets through

1. **Stop.** Do not commit, push or keep working in that session.
2. **Report it privately.** Use GitHub's [private vulnerability reporting](https://github.com/guarapiche-labs/ledge-rs/security/advisories/new) (the repository's *Security* tab → *Report a vulnerability*), which reaches the maintainer directly. Say what was exposed, to which tool or person, and which files may be affected. Do not quote the source, and do not open a public issue, discussion or pull request about it.
3. **Quarantine.** Revert or close any affected changes. Discard the agent session; do not resume it.
4. **Rewrite.** A contributor or agent session that was *not* exposed reimplements the affected area from the design note.
5. **Harden.** Add a rule and test case so the same route is blocked next time. The pull request describes the route, not the incident.
