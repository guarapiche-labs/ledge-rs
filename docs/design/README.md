# Design notes

One note per module or behavior, written **before** the code. Design notes are **living documents**: update them when the behavior changes, so they always describe the current state. Decisions that need to be recorded as made, with their context at the time, go in an [ADR](../adr/README.md) instead, which is never edited after it is accepted. Copy [TEMPLATE.md](TEMPLATE.md).

The **Sources** section is required. It is how ledge-rs shows that its behavior comes from public prose documentation, never from lakeFS source or a lakeFS release (see [CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md)).

| # | Note | Status |
| --- | --- | --- |
| [0001](0001-core-data-model.md) | Core data model and protocols (prolly tree, staging, commit, merge) | Implemented; `FORMAT = 1` frozen (ADR 0010, golden fixture #154) |
| [0002](0002-service.md) | The service: git-style HTTP API, OIDC, clients, Kubernetes packaging | Accepted and implemented (API, OIDC including in-cluster service-account tokens #20, clients, chart) |
| [0003](0003-web-ui.md) | Web UI: browse, git-style and row-level diffs, SQL (DataFusion), sessions | Implemented (read-only); layout v1 shipped (#97, PRs 1–5) |
| [0004](0004-storage-protection.md) | Protecting the storage: isolation, immutability, fsck, signed commits | Mostly implemented; Object Lock (#36) pending |
| [0005](0005-rbac.md) | Authorization (RBAC): roles, scopes, enforcement | Accepted (ADR 0008); steps 1–3 implemented |
| [0006](0006-filesystem-operations.md) | Filesystem operations: metadata-only copy, move, recursive delete, directory listing | Implemented |
| [0007](0007-fsck.md) | `ledge fsck`: integrity checking of refs, commits, trees, staging and data | Implemented |
| [0008](0008-path-history.md) | Path history: which commits changed a file or directory (`log -- path`) | Implemented |
| [0009](0009-row-diffs.md) | Row-level diffs of tables in the UI, CLI and Python (`ledge-rs-tables`) | Implemented |
| [0010](0010-fsspec.md) | `ledge://` paths for Python data tools (fsspec) | Implemented |
| [0011](0011-zero-copy-import.md) | Zero-copy import: register existing objects as a commit | Draft, for review |
| [0012](0012-audit-log.md) | Audit log: who moved which ref (events, sinks, hash-chained batches) | Implemented (#177, storage sink #182) |
| [0013](0013-cli-login.md) | `ledge login`: OIDC device flow and token cache for the CLI | Draft, for review |
| [0014](0014-request-limits.md) | Request limits: failed-authentication and per-principal rate limits, body sizes (#45) | Accepted and implemented (server #222, client retry #223, chart #224) |
| [0015](0015-wall-lock.md) | The wall lock: agents can't change the clean-room wall without Gian's signed override (#236) | Implemented (#242; every commit path #247; heuristic #319) |
| [0016](0016-collected-commits.md) | Collected commits: no branch from a commit whose data GC deleted (#262) | Implemented |
| [0017](0017-expected-head.md) | Expected head for batch commits: no silent overwrite between concurrent writers (#266, F2) | Draft, for review |
| [0018](0018-combined-commits.md) | Combined commits: report them, count them (#268, F5) | Draft, for review |
| [0019](0019-merge-queue.md) | Merge queue: many merges into one branch, each its own commit, few compare-and-swaps (#135, F6) | Accepted; implemented (core, server, chart, routing) |
| [0020](0020-object-store-adapter.md) | `object_store` adapter: exposing a ref or branch as an `ObjectStore` (#55) | Implemented (#55) |
| [0021](0021-idempotency-keys.md) | Idempotency keys: a retried commit or merge lands once; staged writes recognise their own committed record (#267, F3; #270, F10) | Accepted; not implemented yet |
| [0022](0022-ahead-behind.md) | Merge base and ahead/behind on `Repo`, and three-dot compare (#209, #47) | Implemented (#393) |
| [0023](0023-bounded-listings.md) | Bounded-memory listings: streaming `Store` lists, GC and fsck, paginated `list` and `diff` (#149, AR-07) | Accepted; paginated `list` and `diff` implemented |
| [0024](0024-recovery-window.md) | A recovery window for deleted branches: tombstones GC keeps as roots for 7 days (#279) | Accepted; not implemented yet |
| [0025](0025-fair-publishers.md) | Fair turns between merge publishers that race on one branch: turn requests, no starvation without routing (#368) | Implemented (#368) |
| [0026](0026-staging-compaction.md) | Staging compaction: sealed tokens folded into sorted segments, so commits don't pay one GET per staged file (#39) | Accepted; not implemented yet |
| [0027](0027-gc-checkpoints.md) | GC checkpoints: a run costs what changed, not all of history (#269, F7) | Accepted; part 1 implemented |
| [0028](0028-direct-reads.md) | Direct reads: clients of the server fetch data from the bucket with signed URLs (#42) | Implemented (#42) |
| [0029](0029-key-rotation.md) | Service-principal key rotation: optional expiry, sampled last-used timestamps, and 14-day warnings (#66) | Implemented (#66) |
