# A recovery window for deleted branches and tags

- **Status:** Implemented (#279). See [As built](#as-built) for the details that differ from the text
- **Date:** 2026-12-25
- **Crates:** `ledge-rs-core` (`delete_branch`, `reset_hard`, GC, a listing); `ledge-rs-server` (routes, the setting); `ledge-rs-client`, `ledge-rs-cli`, `ledge-rs-py` (the listing and restore); `deploy/helm/ledge` (the setting)
- **Issue:** [#279](https://github.com/guarapiche-labs/ledge-rs/issues/279); follows [design 0016](0016-collected-commits.md), decision 1

## Problem

Design 0016 keeps a deleted branch recoverable by commit ID **until GC deletes any of its data**. GC's grace period (24 h by default) protects recent **uploads**, not recently **deleted branches**. A branch deleted a minute ago whose data is a week old can be retired by the next GC run. Then a mistaken `ledge branch -d`, or a `reset --hard` to the wrong commit, is unrecoverable within minutes.

**Wanted (Gian, #279; window from #264 Q2, 2026-12-24):** a deleted branch, and the head that `reset --hard` moves away from, **stays recoverable for at least 7 days** (configurable), whatever the age of its data. After the window, design 0016's rule applies: recoverable until GC deletes any of its data.

Target: v0.2. Not breaking.

## Design

### Tombstones

`delete_branch`, `delete_tag` and `reset_hard` leave a **tombstone**, one small JSON object per event:

```
_ledge/gc/retained/<ulid>.json
{ "v": 1, "kind": "delete" | "reset-hard" | "delete-tag",
  "branch": "<name>" | "tag": "<name>", "commit": "<id>",
  "time_ms": …, "expires_ms": …, "committer": "…", "author": "…" }
```

- **Placement:** under `_ledge/gc/`, the operational prefix ADR 0010 lets minor releases change without a format bump. Commits, nodes and refs are unchanged.
- **The ULID** sorts tombstones by time and makes every key unique, so writes never contend and need no compare-and-swap. Deleting `run-7` twice (it was recreated between the two deletes) leaves two tombstones.
- **`expires_ms`** is set when the tombstone is written: `time_ms` plus the repository's window. Changing the window later doesn't shorten or extend existing tombstones. A purge (below) is the way to end one early.
- **Who:** the handle's committer and author, as in commits. The audit log (design 0012) still records the principal.

### Writing: tombstone first, then the ref

**Rule (W1 → W2):** the tombstone's PUT (W1) must have **completed** before the ref is touched (W2). The two are never issued together.

- **`delete_branch`:** read the branch, **put the tombstone**, then delete the ref. If the delete fails, the tombstone keeps an existing commit live for the window, which is harmless. If the tombstone put fails, nothing was deleted, and the call fails.
- **`reset_hard`:** put the tombstone for the head it moves away from, then compare-and-swap the branch. If the CAS loses, the tombstone is again harmless: it retains a commit that's still reachable. The retry writes a new tombstone only if the head it now moves away from differs.
- **`delete_tag`:** the same, with `kind: "delete-tag"` and the tag's name in `tag` instead of `branch`. Deleting a release's tag can make its commit unreachable too.
- **Cost:** one PUT per delete or hard reset.

### GC: unexpired tombstones are roots

GC already reads a stable snapshot of the refs and marks from it (design 0001; design 0016 steps 2 and 5). The snapshot now also lists `_ledge/gc/retained/` and adds every **unexpired** tombstone's commit as a root. Those commits and their history are then reachable for GC: their data stays live, and they are never condemned or retired.

**Ordering matters.** The writer puts the tombstone (W1) before deleting the ref (W2). GC therefore reads the refs (G1) **before** listing the tombstones (G2):
- if G1 comes before W2, GC sees the ref;
- if G1 comes after W2, then W1 < W2 < G1 < G2, so GC sees the tombstone.

Either way the commit is marked. Reading in the other order leaves a hole (G2 < W1 < W2 < G1, which sees neither).

**Rule (G1 → G2):** the tombstone LIST (G2) starts only after **every** ref has been read (G1: the listing and each ref's GET). **G1 and G2 are never run in parallel** (no `join!`, `try_join!` or shared `buffer_unordered`), however tempting the saved round trip: running them together allows G2 < G1, which is the hole. The same rule holds for every re-read of the snapshot, including design 0016's step 5. Both reads live in one function, `gc_snapshot`, whose comment states the rule, so no caller can reorder them.

The two rules depend on each other: W1 → W2 without G1 → G2, or the reverse, is not safe.

**Expired tombstones** are deleted by GC at the end of a run (not in a dry run). Their commits fall back to design 0016's rule. A tombstone whose commit is already retired is also deleted, though only an older GC could have retired it (see "Mixed versions").

**Cost:** one LIST of `_ledge/gc/retained/` per snapshot read, plus marking the retained commits' history, which GC already does for branches. Tombstones exist for one window only, so the listing is bounded by the number of deletes in a week.

### Listing, restoring and purging

| Operation | Core / `Repo` | HTTP | CLI | Python | Role |
| --- | --- | --- | --- | --- | --- |
| List | `deleted_branches() -> Vec<Tombstone>`, newest first | `GET /api/v1/repos/{repo}/deleted-branches` | `ledge branch --deleted` | `repo.deleted_branches()` | reader |
| Restore | `create_branch(name, &commit)` (exists) | as today | `ledge branch <name> <commit>`, or `ledge branch --restore <name>` (its newest tombstone) | as today | writer |
| Purge | `purge_deleted(id)` | `DELETE /api/v1/repos/{repo}/deleted-branches/{id}` | `ledge branch --purge <id>` | `repo.purge_deleted(id)` | maintainer |

- **Restore needs no new protocol.** `create_branch` from a commit ID already runs design 0016's check, write and re-check, so a restore that races with GC is either safe or refused with `commit-collected`. While the window lasts, GC can't retire the commit at all.
- **Purge** deletes one tombstone early. It exists for a secret written by mistake: delete the branch, purge its tombstone, run GC. It is audited (design 0012: `op: "purge"`, the tombstone's branch and commit).
- **`Repo` trait:** both methods get default implementations (an empty list; `Invalid` for purge), so third-party implementations keep compiling. Both backends override them, and `conformance.rs` gets a case (AGENTS.md 8).

### The window

- **Repository setting:** `recovery_window_days` in `_ledge/repo.json`, an optional field (ADR 0010: additive with `serde(default)`), **default 7, also for existing repositories** that don't have it yet; 0 turns tombstones off. It is changed like protected branches: a new `set_recovery_window(days)` beside `set_protected_branches`, for maintainers, through the same compare-and-swap on `repo.json`.
- **Server default** for new repositories: `--recovery-window-days` / `LEDGE_RECOVERY_WINDOW_DAYS`, chart value `gc.recoveryWindowDays` (in `values.yaml` and `values.schema.json`, `minimum: 0`).
- **GC has no override.** A run can't shorten the window; purge is the explicit path. This keeps "a deleted branch survives a week" true even under a misconfigured CronJob.

### `fsck`

A tombstone that doesn't parse, or whose commit doesn't exist, is reported (`tombstone-corrupt`). It never blocks GC: GC skips an unparsable tombstone, but logs it and counts it in its report, so a corrupt tombstone can't silently stop retention.

### Mixed versions

A GC run by an older version ignores tombstones and may retire their commits and delete their data. That is today's behavior, and the same rule as design 0016: **run GC only from upgraded versions.** The chart's GC CronJob uses the release's own image, so a chart upgrade upgrades both. Older readers and writers ignore `_ledge/gc/retained/`.

### Tests

- **The guarantee:** delete a branch whose data is older than the grace period, run GC with zero grace, and it is still restorable and readable in full. After the window expires (a test clock), GC retires it as before.
- **`reset --hard`:** the head moved away from survives GC the same way.
- **Races, with controlled interleavings** (the pausing test store of #363): GC's ref read and tombstone listing on both sides of a delete's two writes. The commit is marked in every order.
- **The rules themselves:** a recording test store asserts that no tombstone LIST starts before the last ref GET of its snapshot has returned, and that no ref write starts before its tombstone's PUT has returned. This is what catches a later "optimization" with `join!`, which an interleaving test could miss.
- **`delete_tag`:** a commit only a deleted tag reached survives GC for the window.
- **Purge** ends retention: delete, purge, GC, then the data is gone and the commit is retired.
- **Listing:** newest first, with both kinds, and with expired tombstones gone after GC.
- **Conformance:** list and purge on both backends; RBAC rows for the new routes (`tests/access.rs`).

## As built

- **Changing the window needs `admin`,** not `maintainer` (Gian, 2026-12-26, #279): it is part of the existing `PUT /repos/{repo}/settings`, which needs `admin`. Both fields of that request are now optional, and both change in one compare-and-swap. The CLI sets it with `ledge branch --recovery-window DAYS`. At most 3650 days.
- **`delete_branch` reads the branch again after its tombstone.** If the branch moved meanwhile, its new head gets a tombstone too, before the ref is deleted. A commit that lands between that second read and the delete is still missed: object stores have no conditional delete that every backend supports.
- **An older ledge that rewrites `repo.json`** (changing protected branches) drops `recovery_window_days`, and the window is 7 again.
- **A damaged tombstone** is skipped by GC and reported by `fsck`. GC doesn't count it in its report: `GcReport` would need a new public field, and `fsck` has its own alert.
- **`expires_ms` is compared with the time at which the GC run started,** once per run, so every snapshot of a run agrees on which tombstones count.

## Alternatives considered

- **Raise GC's grace period instead.** It protects every unreferenced object, so it delays reclaiming space from every failed upload too, and it still doesn't count from the delete.
- **Keep deleted refs, renamed** (`_ledge/refs/deleted/<name>`). The refs namespace is part of the frozen format (ADR 0010), and every listing of branches would have to skip them. Tombstones under `_ledge/gc/` keep the format unchanged.
- **One manifest of all tombstones, updated by compare-and-swap.** That means contention on every delete, and a single object that grows. One object per event costs one LIST.
- **Expiry from the current setting rather than stored per tombstone.** Then lowering the setting would end recovery for branches deleted under the old promise.

## Decisions (Gian, 2026-12-25, #378)

1. **Existing repositories get the 7-day default** too. No setting means 7.
2. **Deleted tags are covered,** with the same tombstones.
3. **The UI** gets a read-only "Deleted branches" list later, once UI writes (#30) exist for restore.
4. **The ordering rules are strict:** W1 → W2 and G1 → G2, and G1 and G2 are never parallelized.

## Sources

No lakeFS material is involved. Inputs:

| Source | Accessed | What it informed |
| --- | --- | --- |
| Issue [#279](https://github.com/guarapiche-labs/ledge-rs/issues/279), Gian's decision on design 0016 and #264 Q2 | 2026-12-25 | The guarantee and the default window |
| Design 0016, design 0001 ("Garbage collection"), ADR 0010, `crates/ledge-rs-core/src/repo/gc.rs` | 2026-12-25 | GC's snapshot and ordering, the retirement protocol, what `_ledge/gc/` and `repo.json` may hold |

- [x] I did not consult lakeFS source code (any version) for this design.
