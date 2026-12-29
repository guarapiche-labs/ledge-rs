# Backing up and restoring ledge

All of ledge's state is objects under one storage root: an S3 bucket prefix or an Azure container. Ordinary bucket tooling backs it up. This page explains **what** to back up, **in which order** (it matters), and how to **restore** after the usual accidents. Protecting the storage in the first place is [securing-storage.md](securing-storage.md).

## What there is to back up

```text
<root>/repos/<repo>/_ledge/repo.json               settings
<root>/repos/<repo>/_ledge/refs/branches/<name>    branch heads (overwritten by compare-and-swap)
<root>/repos/<repo>/_ledge/refs/tags/<name>        tags (create-only)
<root>/repos/<repo>/_ledge/commits/<id>            commits (immutable, content-addressed)
<root>/repos/<repo>/_ledge/nodes/<id>              tree nodes (immutable, content-addressed)
<root>/repos/<repo>/_ledge/staging/<token>/…       uncommitted changes
<root>/repos/<repo>/data/<xx>/<id>                 object bytes (written once)
<root>/_ledge-server/principals/<name>.json        service principals and key hashes
<root>/_ledge-server/access/bindings.json          role bindings
```

**Not in storage, back these up separately** (they are Kubernetes Secrets or your own key management, deliberately outside the bucket):
- the bootstrap admin's access key;
- the commit-signing key and any trusted public keys (ADR 0009);
- the record-integrity secret (#112). Restored principals and bindings are only trusted with the same secret;
- `LEDGE_SESSION_KEY` (losing it only signs everyone out of the UI).

Everything except refs, staging records, `repo.json` and the `_ledge-server` records is **write-once**. That is what makes a consistent copy possible without stopping ledge.

## Strategy 1 (recommended): continuous protection in the bucket

Set this up once; nothing to schedule:
1. **Versioning** on the bucket (S3) or container (Azure blob versioning, plus soft delete), with a **noncurrent-version lifecycle rule** (e.g. keep 30 days). Every overwrite of a ref and every delete stays recoverable for that window.
2. **Cross-account replication** to a bucket in a separate account (S3 Replication with delete-marker replication **off**; Azure object replication to another subscription), ideally with its own Object Lock.

The policies are in [securing-storage.md](securing-storage.md#5-recovery). This covers mistakes (a wrong `reset --hard`, a deleted branch or repository) and the loss of the primary account.

Replication is asynchronous and doesn't keep the order of writes across objects, so a replica can hold a branch record whose commits or data haven't arrived yet. **Before promoting a replica, run `ledge fsck` against it**, and for any branch it reports, fall back to the last complete commit. See [Consistency guarantees and limits](consistency.md#replicas-in-another-region).

## Strategy 2: periodic copies (snapshots)

Use this when versioning or replication isn't available, or as a second, offline copy. ledge can keep running, but the copy must follow two rules:

1. **Copy the refs first, then everything else.** A snapshot is consistent if every commit, node and data object reachable from the copied refs is in the copy. Those objects are immutable and only ever added, so anything reachable from a ref at the time it was copied is still there when the rest is copied a moment later, with one exception, which rule 2 handles.
2. **Don't let garbage collection run during the copy.** GC only deletes data that no ref reaches **and** that is older than its grace period (24 h by default). A branch moved backwards (`reset --hard`) *during* the copy could make objects that the copied ref still needs collectable. Suspend the GC CronJob for the duration (`kubectl patch cronjob <release>-gc -p '{"spec":{"suspend":true}}'`), or make sure the copy takes far less time than `gc.grace`.

With the AWS CLI (the same pattern works with `rclone` or `azcopy`):

```sh
SRC=s3://lake/ledge  DST=s3://lake-backup/$(date -u +%F)
# 1. refs (and settings, principals and bindings) first
aws s3 sync "$SRC" "$DST" --exclude '*' \
  --include 'repos/*/_ledge/refs/*' --include 'repos/*/_ledge/repo.json' --include '_ledge-server/*'
# 2. then everything else; immutable objects copied earlier are skipped
aws s3 sync "$SRC" "$DST" --exclude 'repos/*/_ledge/refs/*' --exclude 'repos/*/_ledge/repo.json' \
  --exclude '_ledge-server/*'
```

Uncommitted changes (`_ledge/staging/`) are copied on a best-effort basis: a write in flight during the copy may be missing. Commit before a planned backup if uncommitted work matters.

## Restoring

Always finish a restore by **checking it** ([Verify](#verify)).

### A branch was moved or deleted by mistake

Within the **recovery window** (7 days unless changed), the commit and all its data are kept, whatever garbage collection does, so **bring it back**:
- **A deleted branch:** `ledge branch --restore run-42`.
- **Anything else:** `ledge branch --deleted` lists deleted branches and tags, and the commits that `reset --hard` moved away from. Move the branch back with `ledge reset --hard main <commit>`, which needs `maintainer` on a protected branch.

`ledge branch --recovery-window DAYS` changes the window for later deletes. To give up a deleted branch early, for example because it holds a secret, run `ledge branch --purge <id>`. The next `ledge gc --delete` then removes its data once that is older than the grace period.

After the window, the commit stays usable until garbage collection deletes any of its data:
- **Find the commit.** Look in `ledge log` on another branch or tag that contains it, the commit id in your CI logs, or the previous **version** of the ref object:
  ```sh
  aws s3api list-object-versions --bucket lake --prefix ledge/repos/sales/_ledge/refs/branches/main
  aws s3api get-object --bucket lake --key ledge/repos/sales/_ledge/refs/branches/main \
    --version-id <previous version id> /dev/stdout     # JSON with the head "commit"
  ```
- **Move the branch back:** `ledge reset --hard main <commit>`, which needs `maintainer` on a protected branch. A deleted branch is recreated with `ledge branch main <commit>`.

### A repository was deleted

With versioning, remove the delete markers under `repos/<repo>/` (or restore the previous versions). Otherwise, copy `repos/<repo>/` back from a snapshot or the replica. ledge needs no restart: a repository is found by listing `repos/`.

### The primary bucket or account is lost

- **Fastest:** point ledge at the replica. Set `storage=s3://lake-replica/ledge` in the Helm values, grant ledge's identity access there, and roll out.
- **Or:** copy the replica (or the newest snapshot) into a new bucket, refs first, as above.

### Principals and role bindings

They are restored with the rest of `_ledge-server/`. With record integrity on (#112), restored records verify only if the **same integrity secret** is configured; otherwise ledge ignores them as unsealed. Use `integrity.adoptUnsealed` once if you are deliberately re-adopting records you trust. If the bootstrap admin's Secret is restored too, you can always sign in and recreate the rest.

## Verify

After any restore, check every restored repository:

```sh
export LEDGE_REPO=https://ledge.example.com/sales
ledge fsck --sample 0.01      # refs, commits, trees, staging; re-hash 1% of the data
ledge fsck --verify-data      # optionally, re-hash everything (reads all the data)
```

`fsck` exits with code 7 if it finds problems, and lists them (design 0007). The usual findings after a restore:
- **missing staging records** on a branch: uncommitted changes that weren't captured. Discard them with `ledge reset <branch>`;
- **missing data or nodes:** the copy broke one of the two rules above. Copy the missing keys again from the source, a replica or an older snapshot.

## Practise it

A backup that has never been restored is a hope. Once a quarter, restore the newest snapshot into a scratch bucket, point a throwaway ledge at it (`ledge --repo s3://scratch/ledge/repos/<repo> ui` works locally), and run `fsck`.
