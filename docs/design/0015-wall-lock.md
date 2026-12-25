# The wall lock: agents can't change the clean-room wall without a signed override

- **Status:** Implemented (#242); every commit path (cherry-pick, rebase, merge, am) in #247; the protected-path heuristic in #319
- **Date:** 2026-12-22
- **Crates:** none (`tools/clean-room/lock.py`, harness adapters, `.githooks/pre-commit`)

## Problem

The clean-room wall ([CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md), ADR 0002) runs from files in this repository: the engine, the workflow guardrails, the harness adapters and the git hooks. An agent that edits one of them changes the wall that is checking it. The edit takes effect locally at once, long before CODEOWNERS review sees it. Gian decided (2026-12-22, #236) that only he can unlock these files for agents, and that the unlock uses the same proof as countersign: a signature from his passphrase-protected SSH key, which an agent can't produce.

## Design

**Protected paths** (rule `clean-room-wall-lock`): `tools/clean-room/`, `tools/guardrails/`, `.pi/`, `.claude/`, `.agents/`, `.githooks/`, `CLEAN_ROOM.md`, `.github/CODEOWNERS`. Two more rules are **never** overridable:
- `countersign-state`: writes to `~/.config/countersign/` (the trust anchor) and `~/.local/state/countersign/` (overrides, audit log);
- `human-only-command`: agents running `lock.py unlock`.

**Engine.** `tools/clean-room/lock.py` is a separate engine, stdlib only, next to the wall rather than inside `tools/guardrails/workflow.py`. It speaks countersign's extra-engine protocol (`check-tool`: `{"tool", "input"}` on stdin; exit 0 allows, non-zero blocks), so countersign's guard can dispatch to it later through `[guard] extra_engines`. Until then, thin modes serve today's adapters:
- `claude-hook`: exit 2 blocks; exits 2 on its own errors too;
- `antigravity-hook`: always exits 0 with a JSON deny, also on errors;
- the pi extension calls `check-tool`.

**Layer 1: tool calls** (a seatbelt).
- **File tools:** a tool whose name says it changes files (`write`, `edit`, `replace`, `create`, `delete`, `move`, `rename`, `patch`, `notebook`, …) is blocked if an argument named like a path (`path`, `file_path`, `TargetFile`, …) resolves to a protected path. Relative paths are resolved from the call's working directory, through symlinks.
- **Shell commands** are split into simple commands with `shlex`. A command is blocked when it:
  - redirects into a protected path;
  - has `mv`/`rm`/`tee`/`touch`/`chmod`/`ln`/`truncate`/`mkdir`/`patch` with a protected argument;
  - has `cp`/`install`/`rsync`/`scp` whose *last* argument is protected;
  - runs `dd of=`, `sed -i`, `perl -i` or `git checkout`/`restore`/`rm`/`mv` on a protected path;
  - runs an interpreter (`python`, `node`, `sh`, …) whose text writes files (`open(…, 'w')`, `write_text`, `writeFile`, …) and names a protected path *where the script could write to it* (#253):
    - as a whole string literal, including a fragment the script builds a path from (`'clean-room'`, `'CODEOWNERS'`, `f'{root}/.pi/x'`);
    - or as an argument the interpreter passes to the script (`python3 x.py tools/clean-room/wall.py`).

    A protected path inside a longer string (prose the script writes into some other file), or as the script an interpreter runs (`python3 tools/clean-room/wall.py scan`, next to an unrelated write), doesn't count. Before #253, any mention anywhere in the text counted. That blocked those two cases, yet let path fragments through (`Path('tools').joinpath('clean-room', 'wall.py')`), which now count. A script that reads a protected file by its literal path while writing another file is still blocked: a whole literal can't be told apart from a write target.
- **Still allowed:** reading, running and copying *out of* the wall (`python3 tools/clean-room/wall.py scan`, `cp tools/clean-room/wall.py /tmp/x`).
- **Not caught:** indirection such as `cd` followed by a relative path, variables, `eval` or base64. That is what layer 2 is for.

**Layer 2: commits.** `lock.py check-staged` runs from three git hooks, because `cherry-pick`, `rebase`, `merge` and `am` skip `pre-commit` (#244):
- `pre-commit` covers plain commits;
- `prepare-commit-msg` covers `cherry-pick`, `rebase` and `merge`, and plain commits again;
- `pre-applypatch` covers `am`.

Each can abort with the change already in the index. `check-staged` checks the repository being committed to. If the commit is an agent's and its staged changes touch a protected path, it needs an active override. A commit counts as an agent's if the committer identity contains `[bot]` (as `git agent commit` sets it) or the environment has an agent session ID. Every file change ends in a commit before it can reach GitHub, and agents may not use `--no-verify` (workflow guardrail `no-hook-bypass`). So no agent change to the wall gets published without an override. CODEOWNERS review remains the final control.

**Not at push time.** `git agent-push` publishes through GitHub's API and runs no repository hooks, so a push-time check belongs in countersign (an extra-engine hook in `git agent-push`) once it takes over the lock.

**Overrides,** following countersign design 0005 and ADR 0005, so that countersign can take them over unchanged:

1. **The human runs** `python3 tools/clean-room/lock.py unlock --for 30m --reason "…"` in their own terminal (default 60 min, at most 8 h; repository-scoped, or `--all-repos` for `*`).
2. **Terminal check:** `/dev/tty` must open; agent tool shells have no controlling terminal.
3. **Key checks:** the signing key comes from `--key`, or from git's `user.signingkey` with `.pub` removed. It must refuse an empty passphrase (`ssh-keygen -y -P ""` fails). Its public key must appear in the trust anchor `~/.config/countersign/credentials/human/allowed_signers`, which gives the principal.
4. **The payload** is canonical JSON (sorted keys, no spaces) of `{rule, repo, not_before, not_after, reason, nonce, created_by}`. It uses RFC 3339 UTC times and a 32-byte hex nonce. The payload and its digest are shown on the terminal.
5. **Signing:** `ssh-keygen -Y sign -n countersign-override -f <key>`, with `SSH_AUTH_SOCK`, `SSH_ASKPASS` and `DISPLAY` removed and `SSH_ASKPASS_REQUIRE=never`. The loaded ssh-agent is bypassed, so ssh-keygen asks for the passphrase on the terminal.
6. **Verification:** within 120 s, `ssh-keygen -Y verify` over the exact signed bytes. The principal comes from `ssh-keygen -Y find-principals` and must equal `created_by`.
7. **Storage:** `{payload_bytes, signature}` is written to `~/.local/state/countersign/overrides/<id>.json` (mode 0600; `<id>` is the first 16 hex characters of the payload's SHA-256), and `override.created` is appended to `~/.local/state/countersign/audit.log`.

**When a protected path is hit,** the lock looks for an override that:
- verifies against the trust anchor;
- names `clean-room-wall-lock`;
- names this repository (compared case-insensitively) or `*`;
- has `not_before ≤ now < not_after`, with the window at most 8 h.

If one exists, the call or commit goes ahead and `override.used` is audited. `lock.py status` shows the state. `lock.py revoke <id>` deletes an override; anyone may run it, because deleting only makes the lock stricter. Verification only runs on a hit: two `ssh-keygen` calls, a few milliseconds.

**Trust anchor bootstrap.** The anchor is written by hand, once, by the human (countersign's `identity add human` will do this later): one line `<email> namespaces="countersign-presence,countersign-override" <public key>`. The lock blocks agents from writing it.

**Failure modes.**

| Failure | Behavior |
| --- | --- |
| Engine crashes or `python3` is missing | Claude Code: blocked (`onFailure: "block"`, `\|\| exit 2`); Antigravity: `\|\| echo` deny; pi: blocked; pre-commit: commit refused |
| No trust anchor, unreadable override, bad signature, expired window | The override is ignored; the lock stays strict |
| No terminal (agent shell, CI) | `unlock` refuses; nothing is written |
| Key without a passphrase, or not in the anchor | `unlock` refuses |
| Clock skew | It can only shorten an override; creation requires a signature less than 120 s old |
| A checkout without `lock.py` (any commit before #242) | Every agent tool call fails closed. Decided on #245 (Gian, 2026-12-22): keep that, and do such work in a separate `git worktree` so the main checkout always has the lock |
| countersign installed later | It reads the same anchor, overrides and audit log. Its R11 also protects `.agents/`, `.claude/`, `.pi/` and `.githooks/` with no override possible, so those then become hand-edit only |

## Alternatives considered

- **Typing back a random code at `/dev/tty`** (the first proposal). Rejected: allocating a pseudo-terminal is easy, and it proves nothing about *who* is typing. countersign ADR 0005 rejects a terminal check alone for the same reason.
- **The lock inside `tools/guardrails/workflow.py`.** Rejected: it mixes a ledge-rs-specific rule into the general workflow engine, and it wouldn't plug into countersign as an extra engine.
- **An environment variable or file as a switch.** Rejected: an agent can set either.
- **No tool-call layer, commits only.** Rejected: an edited hook takes effect locally before any commit. The seatbelt catches the plain cases at once.

## Sources

No lakeFS material is involved. Inputs:

| Source | Accessed | What it informed |
| --- | --- | --- |
| countersign design 0005 and ADR 0005 (Gian's repository, local checkout) | 2026-12-22 | Presence proof, override payload, namespaces, file layout, 120 s freshness, 8 h limit, revocation |
| countersign design 0003 and 0004 (`[guard] extra_engines`, R11) | 2026-12-22 | Extra-engine protocol; which paths countersign protects without overrides |
| `ssh-keygen(1)`, `-Y sign`, `-Y verify`, `-Y find-principals` and the `allowed_signers` format | 2026-12-22 | Signing and verification commands |
| [Claude Code hooks](https://code.claude.com/docs/en/hooks), [Antigravity hooks](https://antigravity.google/docs/hooks) | 2026-12-22 | Adapter exit codes and fail-closed behavior (#234) |

- [x] I did not consult lakeFS source code (any version) for this design.
