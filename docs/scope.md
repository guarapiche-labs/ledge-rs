# ledge.rs — Scope and First Milestone

Drafted 2026-10-17 · rebuilt as a Markdown file 2026-12-17

> **Decisions since this draft (2026-12-17).** These override the text below where they differ:
>
> - **License:** dual `MIT OR Apache-2.0`, not Apache-2.0 alone ([ADR 0001](adr/0001-dual-license.md)). rivers has also moved to Apache-2.0, according to its maintainer.
> - **Clean room:** the rules below are adopted and **enforced by tooling** ([ADR 0002](adr/0002-clean-room-wall.md), [CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md)).
> - **Names:** the `ledge-rs-*` family: crates `ledge-rs-core`, `ledge-rs-cli` (binary `ledge`) and `ledge-rs-py`; the PyPI wheel is `ledge-rs` (since 2026-12-22 `ledge-rs-py`, because PyPI refuses `ledge-rs`), imported as `ledgers` ([ADR 0003](adr/0003-naming.md)).
> - **Metadata store:** conditional writes were verified against AWS documentation and tested on RustFS. Refs stored in object storage are feasible ([ADR 0004](adr/0004-metadata-in-object-storage.md), proposed).
> - **MinIO → RustFS:** MinIO's community repository is archived and no longer ships binaries. The test and demo object store becomes RustFS, which is Apache-2.0 ([ADR 0005](adr/0005-test-object-store.md), proposed).
> - **Ownership:** Gian (lead) and Mack. Mack joins later.

## Recommendation

Build the core first, with Rust and Python bindings and a branch-per-run demo for rivers and Dagster; add an S3 gateway second and a REST subset third.

- **Why this order.** Both bindings sit on the core, and Dagster's Delta writes most likely need S3-style paths (to be confirmed under the surfaces below), so the gateway comes before the REST API.
- **Legal footing comes before the first commit.** lakeFS 1.87.0 and later is under the Business Source License, and the lakeFS README warns of legal action over lakeFS code given to AI tools, so the clean-room rules below apply from day one.
- **Name.** Publish as `ledge-rs` on crates.io, because `ledge` is taken by a 2018 time-tracking CLI.

## What ledge is, and what it is not

ledge is a permissively licensed, open-source Rust implementation of Git-style version control for data lakes: branch, commit, diff and merge over object storage.

**What it is**

- One Rust core with a Rust API and Python bindings, so a rive.rs pipeline and a Dagster IO manager call the same code.
- A versioning layer between pipeline output and the data lake: a run writes to a branch, and a merge publishes the result to the lake.
- Built in the open, started because of lakeFS's licensing change.

**What it is not (proposed non-goals for v1, to agree)**

- Not a copy or fork of lakeFS code. ledge is written from scratch against public documentation (see the license section).
- Not a table format or a query engine. It versions files under paths; Delta, Iceberg and Parquet sit on top.
- Not a managed service or an enterprise tier.
- Not full lakeFS parity at v1: no Hadoop or Java clients, hooks or garbage collection yet.

## The three surfaces compared

Build the core first, then a minimal S3 gateway, then a REST API subset: the core is what both bindings expose, and most tools, Delta Lake included, reach data through S3-style paths rather than lakeFS's own API.

| Surface | What lakeFS does | Payoff for ledge | Cost (my estimate) | Main risk |
| --- | --- | --- | --- | --- |
| Embedded core | Graveler turns lakeFS addresses into stored objects and does the versioning; metadata sits in a key-value store (PostgreSQL, DynamoDB, CosmosDB) | Both other surfaces and both bindings sit on it; fastest route to a demo | Medium | The metadata-store choice is hard to reverse |
| S3 gateway | S3-compatible API so most data systems use lakeFS as a drop-in S3; data passes through the server | Any S3-speaking tool (delta-rs, Polars, DuckDB) works by changing the endpoint | High | Silent S3 edge cases; the server becomes a throughput bottleneck |
| REST API | OpenAPI server for repository and object CRUD plus branch, commit, merge and revert; the SDKs and lakectl use it | lakectl and the lakeFS Python SDK can talk to ledge; everything is scriptable | Medium for a subset, grows per endpoint | Drifts as lakeFS evolves; fix the subset up front |

