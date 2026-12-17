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
