"""Lazy Parquet scans for Polars and DuckDB over direct-read URLs (#412)."""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import ledgers

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    import polars as pl


def _try_direct_urls(
    repo: ledgers.Repository,
    read_ref: str,
    paths: list[str],
    *,
    plain: bool,
    expected_commit: str | None = None,
) -> list[str] | None:
    mode = repo._direct_mode()  # type: ignore[attr-defined]
    if mode == "never":
        if plain:
            raise ledgers.LedgeError(
                "direct-reads-unavailable: direct reads disabled on this client (direct='never')"
            )
        return None
    try:
        locs = repo.locations(read_ref, paths, plain=plain)
    except ledgers.LedgeError as exc:
        if (
            not str(exc).startswith("direct-reads-unavailable:")
            or plain
            or mode == "always"
        ):
            raise
        return None
    if expected_commit is not None and locs.commit != expected_commit:
        raise ledgers.ConcurrentUpdateError(
            f"reference moved while resolving direct reads: expected {expected_commit}, got {locs.commit}"
        )
    if locs.missing:
        raise ledgers.NotFoundError(
            f"missing parquet files at {read_ref}: {locs.missing}"
        )
    return [f.url for f in locs.files]


def scan_parquet(
    repo: ledgers.Repository,
    reference: str,
    path_or_prefix: str,
    *,
    plain: bool = False,
    storage_options: Mapping[str, Any] | None = None,
) -> pl.LazyFrame:
    """Return a lazy Polars scan over one Parquet file or a prefix."""
    try:
        import polars as pl
    except ImportError as exc:
        raise ImportError("scan_parquet requires polars (pip install polars)") from exc

    commit, paths, has_staged = repo._parquet_targets(reference, path_or_prefix)  # type: ignore[attr-defined]
    read_ref = reference if has_staged else commit
    expected_commit = None if has_staged else commit
    urls = _try_direct_urls(
        repo, read_ref, paths, plain=plain, expected_commit=expected_commit
    )
    if urls is not None:
        kwargs: dict[str, Any] = {
            "glob": False,
            "hive_partitioning": False,
        }
        if storage_options is not None:
            kwargs["storage_options"] = dict(storage_options)
        return pl.scan_parquet(urls, **kwargs)

    from polars.io.plugins import register_io_source

    cached_schema: list[pl.Schema] = []

    def get_schema() -> pl.Schema:
        if not cached_schema:
            reader = repo._open_parquet_stream(read_ref, [paths[0]], limit=0)  # type: ignore[attr-defined]
            cached_schema.append(pl.DataFrame(reader).schema)  # type: ignore[arg-type]
        return cached_schema[0]

    def io_source(
        with_columns: list[str] | None,
        predicate: pl.Expr | None,
        n_rows: int | None,
        batch_size: int | None,
    ) -> Iterator[pl.DataFrame]:
        del batch_size
        if n_rows == 0:
            return
        empty_projection = False
        cols = with_columns
        if with_columns is not None and len(with_columns) == 0:
            schema_names = list(get_schema().names())
            if schema_names:
                cols = [schema_names[0]]
                empty_projection = True
            else:
                cols = None
        # Per Polars register_io_source contract, n_rows applies before predicate.
        reader = repo._open_parquet_stream(read_ref, paths, columns=cols, limit=n_rows)  # type: ignore[attr-defined]
        while (batch := reader._next_batch()) is not None:
            df = pl.DataFrame(batch)  # type: ignore[arg-type]
            if predicate is not None:
                df = df.filter(predicate)
            if empty_projection:
                df = df.select([])
            if df.height > 0:
                yield df

    return register_io_source(
        io_source,
        schema=get_schema,
        explain_name="ledgers",
        explain_detail=f"{read_ref[:12]}:{path_or_prefix}",
    )


def scan_duckdb(
    repo: ledgers.Repository,
    reference: str,
    path_or_prefix: str,
    *,
    connection: Any | None = None,
    plain: bool = False,
) -> Any:
    """Return a lazy DuckDB relation over one Parquet file or a prefix."""
    try:
        import duckdb
    except ImportError as exc:
        raise ImportError("scan_duckdb requires duckdb (pip install duckdb)") from exc

    con = duckdb if connection is None else connection
    commit, paths, has_staged = repo._parquet_targets(reference, path_or_prefix)  # type: ignore[attr-defined]
    read_ref = reference if has_staged else commit
    expected_commit = None if has_staged else commit
    urls = _try_direct_urls(
        repo, read_ref, paths, plain=plain, expected_commit=expected_commit
    )
    if urls is not None:
        return con.read_parquet(urls)

    return con.from_arrow(repo._open_parquet_stream(read_ref, paths))  # type: ignore[attr-defined]
