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
