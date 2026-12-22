# 0002: Clean-room wall enforced by tooling

- **Status:** Accepted
- **Date:** 2026-12-17

## Context

Most ledge-rs code is written by AI agents. The lakeFS README warns that Treeverse considers giving lakeFS source to an AI agent a license violation. An agent's context cannot be cleaned after the fact, and a policy that relies only on agents remembering a rule is weak.

## Decision

Adopt the rules in [CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md) and **enforce them mechanically**:

- A single rule engine, `tools/clean-room/wall.py`, written in Python with only the standard library and covered by unit tests. Access rules block routes to lakeFS source; content rules detect lakeFS source text.
- Thin adapters call the engine, so there is exactly one rule set:
  - a pi extension that blocks tool calls, redacts results and refuses pasted input;
  - Claude Code hooks;
  - Antigravity hooks (added 2026-12-17, for Mack's harness);
  - git hooks;
  - a CI job.
- Every adapter **fails closed**.
- `AGENTS.md`, which pi loads and Claude Code imports through `CLAUDE.md`, tells agents the rules and how to react to a block.
- Every pull request includes a clean-room attestation, and every design note cites its public sources.

## Alternatives considered

- **Policy text only.** Cheap, but it depends on every agent and human remembering it every time.
- **Network-level blocking** (proxy or DNS). Strong for URLs, but it does not catch local caches or pasted text, does not run in CI, and is hard to share between contributors.
- **Separate rule copies per harness.** These drift apart. One engine with thin adapters avoids that.

## Consequences

- A small runtime cost per tool call (one Python process, tens of milliseconds).
- False positives are possible, and they block. That is the right failure direction. Fix them by adding a test case and narrowing the rule.
- Antigravity treats failing hooks as "allow", so its adapter returns explicit deny decisions instead of relying on exit codes (see CLEAN_ROOM.md).
- The wall only recognises known routes. Known limits are listed in CLEAN_ROOM.md.

## Amendment (2026-12-22, gfvioli; #237): no lakeFS releases, and a wider wall

**Context.** A first external review of the policy and of `wall.py` (#69; kept private) found access-rule bypasses: registry-prefixed and Enterprise container images, GitHub `.diff`/`.patch` URLs, GraphQL, API media types, forks and sibling repositories, wrappers that install the Treeverse client SDK, generated reference docs, and percent-encoded or line-split commands. It also found false positives on plain citations of the upstream repository.

**Decision.**
- **No lakeFS release is used, of any version** (Gian, 2026-12-22). Rule 6 of CLEAN_ROOM.md no longer allows black-box runs of the Apache-2.0 releases before 1.87.0. Behavior comes from the public prose documentation only. The wall blocks every lakeFS container image, release download and Helm chart, with no version allowlist.
- Third-party integrations stay outside the wall only if they don't install a Treeverse client package. `lakefs-spec` does, so it is forbidden.
- The engine checks each input as written and in a normalized form (percent-decoded, line continuations joined, quotes inside words removed).
- Test fixtures that would trip the wall use placeholders, so agents can maintain the tests through the wall.

**Consequences.** API compatibility (#54) can't be checked against a running lakeFS; it is built from the prose docs and checked with third-party clients. The rest of the review's engineering findings are tracked in #233 (content and prompt checks), #234 (fail-closed adapters), #235 (verdict log) and #236 (human-only unlock).

## Amendment (2026-12-22, gfvioli; #242): the wall is locked against agents

**Context.** The wall runs from files in this repository, so an agent that edits them changes the wall that is checking it. The edit takes effect locally before any review (#236).

**Decision.**
- **What's locked:** the wall's engines, adapters, git hooks, policy file and CODEOWNERS are locked against agent writes, in tool calls and in agent commits.
- **Who can unlock:** only Gian, with a time-limited override signed by his passphrase-protected SSH key (`ssh-keygen -Y sign -n countersign-override`, with ssh-agent bypassed).
- **Compatibility:** the lock is a separate engine (`tools/clean-room/lock.py`) and uses countersign's override scheme and file layout (countersign design 0005), so countersign can dispatch to it and take over the overrides later ([design 0015](../design/0015-wall-lock.md)).

**Consequences.** Every agent change to the wall needs Gian at his terminal. Countersign's config and state, and the unlock command itself, can never be overridden.
