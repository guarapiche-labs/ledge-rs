# Bounded-memory listings: streaming `Store` lists, GC and fsck, paginated `list` and `diff`

- **Status:** Accepted (PR #358). Section 4 (paginated `list` and `diff`) is implemented; sections 1 to 3 (`Store`, `gc`, `fsck`) are not yet
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (`Store`, `Trees`, `gc`, `fsck`, the `Repo` trait), `ledge-rs-server` (`/compare`), `ledge-rs-client`, `ledge-rs-cli`, `ledge-rs-ui`
- **Issue:** #149 (`AR-07` of the architecture review)

## Problem

Memory grows with the repository, not the request:
- **`Store::list` and `list_meta`** collect every key under a prefix into a `Vec` before returning. `gc` and `fsck` list all of `data/`. On 10 M objects, that's about 1.5 GB of `ObjectMeta` (≈150 bytes each) before any work starts.
- **`gc`'s live set** is a `HashSet<String>` of every referenced data address, ≈60–100 bytes each: another ~1 GB on 10 M entries.
- **`fsck`** builds `HashMap<String, u64>` of the whole `data/` listing to check that referenced data exists.
- **`Repo::list`** (recursive) and **`Repo::diff`** return a `Vec` of everything. Over HTTP, `RemoteRepository::list` already pages (`/refs/{ref}/tree?after=&limit=`) but collects every page. `diff` (`GET /compare/{spec}`) isn't paginated at all: one response holds every change.

## Design

### 1. Streaming lists in `Store`
- `Store::list_stream(prefix) -> BoxStream<Result<String>>` and `list_meta_stream(prefix) -> BoxStream<Result<(String, u64, i64)>>`, straight over `ObjectStore::list`. The request counters add one LIST per 1,000 keys yielded, as now.
- `list` and `list_meta` stay as conveniences for small prefixes (refs, tags, a staging token). Their docs say so, and `gc` and `fsck` stop using them for `data/`.

### 2. `gc`: a compact live set, and two passes over `data/`, shard by shard
- **The live set holds 128-bit digests** (`BLAKE3(address)[..16]` as `u128`) instead of `String`s: about 16 bytes, plus the table's overhead, per referenced object, ~4× smaller. A false match between two different addresses means "kept", never "deleted", so a collision can only keep garbage. At 2⁻¹²⁸ per pair, it doesn't happen.
- **`data/` is listed one shard at a time.** Addresses are `data/<shard>/<id>`, with a 2-hex shard from BLAKE3 (`staging.rs`): 256 prefixes, 8 at a time, each streamed. The listing is never held whole.
- **Two passes, because nothing may be deleted before its commits are retired.** Design 0016 is only safe if GC knows everything it will delete (*doomed*), retires every unreachable commit that would lose data, and re-reads the refs, all **before** the first `data/` delete. Deleting while the first listing streams would break that: with shard `00` already deleted and its commits not yet retired, a concurrent `create_branch` by commit id passes both of design 0016's checks, and revives a branch whose data is gone (F1 again).
  1. **Pass 1, find:** stream the shards. An object that isn't live and is older than the grace period adds its digest to `doomed: HashSet<u128>`. Count the young ones (`data_kept_young`).
  2. **Design 0016, steps 3–5, unchanged:** find the unreachable commits whose entries' digests are in `doomed`, write their markers, re-read the refs, mark from any new ones, and drop every digest that became live from `doomed`.
  3. **Pass 2, delete:** stream the shards again, and delete the keys whose digest is in `doomed`, in batches of 1,000 (`delete_stream`). Skipped when `doomed` is empty, and in a dry run.
- **`doomed` holds only what will be deleted:** 16 bytes plus the table's overhead per doomed object, not per object. The second pass costs one more LIST per 1,000 objects.
- **A collision still can't delete a live object.** An object enters `doomed` only if its digest isn't in the live set, so a live address and a doomed one never share a digest. Newly live digests are dropped after the re-read.
- **Age is measured against a time taken before the refs are first read.** Today `gc` lists `data/` before it reads the refs, so an object uploaded during the run is never a candidate. A streamed pass 1 runs after marking and can see such an object. Measured against the earlier time, its age is negative, and it is kept, even with a zero grace period. Staging tokens are still listed before the refs, as today.
- **The report** counts the objects and bytes really deleted in pass 2. In a dry run, it uses pass 1's.
- Unchanged: how the live set is built (from every root's trees: design 0001, "Garbage collection"), the dead-token bookkeeping, and design 0016's protocol. GC checkpoints (#269) are a separate decision, and would shorten the scan of trees, which this doesn't.
- Memory on 10 M referenced objects: ~2.5 GB → ~0.4 GB (the live digests, and a page of each of the 8 shards in flight), plus about 30 bytes per object the run deletes.

### 3. `fsck`
- It keeps building the **referenced** map from the trees (it must check sizes), but keyed by the 128-bit digest, with the expected size: 24 bytes per entry.
- It streams `data/` shard by shard and checks each listed object against the map (size mismatch → `data-size`), and marks it seen. Referenced entries never seen are `data-missing`. Re-hashing (`--data`, `--sample`) works on the same stream.
- **Problems still name the real object.** The map holds digests, not addresses. So if some digests were never seen, `fsck` walks the referenced trees **and staged records** once more, and reports each missing object with its `data/…` key and what referenced it, as today. This second walk only happens when a problem was found. A size mismatch or a bad hash is found on a listed object, whose key is at hand; what referenced it comes from the same second walk.

### 4. Paginated `list` and `diff` on `Repo`
Two methods, with **default implementations** on the trait (they page over `list` and `diff`), so a third-party `Repo` keeps compiling: **not breaking**. Both backends override them.
```rust
/// Entries under `prefix` on `reference`, in path order, after `after`
/// (exclusive), at most `limit`. `next` is the cursor for the next page.
async fn list_page(&self, reference: &str, prefix: &str, after: Option<&str>, limit: usize)
    -> Result<Page<(String, Entry)>>;
/// Differences between two refs, in path order, after `after`, at most `limit`.
async fn diff_page(&self, left: &str, right: &str, after: Option<&str>, limit: usize)
    -> Result<Page<Change>>;

pub struct Page<T> { pub items: Vec<T>, pub next: Option<String> }
```
- **`Repository`:** `Trees::scan_from(root, prefix, after, limit)` reads leaves from the first one whose last key is past `after`. It already exists for directory pages (`children`, design 0006), and recursive scans reuse the same seek. `Trees::diff_from(left, right, after, limit)` is the existing diff, which skips leaves shared by both trees, starting at the first leaf past `after` on both sides, and stopping after `limit` changes. Both read only the leaves they return, plus the inner nodes to seek.
- **HTTP:** `GET /refs/{ref}/tree` already pages, and keeps its shape. `GET /compare/{spec}` gains `after` and `limit` (default 1,000, at most 10,000), and a `next` cursor. Without `limit`, it keeps returning everything for one minor version, with a `Deprecation` header, as design 0017 does for its field; then the default limit applies.
- **As built:** with `limit` or `after`, the answer is an object: `changes`, `next`, and `base` and `head`, the commits the refs resolved to. The next page is asked for with those commits, so all pages belong to one comparison. `GET /refs/{ref}/tree` used to list everything for each page; it now reads only the page.
- **Client:** `RemoteRepository` implements both pages directly. A server before 0.2.0 sends every change at once, which the client takes as one page. `list` and `diff` (the whole thing) stay as they are, collecting pages. New free functions `list_stream(repo, …)` and `diff_stream(repo, …)` turn pages into a `Stream` for callers that want bounded memory over any `Repo`.
- **Callers:** `ledge ls -R` and `ledge diff` print page by page. The UI's Compare already bounds what it renders (#282); it reads one page, and says "and more" past it.

### Invariants
- No listing of `data/` is ever held whole in memory by `gc` or `fsck`.
- `list_page` and `diff_page` concatenated over their cursors equal `list` and `diff`, in the same order, on a tree that doesn't change meanwhile. Trees are immutable, and a ref is resolved once per call: pages of one ref name can come from different commits if the branch moves between calls, so callers that need one version pass a commit id.
- `gc` deletes exactly what it deletes today: the same live set, compared differently.
- `gc` deletes no `data/` object before every commit that would lose data has its retirement marker, and the refs have been read again (design 0016).
- No storage format change.

## Tests
- `Store`: a streamed listing equals `list` on a prefix of 2,500 keys, and counts 3 LIST requests.
- `gc` and `fsck` on a repository with data in many shards: the same results as today, including the grace window and the retirement race tests of design 0016. A test store counts the largest listing materialized at once, and it stays at most one page.
- **Design 0016 across shards,** with the pausing test store: an unreachable commit with data in the first and the last shard, and a `create_branch` by its id at each point of the run. The branch is either refused or readable in full. A recording store asserts that no `data/` delete starts before the last retirement marker is written and the refs are re-read.
- **An upload during the run, with a zero grace period,** is kept.
- **`fsck` names a missing object by its key** and says what referenced it, for committed and for staged entries.
- `list_page` and `diff_page` equal the whole calls when concatenated, across seeds and page sizes (1, 7, 1,000), on both backends (the conformance suite). A cursor at a directory boundary, at the last key, and past the end.
- The server: `limit` capped, the cursor, the `Deprecation` header without `limit`.

## Alternatives considered
- **External sort of the live set** (spill to disk) instead of digests: needs local disk on the GC pod, and the digest set already fits at 10 M objects. Revisit at 100 M+, or with checkpoints (#269).
- **A Bloom filter for the live set:** smaller, but a false positive keeps garbage forever, at a rate to tune. Exact digests are simpler.
- **Removing `Repo::list` and `diff`:** a breaking change for little gain. Paged variants and streams cover the large cases.

## Decisions (Gian, 2026-12-25, #358)

1. **`GET /compare` without `limit`** keeps returning everything for one minor version, with a `Deprecation` header. Then the default limit applies.
2. **Pages:** 1,000 by default, 10,000 at most.
3. **`gc` makes two passes over `data/`,** so design 0016's protocol runs in full before the first delete.

## Sources

No external sources: this design follows the architecture review (`AR-07`) and ledge's own trees, GC and fsck (designs 0001, 0006, 0007, 0016).

- [x] I did not consult lakeFS source code (any version) for this design.
