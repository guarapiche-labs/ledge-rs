# Raw output: e4-e7-s3-rustfs

Generated 2026-12-17 on the design/core-data-model branch. See ../2026-12-17-core-prototype.md for interpretation.


## E4: per-operation latency and requests (RustFS, local, sequential)

| operation | n | p50 ms | p95 ms | GET/op | PUT/op | LIST/op |
|---|---|---|---|---|---|---|
| put 1 KiB (data + staging + 2 ref reads) | 100 | 2.4 | 4.1 | 2.0 | 2.0 | 0.0 |
| stat, path staged | 50 | 0.7 | 3.4 | 2.0 | 0.0 | 0.0 |
| commit 100 staged | 1 | 53.5 | 53.5 | 102.0 | 6.0 | 1.0 |
| stat, path committed (warm node cache) | 50 | 0.7 | 0.8 | 2.0 | 0.0 | 0.0 |
| get 1 KiB, committed | 50 | 1.1 | 1.2 | 3.0 | 0.0 | 0.0 |
| create branch | 20 | 1.3 | 1.7 | 1.0 | 1.0 | 0.0 |
| commit 10 staged | 1 | 6.5 | 6.5 | 12.0 | 4.0 | 1.0 |
| list 10 committed | 3 | 0.7 | 1.3 | 1.3 | 0.0 | 1.0 |
| commit 100 staged | 1 | 14.2 | 14.2 | 102.0 | 4.0 | 1.0 |
| list 100 committed | 3 | 0.7 | 1.5 | 1.3 | 0.0 | 1.0 |
| commit 1000 staged | 1 | 90.4 | 90.4 | 1002.0 | 7.0 | 1.0 |
| list 1000 committed | 3 | 1.2 | 2.0 | 1.3 | 0.0 | 1.0 |
| commit 5000 staged | 1 | 785.7 | 785.7 | 5002.0 | 9.0 | 5.0 |
| list 5000 committed | 3 | 3.5 | 4.1 | 1.3 | 0.0 | 1.0 |
| merge run branch (100 files) into main | 1 | 4.0 | 4.0 | 4.0 | 2.0 | 1.0 |

## E5: concurrent merges of run branches into main (each run: 50 files; main: 5k files)

| runs merging at once | succeeded | CAS conflicts (retries) | wall s | p50 merge ms | max merge ms | first error | run files on main |
|---|---|---|---|---|---|---|---|
| 1 | 1 | 0 | 0.0 | 5 | 5 | - | 50/50 |
| 4 | 4 | 4 | 0.0 | 22 | 38 | - | 200/200 |
| 8 | 8 | 19 | 0.1 | 64 | 140 | - | 400/400 |
| 16 | 16 | 58 | 0.5 | 152 | 534 | - | 800/800 |
| 32 | 32 | 163 | 1.6 | 336 | 1556 | - | 1600/1600 |

## E6: staging race over S3 (each writer: 50 puts)

| writers | committers | acked | lost | successful commits | CAS conflicts |
|---|---|---|---|---|---|
| 8 | 1 | 400 | 0 | 16 | 0 |
| 8 | 3 | 400 | 0 | 20 | 48 |
| 32 | 3 | 1600 | 0 | 14 | 29 |

## E7: committing N files, staged vs direct (64 concurrent writers)

| path | files | write phase s | commit s | commit requests |
|---|---|---|---|---|
| staged put + commit | 1000 | 0.33 | 0.09 | 1010 |
| upload + commit_changes | 1000 | 0.11 | 0.01 | 8 |
| staged put + commit | 5000 | 1.64 | 0.44 | 5016 |
| upload + commit_changes | 5000 | 0.56 | 0.01 | 10 |
| staged put + commit | 20000 | 6.60 | 3.27 | 20061 |
| upload + commit_changes | 20000 | 2.21 | 0.05 | 40 |
