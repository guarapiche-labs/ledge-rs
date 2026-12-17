# Raw output: e3-staging-race

Generated 2026-12-17 on the design/core-data-model branch. See ../2026-12-17-core-prototype.md for interpretation.

| protocol | committers | seed | acked writes | lost | successful commit() calls | commits on main (incl. initial + final) | commit() errors (ConcurrentUpdate) | PUTs/write (incl. committer) | secs |
|---|---|---|---|---|---|---|---|---|---|
| validated (design) | 1 | 0 | 640 | 0 | 24 | 26 | 0 | 2.44 | 0.6 |
| validated (design) | 1 | 1 | 640 | 0 | 23 | 24 | 0 | 2.37 | 0.6 |
| validated (design) | 1 | 2 | 640 | 0 | 24 | 26 | 0 | 2.42 | 0.6 |
| validated (design) | 1 | 3 | 640 | 0 | 23 | 25 | 0 | 2.38 | 0.6 |
| validated (design) | 1 | 4 | 640 | 0 | 24 | 26 | 0 | 2.40 | 0.6 |
| validated (design) | 3 | 0 | 640 | 0 | 23 | 24 | 0 | 2.55 | 0.7 |
| validated (design) | 3 | 1 | 640 | 0 | 24 | 23 | 0 | 2.59 | 0.7 |
| validated (design) | 3 | 2 | 640 | 0 | 27 | 25 | 0 | 2.64 | 0.7 |
| validated (design) | 3 | 3 | 640 | 0 | 27 | 24 | 0 | 2.62 | 0.7 |
| validated (design) | 3 | 4 | 640 | 0 | 26 | 23 | 0 | 2.61 | 0.6 |
| naive (no re-read) | 1 | 0 | 640 | 1 | 14 | 16 | 0 | 2.09 | 0.4 |
| naive (no re-read) | 1 | 1 | 640 | 3 | 15 | 16 | 0 | 2.09 | 0.4 |
| naive (no re-read) | 1 | 2 | 640 | 0 | 15 | 16 | 0 | 2.09 | 0.4 |
| naive (no re-read) | 1 | 3 | 640 | 2 | 16 | 17 | 0 | 2.10 | 0.4 |
| naive (no re-read) | 1 | 4 | 640 | 0 | 14 | 16 | 0 | 2.09 | 0.4 |