Per [lakeFS's architecture page](https://docs.lakefs.io/concepts/architecture/), native clients ask the server for locations and then move data straight to the object store, often through presigned URLs. Only the S3 gateway carries data through the server. A REST-only ledge never touches data bytes; a gateway makes ledge a data-path component.

Delta Lake is the deciding case. delta-rs ships an optional `lakefs` feature (the [`deltalake-lakefs`](https://crates.io/crates/deltalake-lakefs) crate), but I could not confirm which lakeFS endpoints it calls. Treat "Delta writes on a branch" as needing the gateway until that is checked.

## Bindings: one core, two front doors

A single Rust core serves rivers directly and Python through a PyO3 package, so the same branch-per-run logic backs the rivers IO handler and a Dagster IO manager.

```mermaid
flowchart TD
    subgraph callers [Callers]
        rivers["rivers<br/>Rust orchestrator"]
        dagster["dagster-ledge<br/>Python IO manager"]
        s3tools["S3 tools<br/>delta-rs, Polars"]
        lakectl["lakectl, SDKs<br/>lakeFS clients"]
    end
    rustapi["Rust API<br/>milestone 1"]
    py["ledge-py (PyO3)<br/>milestone 1"]
    gw["S3 gateway<br/>milestone 2"]
    rest["REST API<br/>milestone 3"]
    core["ledge core (Rust)<br/>refs, commits, staging, diff, merge"]
    obj[("Object storage<br/>S3 or MinIO holds the data")]
    meta[("Metadata store<br/>choice still open")]
    rivers --> rustapi --> core
    dagster --> py --> core
    s3tools --> gw --> core
    lakectl --> rest --> core
    core --> obj
    core --> meta
```

Callers on top use a front door, every front door calls the same core, and the core keeps data in object storage and refs in a metadata store that is still to be chosen. Milestone 1 builds the Rust API, `ledge-py` and the core.

- **Rust API.** rivers runs its hot paths in Rust and has pluggable IO handlers (in-memory, pickle, Delta Lake with merge), per [its README](https://github.com/ion-elgreco/rivers). A ledge IO handler can call the crate directly, with no FFI.
- **Python package.** A PyO3 wheel built with maturin exposes the same calls, and `dagster-ledge` is a thin IO manager over it. This is a proposal: rivers' README does not say which binding technology it uses.
- **One pattern for both.** Open a branch per run, write each asset's output under it, commit, and merge to main only if the run succeeds.
- **A branch as an object store.** For Rust consumers, expose a branch through the `object_store` trait so libraries such as delta-rs can write to it in-process. I believe delta-rs builds on that trait but did not verify it.
- **Python and Delta.** As far as I know the `deltalake` Python package cannot take a Rust store from another wheel, so Python Delta writes need the S3 gateway (milestone 2).

## First milestone: the run-branch demo

Milestone 1 is a public, runnable demo: a rivers run and a Dagster run each write their outputs to a ledge branch, and a merge publishes them to main only if the run succeeds.

```mermaid
flowchart LR
    A[Run starts] --> B[Create run branch] --> C[Write outputs] --> D[Commit on branch] --> E{Run succeeded?}
    E -- yes --> F[Merge into main] --> G[Main updated]
    E -- no --> H["Main unchanged<br/>(branch is kept)"]
```

A failed run never touches main; its branch stays for inspection.

**What ships**

- A core library with repositories, branches, commits, staging, diff and three-way merge, on object storage plus one metadata store.
- A Rust API and a PyO3 wheel exposing: create branch, put, get and list objects on a branch, commit, diff, merge, delete branch.
- A rivers IO handler and `dagster-ledge`, for single-file assets such as Parquet and pickle. Delta tables wait for the S3 gateway.
- A demo repo with MinIO in docker-compose, one rivers pipeline and one Dagster pipeline, run by CI on every push.
- A demo with a basic webUI inspired by rivers webUI.

**Done when**

- [ ] A failed run leaves main unchanged.
- [ ] A successful run appears on main only after the merge, as one commit.
- [ ] Two concurrent runs on separate branches do not interfere, and a conflicting merge is reported rather than overwritten.
- [ ] Data written from Rust reads back from Python, and the reverse.
- [ ] CI runs the demo against MinIO on every push.

**Out of scope for milestone 1:** S3 gateway, REST API, auth and RBAC, hooks, garbage collection, Delta tables.

**After it:** milestone 2 is a minimal S3 gateway, driven by what delta-rs needs to write a Delta table on a branch. Milestone 3 is a fixed REST subset. (Originally to be checked against a lakeFS release from before 1.87.0; since 2026-12-22 no lakeFS release is run, see #54.)

## License, governance and clean-room rules

ledge ships under Apache-2.0 with DCO sign-off and no CLA, and is written from public documentation and observed behavior, never from lakeFS source. This is a proposal, not legal advice: have a lawyer review the rules before the first public commit.

**What changed at lakeFS.** Per the [license change PR](https://github.com/treeverse/lakeFS/pull/10536), the server and all clients moved from Apache 2.0 to the Business Source License 1.1 starting with 1.87.0, and releases before 1.87.0 stay Apache 2.0. Each version converts to Apache 2.0 four years after its release. The [LICENSE](https://github.com/treeverse/lakeFS/blob/master/LICENSE) grants production use only for the unmodified work and for the licensee's own internal business purposes. Forks and derivative works of 1.87.0 and later are outside the grant.

**Why the rules matter.** The lakeFS README states that Treeverse considers sharing its source code with an AI agent a license violation and reserves the right to pursue legal action against parties who do it. That text sits in the README's Apache 2.0 licensing paragraph, so how it applies after the license change is unclear. Whatever its legal weight, a CV project that invites that dispute defeats its purpose.

**Proposed rules**

> **Since tightened** (2026-12-22, #231): no lakeFS release of any version is run, and the API reference page is not used. [CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md) has the current rules.

1. Work only from the public docs, the published API reference, and the observed behavior of a lakeFS release from before 1.87.0, run as a black box.
2. Nobody on the project reads lakeFS source at 1.87.0 or later.
3. No lakeFS source, from any version, goes into an AI tool's prompt or context. That includes the AI tools used to write ledge.
4. Each module's design note cites the public doc page its behavior came from, so independent creation can be shown later.
5. Use "lakeFS-compatible" as a plain description, and never the lakeFS name or logo as ledge's own.

**Governance**

- Apache-2.0 includes a patent grant. rivers is AGPL-3.0, and Apache-2.0 code can be used inside an AGPL project, so the two do not conflict.
- DCO instead of a CLA. A CLA is what lets one owner relicense; with a DCO, contributors keep their copyright and a relicense needs every one of them to agree.
- Put a pledge in the README, for example: "ledge will not be relicensed under a source-available or non-open-source license."

**The faster alternative.** A fork of a pre-1.87.0 release is allowed under Apache 2.0 and would get a drop-in Go server quickly. ledge is the harder route, a Rust rewrite, and the only one that produces new engineering work to show.

## Open questions

Seven decisions block the first commit; the metadata store and the compatibility goal shape the design most.

- [ ] **Metadata store.** A key-value database such as PostgreSQL or SQLite, as lakeFS does, or object storage only, using conditional writes for atomic ref updates? The second means no database to run, but depends on the object store supporting conditional writes, which needs checking for S3 and MinIO.
- [ ] **Compatibility goal.** Is "drop-in lakeFS replacement" the stated headline, or only the Git-for-data model? It sets how strict the REST subset in milestone 3 must be.
- [ ] **What delta-rs needs.** Which lakeFS endpoints and gateway behavior its `lakefs` feature relies on. Read its documentation, not lakeFS source.
- [ ] **rivers integration.** Does Ion want a ledge IO handler inside rivers, and does AGPL-3.0 change how it should be packaged?
- [ ] **Names.** Re-checked 2026-12-17: the `ledge` crate is taken by a [2018 time-tracking CLI](https://crates.io/crates/ledge), so publish as `ledge-rs` (free). `ledge-cli` and `ledge-py` are free, but `ledge-core` is taken, so the core crate needs a different name. On PyPI, `ledge` is taken; `ledge-rs`, `ledge-py` and `dagster-ledge` are free. Still to check by hand: the GitHub org, and the ledge.rs domain.
- [ ] **Ownership and time.** Who owns the core, the bindings and the IO handlers, how many hours each of us commits per week, and who decides when we disagree.
- [ ] **Legal review.** Who reviews the clean-room rules, and before which date.

## Sources

Pages opened on 2026-10-17:

- [lakeFS architecture](https://docs.lakefs.io/concepts/architecture/): components, clients, metadata stores, data path.
- [lakeFS pull request 10536](https://github.com/treeverse/lakeFS/pull/10536): the change from Apache 2.0 to Business Source License 1.1.
- [lakeFS LICENSE](https://github.com/treeverse/lakeFS/blob/master/LICENSE): licensed work, Additional Use Grant, Change License.
- [lakeFS README](https://github.com/treeverse/lakeFS): the licensing paragraph about AI agents.
- [lakeFS v1.87.0 release](https://newreleases.io/project/github/treeverse/lakeFS/release/v1.87.0): the release that changed the license.
- [rivers README](https://github.com/ion-elgreco/rivers): Rust core, Python authoring, IO handlers, AGPL-3.0.
- [deltalake-lakefs on crates.io](https://crates.io/crates/deltalake-lakefs): the delta-rs lakeFS feature crate.

Not verified: what delta-rs's lakeFS feature calls, the exact REST subset to build, and conditional-write support in S3 and MinIO. Cost ratings in the surface table are my estimates.
