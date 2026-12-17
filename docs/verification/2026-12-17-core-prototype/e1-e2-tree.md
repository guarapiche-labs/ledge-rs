# Raw output: e1-e2-tree

Generated 2026-12-17 on the design/core-data-model branch. See ../2026-12-17-core-prototype.md for interpretation.


### leaf_target=128, inner_target=128: 1000000 entries -> 7928 nodes, 159.0 MiB metadata, built in 0.8s (167 B/entry)

| change | k | nodes written | KiB written | commit ms | diff GETs (cold) | diff KiB read | diff ms | fixed-size baseline: leaves rewritten |
|---|---|---|---|---|---|---|---|---|
| update random | 1 | 4 | 99 | 4 | 70 | 844 | 11 | 1 |
| update random | 100 | 139 | 4611 | 19 | 301 | 9330 | 50 | 98 |
| update random | 10000 | 4491 | 131548 | 712 | 8982 | 263097 | 1763 | 5726 |
| insert random | 1 | 4 | 54 | 11 | 70 | 769 | 4 | 5063 |
| insert random | 100 | 135 | 4644 | 25 | 298 | 9408 | 57 | 7687 |
| append new partition | 100 | 7 | 71 | 4 | 73 | 759 | 5 | 1564 |
| append new partition | 10000 | 94 | 1659 | 14 | 160 | 2356 | 13 | 6329 |
| delete random | 100 | 144 | 4712 | 24 | 310 | 9525 | 59 | 7671 |

History independence (50k entries, 20 shuffled batches vs one build): same root ✅

### leaf_target=512, inner_target=128: 1000000 entries -> 1993 nodes, 158.5 MiB metadata, built in 0.5s (166 B/entry)

| change | k | nodes written | KiB written | commit ms | diff GETs (cold) | diff KiB read | diff ms | fixed-size baseline: leaves rewritten |
|---|---|---|---|---|---|---|---|---|
| update random | 1 | 3 | 109 | 1 | 18 | 350 | 7 | 1 |
| update random | 100 | 111 | 16238 | 54 | 222 | 32476 | 175 | 99 |
| update random | 10000 | 1679 | 158240 | 694 | 3358 | 316480 | 2070 | 1942 |
| insert random | 1 | 3 | 78 | 9 | 18 | 317 | 2 | 859 |
| insert random | 100 | 112 | 15527 | 56 | 223 | 31035 | 167 | 1937 |
| append new partition | 100 | 3 | 68 | 1 | 18 | 272 | 4 | 1466 |
| append new partition | 10000 | 21 | 1792 | 10 | 36 | 2094 | 10 | 1778 |
| delete random | 100 | 111 | 16109 | 57 | 222 | 32234 | 174 | 1946 |

History independence (50k entries, 20 shuffled batches vs one build): same root ✅

### leaf_target=2048, inner_target=128: 1000000 entries -> 527 nodes, 158.3 MiB metadata, built in 0.5s (166 B/entry)

| change | k | nodes written | KiB written | commit ms | diff GETs (cold) | diff KiB read | diff ms | fixed-size baseline: leaves rewritten |
|---|---|---|---|---|---|---|---|---|
| update random | 1 | 3 | 214 | 1 | 10 | 472 | 8 | 1 |
| update random | 100 | 88 | 46470 | 151 | 176 | 92939 | 533 | 89 |
| update random | 10000 | 492 | 161549 | 651 | 984 | 323098 | 2051 | 489 |
| insert random | 1 | 3 | 103 | 8 | 10 | 235 | 2 | 4 |
| insert random | 100 | 89 | 52060 | 174 | 178 | 104102 | 613 | 486 |
| append new partition | 100 | 3 | 720 | 3 | 10 | 1454 | 15 | 404 |
| append new partition | 10000 | 10 | 2182 | 10 | 17 | 2778 | 15 | 226 |
| delete random | 100 | 88 | 49314 | 165 | 176 | 98643 | 578 | 484 |

History independence (50k entries, 20 shuffled batches vs one build): same root ✅
