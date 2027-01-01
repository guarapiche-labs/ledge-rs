# Changelog

## [0.1.4](https://github.com/guarapiche-labs/ledge-rs/compare/v0.1.3...v0.1.4) (2027-01-01)


### Features

* **core,server,client:** direct reads via presigned and plain bucket URLs ([#42](https://github.com/guarapiche-labs/ledge-rs/issues/42)) ([#419](https://github.com/guarapiche-labs/ledge-rs/issues/419)) ([e235e9b](https://github.com/guarapiche-labs/ledge-rs/commit/e235e9b4f151a663889c4f5ff078ba0e0023e89c))
* **py:** add streaming uploads, detailed diffs, typed records, and run_branch ([#397](https://github.com/guarapiche-labs/ledge-rs/issues/397)) ([da7ac4c](https://github.com/guarapiche-labs/ledge-rs/commit/da7ac4c985c1a9048c9e6b1658b6d027646aeca3))
* **py:** typed ListEntry records, list_iter/diff_iter, and api.md parity ([#415](https://github.com/guarapiche-labs/ledge-rs/issues/415)) ([#418](https://github.com/guarapiche-labs/ledge-rs/issues/418)) ([26c2a0d](https://github.com/guarapiche-labs/ledge-rs/commit/26c2a0d23ebe0d01c40d554c1cd7b5820539e404))
* **ui:** read Parquet via RefStore ranged reads in SQL queries ([#392](https://github.com/guarapiche-labs/ledge-rs/issues/392)) ([b7fa18a](https://github.com/guarapiche-labs/ledge-rs/commit/b7fa18ad39a2fd1c29e3fd82f69b82b7a00ff7ec))


### Bug fixes

* **core:** release GC retired marker when a revived branch spares a commit ([#421](https://github.com/guarapiche-labs/ledge-rs/issues/421)) ([da51bf0](https://github.com/guarapiche-labs/ledge-rs/commit/da51bf02e1d42b1d181b9bdab6e313d4d56748aa))


### Performance

* **core:** gc reads the listed commits in parallel and enters no subtree twice (design 0027, part 1; [#269](https://github.com/guarapiche-labs/ledge-rs/issues/269)) ([#408](https://github.com/guarapiche-labs/ledge-rs/issues/408)) ([92bf052](https://github.com/guarapiche-labs/ledge-rs/commit/92bf0524b58726e64c69f5e4892c278c9657419d))


### Documentation

* **design:** 0028 direct reads: clients of the server fetch data from the bucket with signed URLs ([#42](https://github.com/guarapiche-labs/ledge-rs/issues/42)) ([#403](https://github.com/guarapiche-labs/ledge-rs/issues/403)) ([6dd072e](https://github.com/guarapiche-labs/ledge-rs/commit/6dd072ea209b973ae1b627c0251ee16ad47697fd))
* **design:** 0028 direct reads: Gian's decisions ([#42](https://github.com/guarapiche-labs/ledge-rs/issues/42)) ([#411](https://github.com/guarapiche-labs/ledge-rs/issues/411)) ([24da6ea](https://github.com/guarapiche-labs/ledge-rs/commit/24da6ea604f08e932ab8c73d39faf458fb348e05))
* status after 0.1.3: what is done, in review and waiting for 0.2.0 ([#409](https://github.com/guarapiche-labs/ledge-rs/issues/409)) ([84d7f8f](https://github.com/guarapiche-labs/ledge-rs/commit/84d7f8ff67046497b5498ca9cabf162fbcf282bc))
* update v0.2–v0.5+ roadmap and ecosystem adoption strategy ([#416](https://github.com/guarapiche-labs/ledge-rs/issues/416)) ([e6b4d7e](https://github.com/guarapiche-labs/ledge-rs/commit/e6b4d7e809b9d4227d73d8cca8b92178ab6b4b90))

## [0.1.3](https://github.com/guarapiche-labs/ledge-rs/compare/v0.1.2...v0.1.3) (2026-12-27)


### Features

* **core:** processes that merge into one branch take turns, so none is starved ([#368](https://github.com/guarapiche-labs/ledge-rs/issues/368), design 0025) ([#405](https://github.com/guarapiche-labs/ledge-rs/issues/405)) ([9a961d4](https://github.com/guarapiche-labs/ledge-rs/commit/9a961d481ebe9ddf3d7feb45aacebd00f913d7a5))
* list and diff by pages on every backend, and compare is paginated over HTTP ([#149](https://github.com/guarapiche-labs/ledge-rs/issues/149)) ([#404](https://github.com/guarapiche-labs/ledge-rs/issues/404)) ([03f651b](https://github.com/guarapiche-labs/ledge-rs/commit/03f651bfbd18fbf5ce2e4c32fd2724180398d594))


### Bug fixes

* **core:** gc keeps every uncommitted file's data; two branches with the same uncommitted path lost one of them ([#389](https://github.com/guarapiche-labs/ledge-rs/issues/389)) ([#390](https://github.com/guarapiche-labs/ledge-rs/issues/390)) ([d4d2984](https://github.com/guarapiche-labs/ledge-rs/commit/d4d29840236e448d49bb238d766f1db146bcd1fd))


### Documentation

* **design:** 0027 GC checkpoints: Gian's decisions, the scheduled full run and the commit graph ([#269](https://github.com/guarapiche-labs/ledge-rs/issues/269)) ([#402](https://github.com/guarapiche-labs/ledge-rs/issues/402)) ([a790702](https://github.com/guarapiche-labs/ledge-rs/commit/a790702c946bc6f4f2329a6d8b8adf12eb0bb7f4))

## [0.1.2](https://github.com/guarapiche-labs/ledge-rs/compare/v0.1.1...v0.1.2) (2026-12-26)


### Features

* **client:** retry 503 concurrent-update twice after Retry-After: the server ran nothing ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#339](https://github.com/guarapiche-labs/ledge-rs/issues/339)) ([7db7977](https://github.com/guarapiche-labs/ledge-rs/commit/7db797737f4aad115820e1970cebf9d5e4614484))
* **core:** add BranchStore object_store adapter ([#55](https://github.com/guarapiche-labs/ledge-rs/issues/55)) ([#331](https://github.com/guarapiche-labs/ledge-rs/issues/331)) ([4dbb83b](https://github.com/guarapiche-labs/ledge-rs/commit/4dbb83b4c11bcdfa95b42f964206d73bad61a85a))
* **core:** merge queue: merges into a branch prepared in parallel, published in batches, one commit each ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#334](https://github.com/guarapiche-labs/ledge-rs/issues/334)) ([a691fa9](https://github.com/guarapiche-labs/ledge-rs/commit/a691fa9f4b49fbffa50fe951e9056ca7b2ff2b30))
* git-accurate ahead/behind and three-dot Compare: merge_base and ahead_behind on Repo, compare/{spec}/counts ([#209](https://github.com/guarapiche-labs/ledge-rs/issues/209), [#47](https://github.com/guarapiche-labs/ledge-rs/issues/47)) ([#393](https://github.com/guarapiche-labs/ledge-rs/issues/393)) ([ce93901](https://github.com/guarapiche-labs/ledge-rs/commit/ce93901351d68c49f8957b78cbd929d8dd2a0eff))
* **python:** DataFrames in and out: write_table, read_table, and tables in put and commit_files ([#300](https://github.com/guarapiche-labs/ledge-rs/issues/300)) ([#326](https://github.com/guarapiche-labs/ledge-rs/issues/326)) ([f67e9b8](https://github.com/guarapiche-labs/ledge-rs/commit/f67e9b8bfdce116fc06daa6c630057c6948b0ec8))
* **server:** merge queue limits as flags and chart values, its metrics, a dashboard row and an alert; docs ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#337](https://github.com/guarapiche-labs/ledge-rs/issues/337)) ([47a9d09](https://github.com/guarapiche-labs/ledge-rs/commit/47a9d09c12b2db25b5cd6bb464e63708b3fbc34c))
* **server:** route each branch's merges to one replica: peers from a headless Service, rendezvous ownership, forwarding re-authenticated by the owner ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#340](https://github.com/guarapiche-labs/ledge-rs/issues/340)) ([a4a5f0c](https://github.com/guarapiche-labs/ledge-rs/commit/a4a5f0cccb7e366c929a7350de0026879ce19c38))
* **ui:** a branch's uncommitted changes with their diffs, and a table's column changes above its diff ([#48](https://github.com/guarapiche-labs/ledge-rs/issues/48)) ([#349](https://github.com/guarapiche-labs/ledge-rs/issues/349)) ([3ae0d19](https://github.com/guarapiche-labs/ledge-rs/commit/3ae0d19938daed614898f4105fdccf55bf896312))


### Bug fixes

* **core:** a failed audit flush neither writes a batch's events twice nor stops the stream for good; tests for the writer ([#362](https://github.com/guarapiche-labs/ledge-rs/issues/362), [#348](https://github.com/guarapiche-labs/ledge-rs/issues/348)) ([#364](https://github.com/guarapiche-labs/ledge-rs/issues/364)) ([808702f](https://github.com/guarapiche-labs/ledge-rs/commit/808702f4ff74c0cdfc1c6510c83f7908e0b42028))
* **core:** audit verify reads the manifest before listing the batches, so a flush meanwhile is no longer reported as a truncated or deleted stream ([#383](https://github.com/guarapiche-labs/ledge-rs/issues/383)) ([#384](https://github.com/guarapiche-labs/ledge-rs/issues/384)) ([7c504f4](https://github.com/guarapiche-labs/ledge-rs/commit/7c504f40fe2c6a2cb034292ff27b9cb943e08610))
* **core:** keep tracking unverified merge-queue CAS attempts until the branch moves ([#382](https://github.com/guarapiche-labs/ledge-rs/issues/382)) ([0e57b7b](https://github.com/guarapiche-labs/ledge-rs/commit/0e57b7b0aa0e5d946e458d6f33e8a9e58b35f596))
* **core:** moving or copying a directory into its parent no longer fails on its own paths ([#394](https://github.com/guarapiche-labs/ledge-rs/issues/394)); both backends tested against a plain model ([#396](https://github.com/guarapiche-labs/ledge-rs/issues/396)) ([79d04c6](https://github.com/guarapiche-labs/ledge-rs/commit/79d04c606411faa4967d489b5696be936dfd2cd2))
* **core:** resetting a path or a prefix emits an audit event with the discarded paths ([#387](https://github.com/guarapiche-labs/ledge-rs/issues/387)) ([#391](https://github.com/guarapiche-labs/ledge-rs/issues/391)) ([c409539](https://github.com/guarapiche-labs/ledge-rs/commit/c4095390b7b0a5c8c6f03ba9e67f0e897f47b713))
* **core:** the merge queue answers every member of a failed batch with the same kind, promises nothing after a panic or an unverified CAS, and never moves a branch back past its own batch ([#370](https://github.com/guarapiche-labs/ledge-rs/issues/370)) ([#377](https://github.com/guarapiche-labs/ledge-rs/issues/377)) ([4c91e3f](https://github.com/guarapiche-labs/ledge-rs/commit/4c91e3f5f978c7c8cedb5dc4c673719e3b7d20c6))
* **core:** the merge queue's limits are checked when a repository is created or opened; a batch of 0 merges hung every merge ([#371](https://github.com/guarapiche-labs/ledge-rs/issues/371)) ([#375](https://github.com/guarapiche-labs/ledge-rs/issues/375)) ([a6a428a](https://github.com/guarapiche-labs/ledge-rs/commit/a6a428a8c4e798450633b2d872d5e2a6dad3ad86))
* **server:** read every X-Forwarded-For line and hop when finding the client's address ([#400](https://github.com/guarapiche-labs/ledge-rs/issues/400)) ([af7f9a6](https://github.com/guarapiche-labs/ledge-rs/commit/af7f9a624253f94418ddd34d2fdf2b0268ab88d6))
* **server:** with routing on, ledge-server starts on a system without CA certificates: forwarding is plain HTTP and loads no roots ([#372](https://github.com/guarapiche-labs/ledge-rs/issues/372)) ([#376](https://github.com/guarapiche-labs/ledge-rs/issues/376)) ([a2f7f1c](https://github.com/guarapiche-labs/ledge-rs/commit/a2f7f1ce5eac07b0ebd9374ec3b7a2a377fb6d70))
* **ui:** page the repository list (50 per page by name) and read its rows 8 at a time ([#287](https://github.com/guarapiche-labs/ledge-rs/issues/287)) ([#346](https://github.com/guarapiche-labs/ledge-rs/issues/346)) ([e3ef9f1](https://github.com/guarapiche-labs/ledge-rs/commit/e3ef9f16a5df0285a201d3ebacd3cc79d8d2a1ec))


### Performance

* **core:** TreeBatch, deferred node writes; tree.rs split into a tree/ module ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#327](https://github.com/guarapiche-labs/ledge-rs/issues/327)) ([01fa72b](https://github.com/guarapiche-labs/ledge-rs/commit/01fa72b2824d61455d1f788b1bca45d673a64e88))
* **core:** Trees::apply stores its nodes in one round and loads its leaves in one round ([#328](https://github.com/guarapiche-labs/ledge-rs/issues/328)) ([#338](https://github.com/guarapiche-labs/ledge-rs/issues/338)) ([b54f731](https://github.com/guarapiche-labs/ledge-rs/commit/b54f731daa9a5f4e2a190b57b342286ac1d5cc56))


### Documentation

* architecture review and craftsmanship audit of 2026-12-25: progress on every earlier finding, AR-17–AR-21, RC-12–RC-16, WF-05–WF-06 ([#374](https://github.com/guarapiche-labs/ledge-rs/issues/374)) ([3961e85](https://github.com/guarapiche-labs/ledge-rs/commit/3961e85384f2caa070feb71e383fc3f0798c1618))
* **design:** 0012 proposal: per-replica audit stream heads, no cross-replica contention in sync mode ([#191](https://github.com/guarapiche-labs/ledge-rs/issues/191)) ([#380](https://github.com/guarapiche-labs/ledge-rs/issues/380)) ([cc1174e](https://github.com/guarapiche-labs/ledge-rs/commit/cc1174e885ff18285a3776fbc3606235f1e7c2f8))
* **design:** 0019 merge queue and group commit for hot branches ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135)) ([#323](https://github.com/guarapiche-labs/ledge-rs/issues/323)) ([5d175f3](https://github.com/guarapiche-labs/ledge-rs/commit/5d175f33ad455e9f6f5543487e3caf1ed5171101))
* **design:** 0021 idempotency keys for commits and merges, and staged writes that recognise their own committed record ([#267](https://github.com/guarapiche-labs/ledge-rs/issues/267), [#270](https://github.com/guarapiche-labs/ledge-rs/issues/270)) ([#347](https://github.com/guarapiche-labs/ledge-rs/issues/347)) ([ac8b866](https://github.com/guarapiche-labs/ledge-rs/commit/ac8b866d170d3b2e09e1507437aa60b7af87da70))
* **design:** 0022 merge base and ahead/behind on Repo, and three-dot compare ([#209](https://github.com/guarapiche-labs/ledge-rs/issues/209), [#47](https://github.com/guarapiche-labs/ledge-rs/issues/47)) ([#355](https://github.com/guarapiche-labs/ledge-rs/issues/355)) ([9b57123](https://github.com/guarapiche-labs/ledge-rs/commit/9b57123b7f2dfab0192309d1521aa4f526377cf4))
* **design:** 0023 bounded-memory listings: streaming Store lists, gc and fsck by shard, paginated list and diff ([#149](https://github.com/guarapiche-labs/ledge-rs/issues/149)) ([#358](https://github.com/guarapiche-labs/ledge-rs/issues/358)) ([73fea47](https://github.com/guarapiche-labs/ledge-rs/commit/73fea47088c3cbf21c874d431ce1430db43e0c4f))
* **design:** 0024 a recovery window for deleted branches ([#279](https://github.com/guarapiche-labs/ledge-rs/issues/279)) ([#378](https://github.com/guarapiche-labs/ledge-rs/issues/378)) ([5d722b8](https://github.com/guarapiche-labs/ledge-rs/commit/5d722b85c74f1e7de2b79ee3a2aedd8daf51a707))
* **design:** 0025 fair turns between merge publishers that race on one branch ([#368](https://github.com/guarapiche-labs/ledge-rs/issues/368)) ([#379](https://github.com/guarapiche-labs/ledge-rs/issues/379)) ([4b7cf41](https://github.com/guarapiche-labs/ledge-rs/commit/4b7cf412b2edb5d376b8a508d2aacaa5ca6d6ecc))
* **design:** 0026 staging compaction: sealed tokens folded into sorted segments ([#39](https://github.com/guarapiche-labs/ledge-rs/issues/39)) ([#381](https://github.com/guarapiche-labs/ledge-rs/issues/381)) ([00e01db](https://github.com/guarapiche-labs/ledge-rs/commit/00e01db2f3f88b68bdafc283fe0b600d02489eee))
* **design:** 0027 GC checkpoints: a run costs what changed, not all of history ([#269](https://github.com/guarapiche-labs/ledge-rs/issues/269)); index rows and statuses of the merged designs ([#388](https://github.com/guarapiche-labs/ledge-rs/issues/388)) ([6f4c4ab](https://github.com/guarapiche-labs/ledge-rs/commit/6f4c4ab4e2ee846c4a2d9838bc745c70d0297ca8))
* **design:** index and status lines match main: layout v1 shipped, the storage audit sink, request limits and the wall lock implemented, the merge queue's PRs ([#367](https://github.com/guarapiche-labs/ledge-rs/issues/367)) ([1e21ecc](https://github.com/guarapiche-labs/ledge-rs/commit/1e21eccd07f12e1323362411e5154f6a910551de))
* status at the end of session 12 (the merge queue and routing done, 0.1.2 next, breaking PRs wait for 0.2.0) ([#361](https://github.com/guarapiche-labs/ledge-rs/issues/361)) ([dbddc95](https://github.com/guarapiche-labs/ledge-rs/commit/dbddc958fb09df0ed4fa8521394f86e0931cf968))


### Code refactoring

* **client:** split lib.rs (1,340 lines) by concern: credentials, HTTP and errors, wire parsing, Client, RemoteRepository ([#329](https://github.com/guarapiche-labs/ledge-rs/issues/329)) ([#333](https://github.com/guarapiche-labs/ledge-rs/issues/333)) ([37c55fd](https://github.com/guarapiche-labs/ledge-rs/commit/37c55fd55584c7348490bbc2fd536e119c6c1571))
* **cli:** split main.rs (1,538 lines) by concern: clap types, opening, output, admin, and one module per command group ([#311](https://github.com/guarapiche-labs/ledge-rs/issues/311)) ([#332](https://github.com/guarapiche-labs/ledge-rs/issues/332)) ([e64b064](https://github.com/guarapiche-labs/ledge-rs/commit/e64b064ab67064a9e9cdb9f653ca3b7368738716))
* **core:** split audit.rs (1,105 lines) into an audit/ module: events, keys, stored format, writer, reading, verifying, time ([#330](https://github.com/guarapiche-labs/ledge-rs/issues/330)) ([#335](https://github.com/guarapiche-labs/ledge-rs/issues/335)) ([8c0a582](https://github.com/guarapiche-labs/ledge-rs/commit/8c0a582d5543b4dd9e182209a3310c90f7eda2f0))

## [0.1.1](https://github.com/guarapiche-labs/ledge-rs/compare/v0.1.0...v0.1.1) (2026-12-24)


### Features

* **ui:** SQL errors are labelled by kind (invalid query, can't load the tables, can't read a table, out of memory with a hint, query failed, storage error) ([#194](https://github.com/guarapiche-labs/ledge-rs/issues/194)) ([efd372f](https://github.com/guarapiche-labs/ledge-rs/commit/efd372f16339b10e401c016ade5c856073bb087d))


### Bug fixes

* **chart:** a PNG icon, since Artifact Hub can't decode SVG logos ([#305](https://github.com/guarapiche-labs/ledge-rs/issues/305)) ([ba6ffdd](https://github.com/guarapiche-labs/ledge-rs/commit/ba6ffdd269fcad7b9632a2d7d5f712f26b4555db))
* **clean-room:** the wall lock counts protected paths only where a script could write to them ([#253](https://github.com/guarapiche-labs/ledge-rs/issues/253)) ([#319](https://github.com/guarapiche-labs/ledge-rs/issues/319)) ([001aec6](https://github.com/guarapiche-labs/ledge-rs/commit/001aec6cf696e873f1617c42532e9e6355211a2a))
* **cli:** --help names server URLs for --repo; ledge ui explains it needs storage; gc's description back on gc ([#250](https://github.com/guarapiche-labs/ledge-rs/issues/250)) ([#318](https://github.com/guarapiche-labs/ledge-rs/issues/318)) ([0cd6c8f](https://github.com/guarapiche-labs/ledge-rs/commit/0cd6c8f7543d9b84bff5aa6c5455a9fdae68f080))
* **client:** release a 429 response, and its connection, before waiting to retry (RC-11) ([951c62f](https://github.com/guarapiche-labs/ledge-rs/commit/951c62f3e303e76e3eed48c1a9c516e6a3e743b9))
* **server:** a request cancelled while waiting for an Argon2 slot no longer leaves ledge_auth_verifications_waiting one too high (RC-10) ([951c62f](https://github.com/guarapiche-labs/ledge-rs/commit/951c62f3e303e76e3eed48c1a9c516e6a3e743b9))


### Documentation

* **design:** 0017 expected head for batch commits ([#266](https://github.com/guarapiche-labs/ledge-rs/issues/266)), 0018 combined commits ([#268](https://github.com/guarapiche-labs/ledge-rs/issues/268)) ([#321](https://github.com/guarapiche-labs/ledge-rs/issues/321)) ([03c5987](https://github.com/guarapiche-labs/ledge-rs/commit/03c59875352d065bb0b06c92eef2fd9b99881ead))
* status at the end of session 10 (v0.1.0 published, 0.1.1 next, the [#264](https://github.com/guarapiche-labs/ledge-rs/issues/264) decisions) ([#322](https://github.com/guarapiche-labs/ledge-rs/issues/322)) ([d6a1754](https://github.com/guarapiche-labs/ledge-rs/commit/d6a1754e3d2877e7e0aa4e76897f2bd149812f99))


### Code refactoring

* **core:** split repo.rs into eight modules; one cache namespace per Repository ([#193](https://github.com/guarapiche-labs/ledge-rs/issues/193)) ([#306](https://github.com/guarapiche-labs/ledge-rs/issues/306)) ([35f2d7b](https://github.com/guarapiche-labs/ledge-rs/commit/35f2d7ba88c79e334795d2d9a066abab82a47b88))
* **python:** split the bindings' lib.rs into errors, stores, repository, catalog and row_diff ([#195](https://github.com/guarapiche-labs/ledge-rs/issues/195)) ([#310](https://github.com/guarapiche-labs/ledge-rs/issues/310)) ([56279ac](https://github.com/guarapiche-labs/ledge-rs/commit/56279acd34d17024714721fae8e08075c51289c5))
* **server:** split api.rs into one module per resource ([#192](https://github.com/guarapiche-labs/ledge-rs/issues/192)) ([951c62f](https://github.com/guarapiche-labs/ledge-rs/commit/951c62f3e303e76e3eed48c1a9c516e6a3e743b9))
* **ui:** split pages.rs by page ([#194](https://github.com/guarapiche-labs/ledge-rs/issues/194)) ([efd372f](https://github.com/guarapiche-labs/ledge-rs/commit/efd372f16339b10e401c016ade5c856073bb087d))

## [0.1.0](https://github.com/guarapiche-labs/ledge-rs/compare/v0.0.1...v0.1.0) (2026-12-23)


### Features

* **chart:** monitoring pack — ServiceMonitor, PrometheusRule with default alerts, Grafana dashboard ([#130](https://github.com/guarapiche-labs/ledge-rs/issues/130)) ([ce466cb](https://github.com/guarapiche-labs/ledge-rs/commit/ce466cb588b28bd5b0cf784c82f4f929a9d7a52d))
* **chart:** request limit values ([#45](https://github.com/guarapiche-labs/ledge-rs/issues/45)) ([#224](https://github.com/guarapiche-labs/ledge-rs/issues/224)) ([6070e2f](https://github.com/guarapiche-labs/ledge-rs/commit/6070e2f81d5860eed9a34c0e591f80ce3db44e02))
* **chart:** values.schema.json, icon, Artifact Hub metadata, chart README ([#61](https://github.com/guarapiche-labs/ledge-rs/issues/61)) ([#174](https://github.com/guarapiche-labs/ledge-rs/issues/174)) ([82ac968](https://github.com/guarapiche-labs/ledge-rs/commit/82ac968655eb698d5a89a7656fb33785384f610a))
* **chart:** workload identity values (IRSA, EKS Pod Identity, Azure); CronJobs never federated ([#124](https://github.com/guarapiche-labs/ledge-rs/issues/124)) ([af21da5](https://github.com/guarapiche-labs/ledge-rs/commit/af21da5cbe6393cb5443a8c8b501ead840ce7b60))
* **clean-room:** Antigravity adapter (.agents/hooks.json) ([876bb5a](https://github.com/guarapiche-labs/ledge-rs/commit/876bb5a1855d979da51f1f0dff6d117d1b4f812e))
* **clean-room:** forbid all lakeFS releases, close wall access-rule bypasses ([#231](https://github.com/guarapiche-labs/ledge-rs/issues/231)) ([#237](https://github.com/guarapiche-labs/ledge-rs/issues/237)) ([d94c16e](https://github.com/guarapiche-labs/ledge-rs/commit/d94c16ec7d44bfa9b319dc67e7bb32df049b5a4c))
* **clean-room:** lock the wall against agents, with countersign-compatible signed overrides ([#236](https://github.com/guarapiche-labs/ledge-rs/issues/236)) ([#242](https://github.com/guarapiche-labs/ledge-rs/issues/242)) ([9cd9411](https://github.com/guarapiche-labs/ledge-rs/commit/9cd9411c237bfd04dc4e1a5858c6949c7ba841b3))
* **client:** one Repo interface, two backends — Rust client, Python connect, CLI over HTTP ([16d7a78](https://github.com/guarapiche-labs/ledge-rs/commit/16d7a781bedc276aa8676f0677d9d4aae6937ed5))
* **client:** retry 429 after Retry-After ([#45](https://github.com/guarapiche-labs/ledge-rs/issues/45)) ([#223](https://github.com/guarapiche-labs/ledge-rs/issues/223)) ([924b65f](https://github.com/guarapiche-labs/ledge-rs/commit/924b65ffc6fd0d85a1ce82b8aaffeecec552ed4f))
* **cli:** git-style ledge CLI over local and S3 repositories ([bb3a707](https://github.com/guarapiche-labs/ledge-rs/commit/bb3a707e74b8f6c0c5886574797aaf0e7b8b1f74))
* **cli:** lean builds without the web UI and row diffs ([#150](https://github.com/guarapiche-labs/ledge-rs/issues/150)) ([#218](https://github.com/guarapiche-labs/ledge-rs/issues/218)) ([5e0db01](https://github.com/guarapiche-labs/ledge-rs/commit/5e0db01dc3658acaef0052864de83abae8e25ca9))
* **core,client,ui,cli:** streaming byte I/O in the Repo trait; /ui raw and ledge put/cat stream in constant memory ([#167](https://github.com/guarapiche-labs/ledge-rs/issues/167)) ([fdab6f8](https://github.com/guarapiche-labs/ledge-rs/commit/fdab6f89ec23ce3b8d279f26b69d40347a9d6e6b))
* **core,server,chart:** audit log — ref events from core with explicit request context, request/admin events, ledge::audit JSON lines ([#31](https://github.com/guarapiche-labs/ledge-rs/issues/31)) ([#177](https://github.com/guarapiche-labs/ledge-rs/issues/177)) ([011b89c](https://github.com/guarapiche-labs/ledge-rs/commit/011b89c3b69a2fc74cb9feebce4b8da2055cbfb8))
* **core,server,chart:** one byte-bounded moka cache for nodes and commits across the catalog ([#148](https://github.com/guarapiche-labs/ledge-rs/issues/148)) ([#169](https://github.com/guarapiche-labs/ledge-rs/issues/169)) ([2075981](https://github.com/guarapiche-labs/ledge-rs/commit/20759816853dafb3f0f81d283d7105488108376c))
* **core,server,cli,chart:** MAC-chained audit storage sink and ledge audit verify ([#153](https://github.com/guarapiche-labs/ledge-rs/issues/153)) ([#182](https://github.com/guarapiche-labs/ledge-rs/issues/182)) ([2436efc](https://github.com/guarapiche-labs/ledge-rs/commit/2436efca9c6177071de30ac46976d48fe5e77ac6))
* **core:** Azure Blob Storage / ADLS Gen2 storage (az:// locations) ([#105](https://github.com/guarapiche-labs/ledge-rs/issues/105)) ([0a12a8e](https://github.com/guarapiche-labs/ledge-rs/commit/0a12a8e226eed51c4ee9c57caef68dba0eabdb66))
* **core:** commit author vs committer, per-request identity handles, branch protection ([7995df3](https://github.com/guarapiche-labs/ledge-rs/commit/7995df3040b3b12d309395afc46b67803c4f6457))
* **core:** commit rebase, merge backoff, commit cache, direct commit_changes; experiments ([c6f6539](https://github.com/guarapiche-labs/ledge-rs/commit/c6f6539bdd1a3ebc383fbfc58a0c905a9af89b86))
* **core:** garbage collection of data objects and staging tokens ([74a156b](https://github.com/guarapiche-labs/ledge-rs/commit/74a156b221c688bc8e5604bc34dec0eb04c43eee))
* **core:** LocalStore with CAS, ref expressions, id prefixes, reset/reset_hard/revert, object options ([88d3418](https://github.com/guarapiche-labs/ledge-rs/commit/88d3418f27c20a47c18bb34afc60d98aa5b002fb))
* **core:** prototype data model — prolly tree, staging and commit protocols ([6b2f3f6](https://github.com/guarapiche-labs/ledge-rs/commit/6b2f3f6d84cebb4e47ed133b6a5e85b56c4d6903))
* **deploy:** container image, Helm chart, kind end-to-end test, GHCR publishing ([2d2c73a](https://github.com/guarapiche-labs/ledge-rs/commit/2d2c73a641a144b08ec530d75b64cded881f2a6f))
* filesystem operations — metadata-only copy, move, recursive delete, directory listing ([#106](https://github.com/guarapiche-labs/ledge-rs/issues/106)) ([a49dc94](https://github.com/guarapiche-labs/ledge-rs/commit/a49dc941a82ede3d0ee2b576e3c04b3831023fa7))
* **guardrails:** human-vs-agent commit signing isolation and workflow guardrails ([#186](https://github.com/guarapiche-labs/ledge-rs/issues/186)) ([6b6f72a](https://github.com/guarapiche-labs/ledge-rs/commit/6b6f72a7c5a3466a7a9b18360f6fdaed66b73c1b))
* ledge fsck — integrity checking of refs, commits, trees, staging and data ([#109](https://github.com/guarapiche-labs/ledge-rs/issues/109)) ([4fab8bb](https://github.com/guarapiche-labs/ledge-rs/commit/4fab8bbc2fd902fbb78bfb498f1459f267a698db))
* path history — which commits changed a file or directory (log -- path) ([#116](https://github.com/guarapiche-labs/ledge-rs/issues/116)) ([47f44e0](https://github.com/guarapiche-labs/ledge-rs/commit/47f44e080e5769763601f0942702023dc397fd43))
* **py:** Catalog of repositories (bronze/silver/gold) and a marimo demo ([#15](https://github.com/guarapiche-labs/ledge-rs/issues/15)) ([f7fd1a9](https://github.com/guarapiche-labs/ledge-rs/commit/f7fd1a9c3fc27bbce049db74f728c895af7d423f))
* **py:** fsspec ranged reads pinned to the opened commit; ranged cat_file ([#118](https://github.com/guarapiche-labs/ledge-rs/issues/118)) ([#168](https://github.com/guarapiche-labs/ledge-rs/issues/168)) ([8870fd9](https://github.com/guarapiche-labs/ledge-rs/commit/8870fd95e20340dc36cc8c4af2ea5d1e3e3fb11e))
* **py:** import the Python package as `ledgers` ([02dae44](https://github.com/guarapiche-labs/ledge-rs/commit/02dae44000f5c13112278deae12a6621393fd135))
* **py:** ledge:// fsspec filesystem for pandas, Polars, PyArrow and DuckDB ([#119](https://github.com/guarapiche-labs/ledge-rs/issues/119)) ([abdb3e6](https://github.com/guarapiche-labs/ledge-rs/commit/abdb3e68e0cfe339974897f62535106f789f8da7))
* **py:** ledgers.Repository bindings; Rust&lt;-&gt;Python round trip over S3 in CI ([408451a](https://github.com/guarapiche-labs/ledge-rs/commit/408451aefb99897c9158bfa41579cb2693d84407))
* **python:** stdlib exception bases, native to_pylist, concurrent commit_files, container protocols ([#198](https://github.com/guarapiche-labs/ledge-rs/issues/198)) ([0a20b48](https://github.com/guarapiche-labs/ledge-rs/commit/0a20b4857c76c3fe8474a4e849fbe830d9afa111))
* ranged reads — byte ranges in the Repo API, HTTP Range on objects, Python get(start, end) ([#126](https://github.com/guarapiche-labs/ledge-rs/issues/126)) ([d6a62e7](https://github.com/guarapiche-labs/ledge-rs/commit/d6a62e74b58cf8aaf49dee0c316a8d3d2fbae884))
* row-level diffs in the CLI and Python (ledge diff --rows, repo.diff_rows) ([#117](https://github.com/guarapiche-labs/ledge-rs/issues/117)) ([7b68647](https://github.com/guarapiche-labs/ledge-rs/commit/7b686478176a6b1905e69def744f296928f7ca07))
* **server,chart:** OIDC with in-cluster service-account tokens — CA bundle and discovery token, kind e2e ([#20](https://github.com/guarapiche-labs/ledge-rs/issues/20)) ([#179](https://github.com/guarapiche-labs/ledge-rs/issues/179)) ([6ab8c5e](https://github.com/guarapiche-labs/ledge-rs/commit/6ab8c5e90e2a0f8c592e9c4e8c7dc4b1c058d591))
* **server:** authentication — OIDC bearer tokens, service principals with access keys, admin gating ([18a2731](https://github.com/guarapiche-labs/ledge-rs/commit/18a27313d55b17100c5802a95cfa72a56163d5e0))
* **server:** integrity MACs on service-principal and role-binding records ([#31](https://github.com/guarapiche-labs/ledge-rs/issues/31)) ([#112](https://github.com/guarapiche-labs/ledge-rs/issues/112)) ([b577a7d](https://github.com/guarapiche-labs/ledge-rs/commit/b577a7d22b2767263a8c578621df483c355bb0ac))
* **server:** ledge-server — git-style HTTP API over the core ([2aa9119](https://github.com/guarapiche-labs/ledge-rs/commit/2aa9119f394604970ba5e0e13eefd732579492ba))
* **server:** OpenAPI 3.1 document, generated from code and served at /api/v1/openapi.json ([#87](https://github.com/guarapiche-labs/ledge-rs/issues/87)) ([5703e65](https://github.com/guarapiche-labs/ledge-rs/commit/5703e65a21adc6301fcdfae1f291dcaeef8e5bd1)), refs [#19](https://github.com/guarapiche-labs/ledge-rs/issues/19)
* **server:** RBAC — roles, bindings, enforcement on every route, ledge access ([#79](https://github.com/guarapiche-labs/ledge-rs/issues/79)) ([32fac3f](https://github.com/guarapiche-labs/ledge-rs/commit/32fac3f356b80d470f0ea1383c3476e6343e7c28)), refs [#28](https://github.com/guarapiche-labs/ledge-rs/issues/28)
* **server:** request limits — failed auths per IP, per-principal rate, body sizes ([#45](https://github.com/guarapiche-labs/ledge-rs/issues/45)) ([#222](https://github.com/guarapiche-labs/ledge-rs/issues/222)) ([febbdf4](https://github.com/guarapiche-labs/ledge-rs/commit/febbdf4f818b10f86e5f80074f30aa261e35709e))
* **server:** role bindings for OIDC groups (configurable groups claim) ([#107](https://github.com/guarapiche-labs/ledge-rs/issues/107)) ([c8dbfc0](https://github.com/guarapiche-labs/ledge-rs/commit/c8dbfc01c32b4723ab3086f35a16b964c7ef9e50))
* signed commits — Ed25519 signatures inside commits, keys outside storage (ADR 0009) ([#111](https://github.com/guarapiche-labs/ledge-rs/issues/111)) ([1b27464](https://github.com/guarapiche-labs/ledge-rs/commit/1b27464cd65d95a5623ade29464c4f89bae448d2))
* **ui:** files tree and file view as a query ([#97](https://github.com/guarapiche-labs/ledge-rs/issues/97) PR 2) ([#205](https://github.com/guarapiche-labs/ledge-rs/issues/205)) ([b7861cb](https://github.com/guarapiche-labs/ledge-rs/commit/b7861cb5ef90e7ea93590a0202a2e055e26f3627))
* **ui:** layout v1 frame — app bar with repo/ref switchers and go-to box, repository tabs with SQL Studio, two widths, dense content-sized tables ([#97](https://github.com/guarapiche-labs/ledge-rs/issues/97)) ([#170](https://github.com/guarapiche-labs/ledge-rs/issues/170)) ([e380906](https://github.com/guarapiche-labs/ledge-rs/commit/e380906b15013f22d7975d28872d5f83a81559a7))
* **ui:** layout v1 PRs 3–5 onto main — SQL Studio, Compare, Overview ([#97](https://github.com/guarapiche-labs/ledge-rs/issues/97)) ([#212](https://github.com/guarapiche-labs/ledge-rs/issues/212)) ([bf441a6](https://github.com/guarapiche-labs/ledge-rs/commit/bf441a649021ddb9ee50b760ae2b5ce002a02d36))
* **ui:** web UI (re-land [#16](https://github.com/guarapiche-labs/ledge-rs/issues/16) onto main) ([#18](https://github.com/guarapiche-labs/ledge-rs/issues/18)) ([0999e54](https://github.com/guarapiche-labs/ledge-rs/commit/0999e54eff73aa2f2ff408387ba43937e32e51a9))


### Bug fixes

* **auth:** concurrent bootstrap of the admin principal is idempotent ([e87621f](https://github.com/guarapiche-labs/ledge-rs/commit/e87621f5a987dd3973f9ee93f26853e414f58f12))
* **ci:** release PRs carry the new version into the OpenAPI snapshot; portable tail -n ([#260](https://github.com/guarapiche-labs/ledge-rs/issues/260)) ([#261](https://github.com/guarapiche-labs/ledge-rs/issues/261)) ([35aff2b](https://github.com/guarapiche-labs/ledge-rs/commit/35aff2bc04c1a2301f24a39dd1d7010be2196cf9))
* **ci:** release-please runs without a release PR; document the Actions PR permission ([#257](https://github.com/guarapiche-labs/ledge-rs/issues/257)) ([#258](https://github.com/guarapiche-labs/ledge-rs/issues/258)) ([eb02993](https://github.com/guarapiche-labs/ledge-rs/commit/eb0299382e727c1fe1b6df33a2519146e55c2407))
* **clean-room:** wall lock covers cherry-pick, rebase, merge and am; human-only rule in command position ([#244](https://github.com/guarapiche-labs/ledge-rs/issues/244), [#245](https://github.com/guarapiche-labs/ledge-rs/issues/245)) ([#247](https://github.com/guarapiche-labs/ledge-rs/issues/247)) ([336ac4b](https://github.com/guarapiche-labs/ledge-rs/commit/336ac4bba6c6651d7fbf742d2d2f676fa5b57fe2))
* **cli:** end quietly on a closed pipe instead of panicking ([#249](https://github.com/guarapiche-labs/ledge-rs/issues/249)) ([#290](https://github.com/guarapiche-labs/ledge-rs/issues/290)) ([ab557ec](https://github.com/guarapiche-labs/ledge-rs/commit/ab557ec529db70068518584959006c616cefb8e4))
* **client:** cache the bearer token file; re-read it on a 401 ([#220](https://github.com/guarapiche-labs/ledge-rs/issues/220)) ([#292](https://github.com/guarapiche-labs/ledge-rs/issues/292)) ([6e61870](https://github.com/guarapiche-labs/ledge-rs/commit/6e618709f7eec3d162f1c703dd510db2aa90159f))
* **client:** errors from the server no longer repeat their wording ([#120](https://github.com/guarapiche-labs/ledge-rs/issues/120)) ([c98f6dc](https://github.com/guarapiche-labs/ledge-rs/commit/c98f6dc4b643ad59b0f85344402cb291963ebed0))
* **core,client:** canonicalize commit author and enforce typed Commit deserialization ([#161](https://github.com/guarapiche-labs/ledge-rs/issues/161)) ([9bf8519](https://github.com/guarapiche-labs/ledge-rs/commit/9bf8519b1352a29b44f4f082f1b449b864dcebff)), refs [#145](https://github.com/guarapiche-labs/ledge-rs/issues/145)
* **core,server,ui:** replace recursive glob matching with shared linear-time matcher ([#160](https://github.com/guarapiche-labs/ledge-rs/issues/160)) ([c7a39cd](https://github.com/guarapiche-labs/ledge-rs/commit/c7a39cd93bcd476c11a76dc2678ffe13aa45a6f9)), refs [#144](https://github.com/guarapiche-labs/ledge-rs/issues/144)
* **core:** drop stale catalog handles of deleted or recreated repositories ([#196](https://github.com/guarapiche-labs/ledge-rs/issues/196)) ([9d48dd9](https://github.com/guarapiche-labs/ledge-rs/commit/9d48dd97c707c952ef6f7f0784f10b7ba065f465)), refs [#187](https://github.com/guarapiche-labs/ledge-rs/issues/187)
* **core:** jittered backoff in commit's seal and rebase loops ([fe59c36](https://github.com/guarapiche-labs/ledge-rs/commit/fe59c36e3b4053af87035446e2de6059f2386af7))
* **core:** retire commits whose data GC deleted; refuse them as refs ([#262](https://github.com/guarapiche-labs/ledge-rs/issues/262)) ([#280](https://github.com/guarapiche-labs/ledge-rs/issues/280)) ([137864d](https://github.com/guarapiche-labs/ledge-rs/commit/137864d32e65015b1ccef18a7f6af2cc00324894))
* **deploy:** image license label is MIT OR Apache-2.0 ([#77](https://github.com/guarapiche-labs/ledge-rs/issues/77)) ([7899774](https://github.com/guarapiche-labs/ledge-rs/commit/789977434e063f13cad9bb159fe7956d5cebbf56)), refs [#22](https://github.com/guarapiche-labs/ledge-rs/issues/22)
* **deploy:** numeric image user so Kubernetes can verify runAsNonRoot ([64aa2d8](https://github.com/guarapiche-labs/ledge-rs/commit/64aa2d823120d5f043df069ac881a1fe8a1845a4))
* **docker:** keep rust-toolchain.toml out of the image build (arm64 publish failed) ([#122](https://github.com/guarapiche-labs/ledge-rs/issues/122)) ([f73bd1c](https://github.com/guarapiche-labs/ledge-rs/commit/f73bd1c7487395f1164c0cd0f0b25f83390e0037))
* **e2e:** no curl | grep -q under pipefail (flaky exit 23 in the metrics step) ([#96](https://github.com/guarapiche-labs/ledge-rs/issues/96)) ([a1e65b7](https://github.com/guarapiche-labs/ledge-rs/commit/a1e65b7c72b7dcfbfa3ffb41580f244d2d17d752)), refs [#95](https://github.com/guarapiche-labs/ledge-rs/issues/95)
* **gc:** token grace counts from death; list candidates before reading refs; incremental marking ([d879c51](https://github.com/guarapiche-labs/ledge-rs/commit/d879c5126c606a215bf4f1b7f9ced573f3aa37fa))
* **py:** avoid underscore-prefixed pymodule fn (clippy 1.100) ([4c57bf0](https://github.com/guarapiche-labs/ledge-rs/commit/4c57bf0bff48b23dd436215bfcc714d125a4dde1))
* **python:** Rows.to_pylist() is linear on dictionary-encoded columns ([#284](https://github.com/guarapiche-labs/ledge-rs/issues/284)) ([#289](https://github.com/guarapiche-labs/ledge-rs/issues/289)) ([dea6f75](https://github.com/guarapiche-labs/ledge-rs/commit/dea6f756efa88bfd587aab5173e93b184deb33f9))
* **server:** a limited address still gets cheap auth checks; IPv6 per /64; amortised eviction ([#283](https://github.com/guarapiche-labs/ledge-rs/issues/283)) ([#294](https://github.com/guarapiche-labs/ledge-rs/issues/294)) ([29a177c](https://github.com/guarapiche-labs/ledge-rs/commit/29a177c6d514fc3dc39e2072b2f4d3a37bf18e27))
* **server:** single-flight OIDC key refresh per issuer, and async token reads ([#197](https://github.com/guarapiche-labs/ledge-rs/issues/197)) ([3791237](https://github.com/guarapiche-labs/ledge-rs/commit/37912372fc53ec7ba889baeecfa01ca52a2169cf)), refs [#188](https://github.com/guarapiche-labs/ledge-rs/issues/188)
* **server:** TCP_NODELAY on accepted connections — small responses stalled ~40 ms ([#134](https://github.com/guarapiche-labs/ledge-rs/issues/134)) ([07b93e0](https://github.com/guarapiche-labs/ledge-rs/commit/07b93e06efc9b18355526fbece25df9f74c7d8e2))
* **ui:** bound diffs, queries and previews (32 MiB per request, deadlines, line caps) ([#282](https://github.com/guarapiche-labs/ledge-rs/issues/282)) ([#293](https://github.com/guarapiche-labs/ledge-rs/issues/293)) ([6785c0e](https://github.com/guarapiche-labs/ledge-rs/commit/6785c0e2a5b837fa625b07b58114c762b15e2132))
* **ui:** extract SQL tables from AST, surface collisions, and bound catalog scan ([#162](https://github.com/guarapiche-labs/ledge-rs/issues/162)) ([4a21fe6](https://github.com/guarapiche-labs/ledge-rs/commit/4a21fe6bafa75411106dd0e445c2579229264342)), refs [#147](https://github.com/guarapiche-labs/ledge-rs/issues/147)
* **ui:** fail the page on storage errors instead of rendering a made-up diff ([#199](https://github.com/guarapiche-labs/ledge-rs/issues/199)) ([e5233eb](https://github.com/guarapiche-labs/ledge-rs/commit/e5233ebdf54a2afcd6cb36fe179b25dbd31501ea)), refs [#190](https://github.com/guarapiche-labs/ledge-rs/issues/190)


### Documentation

* add December 2026 architectural review and v0.1 revision ([#152](https://github.com/guarapiche-labs/ledge-rs/issues/152)) ([74f13d7](https://github.com/guarapiche-labs/ledge-rs/commit/74f13d7337a50ec186fed32e70a39b5d4dde4384))
* **adr,design:** 3-tier ADR policy, ADR 0009/0010, and design 0011–0013 updates ([#157](https://github.com/guarapiche-labs/ledge-rs/issues/157)) ([097716b](https://github.com/guarapiche-labs/ledge-rs/commit/097716b69d55eae727e52483602650a56b66fb76))
* **adr:** 0007 accepted ([7165458](https://github.com/guarapiche-labs/ledge-rs/commit/7165458a68cc8bc0dca0740c0f40e9ed8b72c228))
* **adr:** 0008 RBAC — four fixed roles, global or repository scope ([#78](https://github.com/guarapiche-labs/ledge-rs/issues/78)) ([5ff4ed4](https://github.com/guarapiche-labs/ledge-rs/commit/5ff4ed49c1327978f52251eb205b7dac0130089f)), refs [#27](https://github.com/guarapiche-labs/ledge-rs/issues/27)
* **adr:** accepted on approval by gfvioli ([#165](https://github.com/guarapiche-labs/ledge-rs/issues/165)) ([4759065](https://github.com/guarapiche-labs/ledge-rs/commit/47590651554e7bf16b5712d90b0c57f245231aea))
* amend craftsmanship audit with [#45](https://github.com/guarapiche-labs/ledge-rs/issues/45) review notes (RC-10, RC-11) ([#225](https://github.com/guarapiche-labs/ledge-rs/issues/225)) ([4b3f044](https://github.com/guarapiche-labs/ledge-rs/commit/4b3f044ae0c5fe0d14b2e261a1c3394191e2fc8d))
* backlog moves to GitHub Issues; issue templates; self-assign workflow ([#75](https://github.com/guarapiche-labs/ledge-rs/issues/75)) ([52c8493](https://github.com/guarapiche-labs/ledge-rs/commit/52c8493cf30d15af188b60796c36d0bbea80a500))
* backup and restore guide — what to copy, in which order, restore runbooks, verification ([#128](https://github.com/guarapiche-labs/ledge-rs/issues/128)) ([2714d60](https://github.com/guarapiche-labs/ledge-rs/commit/2714d603a2370ffbca98a0ac98988e48bab7be1c))
* beta status, roadmap and PyPI metadata for the public v0.1 ([#215](https://github.com/guarapiche-labs/ledge-rs/issues/215)) ([87ad33c](https://github.com/guarapiche-labs/ledge-rs/commit/87ad33cb4502e2b1d00ea8beff7803e7b5cf9a00))
* code-of-conduct contact is [@gfvioli](https://github.com/gfvioli) (going-public checklist) ([#246](https://github.com/guarapiche-labs/ledge-rs/issues/246)) ([e1f4eb5](https://github.com/guarapiche-labs/ledge-rs/commit/e1f4eb5babfce64a64f2fef6bd5668c1aaaf7513))
* consistency guarantees and limits ([#263](https://github.com/guarapiche-labs/ledge-rs/issues/263)) ([#277](https://github.com/guarapiche-labs/ledge-rs/issues/277)) ([d57fd6f](https://github.com/guarapiche-labs/ledge-rs/commit/d57fd6fd104b1d01ffcd7390e187b5a01387420e))
* **design:** 0002 — admin-only identity creation; large-object approach decided, presigned timing open ([cf88bbd](https://github.com/guarapiche-labs/ledge-rs/commit/cf88bbd24627a57a9b95acf5cb661f6475fd7f48))
* **design:** 0002 — service principals with access keys, author/committer, branch protection, large-object options, verified cost table ([87f9327](https://github.com/guarapiche-labs/ledge-rs/commit/87f932796a50afdfd7bbba98a9a71a46567174ad))
* **design:** 0002 service — git-style HTTP API, OIDC, clients, k8s packaging ([0bf908d](https://github.com/guarapiche-labs/ledge-rs/commit/0bf908da8f3d05967f5bbd98f916e2daee5f764c))
* **design:** 0014 request limits — rate limiting and body sizes ([#45](https://github.com/guarapiche-labs/ledge-rs/issues/45)) ([#219](https://github.com/guarapiche-labs/ledge-rs/issues/219)) ([13814a8](https://github.com/guarapiche-labs/ledge-rs/commit/13814a8fa5ac3a6b5b814fde19cdc1df92beb1ef))
* **design:** 0016 collected commits, so no branch can point at data GC deleted ([#262](https://github.com/guarapiche-labs/ledge-rs/issues/262)) ([#278](https://github.com/guarapiche-labs/ledge-rs/issues/278)) ([134c373](https://github.com/guarapiche-labs/ledge-rs/commit/134c373c7462f8c880e4feeebdc357076cd24656))
* **design:** audit log — ref events from core, request and admin events, hash-chained batches ([#31](https://github.com/guarapiche-labs/ledge-rs/issues/31), [#108](https://github.com/guarapiche-labs/ledge-rs/issues/108)); draft for review ([#127](https://github.com/guarapiche-labs/ledge-rs/issues/127)) ([7b35766](https://github.com/guarapiche-labs/ledge-rs/commit/7b357669fd736774ca8e50ebb9f47dfa185eaace))
* **design:** audit log accepted with Gian's answers — both sinks in v0.1, reads and small-commit paths logged, crash window disclosed, no database (0012) ([#176](https://github.com/guarapiche-labs/ledge-rs/issues/176)) ([4bdfb09](https://github.com/guarapiche-labs/ledge-rs/commit/4bdfb0977a035b05619709b3bad7869762d73bbf))
* **design:** core data model note 0001, findings report; ci: RustFS S3 integration job ([74d5873](https://github.com/guarapiche-labs/ledge-rs/commit/74d5873aeee075735668607ba8f70e4a4ffca99e))
* **design:** ledge login — OIDC device flow and token cache ([#44](https://github.com/guarapiche-labs/ledge-rs/issues/44)); draft for review ([#133](https://github.com/guarapiche-labs/ledge-rs/issues/133)) ([d467262](https://github.com/guarapiche-labs/ledge-rs/commit/d4672622f4e9de70f39834066f185a32c6b58d21))
* **design:** storage protection (0004) and RBAC plan (0005) ([#17](https://github.com/guarapiche-labs/ledge-rs/issues/17)) ([0ea0b24](https://github.com/guarapiche-labs/ledge-rs/commit/0ea0b243777df29fb8fc30c9aea6a16c8e8e0e03))
* **design:** UI layout v1 accepted as proposed ([#97](https://github.com/guarapiche-labs/ledge-rs/issues/97)) ([#140](https://github.com/guarapiche-labs/ledge-rs/issues/140)) ([6a0e59e](https://github.com/guarapiche-labs/ledge-rs/commit/6a0e59e4c269631c7994ed38b87e6b29595829c7))
* **design:** UI layout v1 proposal — header with repo/ref switchers, tabs, split views, content-sized tables ([#97](https://github.com/guarapiche-labs/ledge-rs/issues/97)) ([#121](https://github.com/guarapiche-labs/ledge-rs/issues/121)) ([317760c](https://github.com/guarapiche-labs/ledge-rs/commit/317760ca5c93af4aa9a8e6b811cc9095d289f707))
* **design:** zero-copy import of existing objects — draft for review ([#100](https://github.com/guarapiche-labs/ledge-rs/issues/100)) ([#125](https://github.com/guarapiche-labs/ledge-rs/issues/125)) ([f2cdc7e](https://github.com/guarapiche-labs/ledge-rs/commit/f2cdc7ef915997baae217fab5945dd09f9c604ec))
* documentation site with Zensical and mkdocstrings on GitHub Pages ([#71](https://github.com/guarapiche-labs/ledge-rs/issues/71)) ([#226](https://github.com/guarapiche-labs/ledge-rs/issues/226)) ([50d45ec](https://github.com/guarapiche-labs/ledge-rs/commit/50d45ec88110c0468453de1d781796b2bec90d42))
* going-public checklist: GHCR package visibility and the release PR ([#252](https://github.com/guarapiche-labs/ledge-rs/issues/252)) ([131d6af](https://github.com/guarapiche-labs/ledge-rs/commit/131d6af65c71ce7e9348b63d0084e00e0eb9e30c))
* ledge-rs is public: going-public checklist, status and AGENTS.md ([#254](https://github.com/guarapiche-labs/ledge-rs/issues/254)) ([e8afee9](https://github.com/guarapiche-labs/ledge-rs/commit/e8afee919b0fb86f127a1bca2d2aabc8f9d0471f))
* newcomer read-through fixes and an up-to-date going-public checklist ([#251](https://github.com/guarapiche-labs/ledge-rs/issues/251)) ([19df842](https://github.com/guarapiche-labs/ledge-rs/commit/19df842caad36525803028f7509dc11b73cb5cab))
* post-session-5 architectural review and revised v0.1 blueprint ([#183](https://github.com/guarapiche-labs/ledge-rs/issues/183)) ([ba0eb1d](https://github.com/guarapiche-labs/ledge-rs/commit/ba0eb1d2661a083523edaa9fc19db09440e2cd6a))
* pre-release audit before v0.1.0 ([#200](https://github.com/guarapiche-labs/ledge-rs/issues/200)) ([#288](https://github.com/guarapiche-labs/ledge-rs/issues/288)) ([bed01fa](https://github.com/guarapiche-labs/ledge-rs/commit/bed01fa8a3b7cf8c30e37821f68a9b21e07c427e))
* Python and Rust client quick starts, run in CI; README status and roadmap ([#23](https://github.com/guarapiche-labs/ledge-rs/issues/23)) ([#173](https://github.com/guarapiche-labs/ledge-rs/issues/173)) ([cd4af80](https://github.com/guarapiche-labs/ledge-rs/commit/cd4af80262dd48fe8df33b45ee4bf1b7889d9d98))
* quickstart, and Python dependency management (demo extra, dev group, uv.lock) ([#90](https://github.com/guarapiche-labs/ledge-rs/issues/90)) ([f274cfe](https://github.com/guarapiche-labs/ledge-rs/commit/f274cfeb7e38e55a3951eadd4f88c262edc07fcb))
* record decisions — ADRs 0004-0006 accepted, clean-branch merges only, black-box pre-1.87 only ([1396d63](https://github.com/guarapiche-labs/ledge-rs/commit/1396d630254a5ed92e2d529f6e7dd6467692a4f9))
* roadmap after the distributed-systems review and going public ([#276](https://github.com/guarapiche-labs/ledge-rs/issues/276)) ([390fb55](https://github.com/guarapiche-labs/ledge-rs/commit/390fb5536ace5eea1332a6ecdc7a0ece1bd1b829))
* Rust and Python code quality and craftsmanship audit ([#184](https://github.com/guarapiche-labs/ledge-rs/issues/184)) ([8ca5ca3](https://github.com/guarapiche-labs/ledge-rs/commit/8ca5ca3527f88a6ae9481673cd13fc9fd3abe6b8))
* securing the storage — isolation and recovery how-to (AWS), Azure preview ([#82](https://github.com/guarapiche-labs/ledge-rs/issues/82)) ([e301d6b](https://github.com/guarapiche-labs/ledge-rs/commit/e301d6b7a5cc92222ef97aad417fe4132b9d08c8)), refs [#33](https://github.com/guarapiche-labs/ledge-rs/issues/33)
* SECURITY.md, code of conduct, CODEOWNERS, CONTRIBUTING setup and checks, PR template polish ([#70](https://github.com/guarapiche-labs/ledge-rs/issues/70)) ([#172](https://github.com/guarapiche-labs/ledge-rs/issues/172)) ([40d01fb](https://github.com/guarapiche-labs/ledge-rs/commit/40d01fb58289729d762d625551ba14957a29a180))
* separate evergreen rules, concise status snapshot, and session logs ([#158](https://github.com/guarapiche-labs/ledge-rs/issues/158)) ([f1e8bcd](https://github.com/guarapiche-labs/ledge-rs/commit/f1e8bcd0ac2ad12ae44c067e432432069e8047b5)), refs [#151](https://github.com/guarapiche-labs/ledge-rs/issues/151)
* session 5 close — status, tracker, design statuses, AGENTS invariants, handover ([#181](https://github.com/guarapiche-labs/ledge-rs/issues/181)) ([ba4cb58](https://github.com/guarapiche-labs/ledge-rs/commit/ba4cb589018ff3bdb7f56df587bb754b128b215e))
* session 5 plan — Wave 2 tracker, file-view queries and SQL Studio (design 0003) ([#166](https://github.com/guarapiche-labs/ledge-rs/issues/166)) ([32ac251](https://github.com/guarapiche-labs/ledge-rs/commit/32ac2516dd094938865201cb5e32e1ecddf3ca7e))
* session 6 log, Wave 5A status and the release-cadence decisions ([#201](https://github.com/guarapiche-labs/ledge-rs/issues/201)) ([d7dd4e2](https://github.com/guarapiche-labs/ledge-rs/commit/d7dd4e2a95d6a884af12a83cabb6bb06a0a9f69b))
* session 7 log, status and trackers for [#204](https://github.com/guarapiche-labs/ledge-rs/issues/204)–[#208](https://github.com/guarapiche-labs/ledge-rs/issues/208), screenshot gotchas ([#211](https://github.com/guarapiche-labs/ledge-rs/issues/211)) ([b92e93a](https://github.com/guarapiche-labs/ledge-rs/commit/b92e93af293aaa1e3f782e2353b3c7078515bb97))
* session 8 log and status ([#212](https://github.com/guarapiche-labs/ledge-rs/issues/212)–[#227](https://github.com/guarapiche-labs/ledge-rs/issues/227)) ([#230](https://github.com/guarapiche-labs/ledge-rs/issues/230)) ([5668f2c](https://github.com/guarapiche-labs/ledge-rs/commit/5668f2c8816163aa42598ccc66436b67e71347b3))
* **sessions:** archive Session 4 log and mark AR-04 complete ([#164](https://github.com/guarapiche-labs/ledge-rs/issues/164)) ([e70d1a7](https://github.com/guarapiche-labs/ledge-rs/commit/e70d1a77890709aa23a0185edd5a8bfa1a2b1bd9))
* **sessions:** session 5 log; tracker AR-03 done, AR-05 in review ([#175](https://github.com/guarapiche-labs/ledge-rs/issues/175)) ([9ff651a](https://github.com/guarapiche-labs/ledge-rs/commit/9ff651aa87776fcaeb69f20561fa6200f6c78575))
* status at the end of session 9 (handover) ([#281](https://github.com/guarapiche-labs/ledge-rs/issues/281)) ([b6c2623](https://github.com/guarapiche-labs/ledge-rs/commit/b6c262310a7062c326796bd243e1646f4592aed1))
* status.md — state, decisions, working rules, next-session plan, backlog and roadmap ([#14](https://github.com/guarapiche-labs/ledge-rs/issues/14)) ([177d737](https://github.com/guarapiche-labs/ledge-rs/commit/177d73777e8f58d0631c00652c8519100c26bb8b))
* **status:** close session 3 — all PRs merged, first image published, signing and CI process, updated queue ([#143](https://github.com/guarapiche-labs/ledge-rs/issues/143)) ([625d5af](https://github.com/guarapiche-labs/ledge-rs/commit/625d5af70cd97b1f1b0bcd640b0e41fd469c706c))
* **status:** end of session 2 — RBAC, storage guide, CI fixes, OpenAPI; board conventions ([#88](https://github.com/guarapiche-labs/ledge-rs/issues/88)) ([c74c795](https://github.com/guarapiche-labs/ledge-rs/commit/c74c795e29bb429183a3531034f505ddceb9b454))
* **status:** RBAC and storage protection move to v0.1; planning board ([#76](https://github.com/guarapiche-labs/ledge-rs/issues/76)) ([fe7a005](https://github.com/guarapiche-labs/ledge-rs/commit/fe7a0050573a5aea3c990f811cb0d5100ff6b3b6))
* **status:** session 3 (overnight) — PR table, findings, decisions waiting for Gian, updated work queue ([#131](https://github.com/guarapiche-labs/ledge-rs/issues/131)) ([d7f4e96](https://github.com/guarapiche-labs/ledge-rs/commit/d7f4e96f1cbf37f79247c8a040d827d5edcdcc93))
* **status:** work queue for the context restart; scripts/board.py ([#103](https://github.com/guarapiche-labs/ledge-rs/issues/103)) ([5e6b380](https://github.com/guarapiche-labs/ledge-rs/commit/5e6b38027113e39f0afed8aabcfc8468bf6ec2d3))
* storage isolation levels — dedicated account, container/bucket, or prefix ([#92](https://github.com/guarapiche-labs/ledge-rs/issues/92)) ([acc9c11](https://github.com/guarapiche-labs/ledge-rs/commit/acc9c11d7091c00cb62c27e9e4f504f4a5476910)), refs [#91](https://github.com/guarapiche-labs/ledge-rs/issues/91)
* update architecture review tracker for Wave 1 and finalize ADR 0009 amendment ([#163](https://github.com/guarapiche-labs/ledge-rs/issues/163)) ([e29d57d](https://github.com/guarapiche-labs/ledge-rs/commit/e29d57d3d478df62de8f632952808dade3771a22))
* when to write an ADR vs update a design note ([#94](https://github.com/guarapiche-labs/ledge-rs/issues/94)) ([8281b13](https://github.com/guarapiche-labs/ledge-rs/commit/8281b136f5ee917259507b7c69b32206598f11a0))
