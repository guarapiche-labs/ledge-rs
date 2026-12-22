# 0003: `ledge-rs-*` naming

- **Status:** Accepted
- **Date:** 2026-12-17

## Context

`ledge` is taken on crates.io (a 2018 time-tracking CLI) and on PyPI. `ledge-core` is also taken on crates.io.

## Decision

| Artifact | Name |
| --- | --- |
| Core crate | `ledge-rs-core` |
| CLI crate / binary | `ledge-rs-cli` / `ledge` |
| Python bindings crate | `ledge-rs-py` (not published to crates.io) |
| PyPI wheel / import | `ledge-rs` / `ledgers` |
| Dagster integration (later) | `dagster-ledge` |

On 2026-12-17, `ledge-rs`, `ledge-rs-core`, `ledge-rs-cli` and `ledge-rs-py` were all free on crates.io, and `ledge-rs` and `dagster-ledge` were free on PyPI. A facade crate called `ledge-rs` may be published later to reserve the name and re-export the core.

## Amendment (2026-12-17): Python import name `ledgers`

The import name is `ledgers` (`import ledgers`), which reads as "ledge-rs" and is shorter. The distribution stays `ledge-rs`.

The PyPI project `ledgers` exists: one empty placeholder release (0.1.0, 2026-02-09, summary "Add your description here") that installs a `ledgers` module. The two packages would only clash if both were installed in the same environment. Since the project is an abandoned placeholder, we may request a transfer under [PEP 541](https://peps.python.org/pep-0541/); if granted, the distribution can be renamed to `ledgers` as well.

## Consequences

The Rust import path is `ledge_rs_core`. This is consistent, but long; the facade crate would shorten it.

## Amendment (2026-12-22, gfvioli; #248): the PyPI distribution is `ledge-rs-py`

**Context.** PyPI refused `ledge-rs` as too similar to an existing project. Its typosquatting check compares *ultranormalized* names: it removes `.`, `_` and `-`, maps `l`/`i` to `1` and `o` to `0`, then lowercases. `ledge-rs` and the existing placeholder project `ledgers` (see the amendment above) both become `1edgers`, so PyPI will never accept `ledge-rs` while `ledgers` exists.

**Decision.** The PyPI distribution is **`ledge-rs-py`**, the same name as the bindings crate in the table above, so it stays in the `ledge-rs-*` family. Users run `pip install ledge-rs-py`, with the extras `ledge-rs-py[fsspec]` and `ledge-rs-py[demo]`. The import name is unchanged: `import ledgers`. On 2026-12-22, neither `ledge-rs-py` nor its obvious variants (`ledgerspy`, `ledgers-py`, `ledgers_py`) existed on PyPI, and Gian's pending publisher for `ledge-rs-py` was accepted.

**Consequences.** The crates.io names are unchanged. A transfer of `ledgers` (PEP 541, or by asking its owner) is still worth pursuing. If it succeeds, `ledgers` could become the distribution name too, so it would match the import exactly.
