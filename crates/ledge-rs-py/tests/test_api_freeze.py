"""#189: API details that freeze with the first PyPI release (v0.1.0).

- Errors also subclass the matching standard exceptions.
- `Rows.to_pylist()` returns native Python values (dates, datetimes, bytes,
  decimals...), not JSON types.
- `commit_files` uploads concurrently and keeps every file.
- `Catalog` and `Rows` follow the container protocols.
"""

import datetime as dt
import decimal
import io
import math
import pickle
import time

import pytest

import ledgers


def test_errors_subclass_standard_exceptions() -> None:
    repo = ledgers.Repository.in_memory()
    with pytest.raises(FileNotFoundError):
        repo.resolve("no-such-ref")
    with pytest.raises(ValueError):
        repo.create_branch("bad name!")
    repo.create_branch("dev")
    with pytest.raises(FileExistsError):
        repo.create_branch("dev")
    for cls, std in [
        (ledgers.NotFoundError, FileNotFoundError),
        (ledgers.AlreadyExistsError, FileExistsError),
        (ledgers.InvalidArgumentError, ValueError),
        (ledgers.PermissionDeniedError, PermissionError),
    ]:
        assert issubclass(cls, ledgers.LedgeError) and issubclass(cls, std), cls
        assert cls.__module__ == "ledgers"

    # Still the ledgers classes, with the message, and picklable (multiprocessing).
    with pytest.raises(ledgers.NotFoundError) as e:
        repo.resolve("no-such-ref")
    assert "no-such-ref" in str(e.value)
    again = pickle.loads(pickle.dumps(e.value))
    assert type(again) is ledgers.NotFoundError and str(again) == str(e.value)


def test_errors_keep_their_ledgers_identity() -> None:
    repo = ledgers.Repository.in_memory()
    with pytest.raises(ledgers.LedgeError):
        repo.resolve("no-such-ref")
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.create_branch("bad name!")


def _parquet(df) -> bytes:  # noqa: ANN001 - a polars DataFrame
    buf = io.BytesIO()
    df.write_parquet(buf)
    return buf.getvalue()


def test_to_pylist_returns_native_python_values() -> None:
    pl = pytest.importorskip("polars")
    utc = dt.timezone.utc
    df = pl.DataFrame(
        {
            "id": pl.Series([1, 2, 3], dtype=pl.Int64),
            "small": pl.Series([-1, 0, 1], dtype=pl.Int8),
            "big": pl.Series([0, 1, 2**64 - 1], dtype=pl.UInt64),
            "flag": [True, False, None],
            "name": ["Ada", "Grace", None],
            "kind": pl.Series(["a", "b", "a"], dtype=pl.Categorical),
            "blob": [b"\x00\x01", b"", None],
            "day": [dt.date(2026, 12, 21), dt.date(1, 1, 1), dt.date(2000, 2, 29)],
            "before_epoch": pl.Series(
                [dt.datetime(1969, 12, 31, 23, 59, 59, 999999), dt.datetime(1900, 3, 1), None],
                dtype=pl.Datetime("ns"),
            ),
            "at": pl.Series(
                [dt.datetime(2026, 12, 21, 10, 30, 1, 123456, tzinfo=utc), None, None],
                dtype=pl.Datetime("us", "UTC"),
            ),
            "naive": pl.Series(
                [dt.datetime(2026, 1, 2, 3, 4, 5, 6), None, None], dtype=pl.Datetime("ns")
            ),
            "clock": [dt.time(12, 34, 56, 789000), None, None],
            "took": [dt.timedelta(days=1, seconds=2, microseconds=3), None, None],
            "price": pl.Series(
                [decimal.Decimal("1.50"), decimal.Decimal("-0.01"), None],
                dtype=pl.Decimal(10, 2),
            ),
            "tags": [[1, 2], [], None],
            "point": [{"x": 1, "y": "a"}, {"x": 2, "y": None}, None],
            "ratio": [1.5, float("nan"), float("inf")],
        }
    )
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"t.parquet": _parquet(df.head(0))}, "empty", expected_head="any")
    repo.commit_files("dev", {"t.parquet": _parquet(df)}, "rows", expected_head="any")
    added = sorted(repo.diff_rows("dev~1", "dev", "t.parquet").added.to_pylist(), key=lambda r: r["id"])

    expected = df.to_dicts()
    for got, want in zip(added, expected, strict=True):
        got, want = dict(got), dict(want)
        ratio, want_ratio = got.pop("ratio"), want.pop("ratio")
        if math.isnan(want_ratio):
            assert math.isnan(ratio)
        else:
            assert ratio == want_ratio
        assert got == want
    first = added[0]
    assert type(first["day"]) is dt.date
    assert first["at"] == dt.datetime(2026, 12, 21, 10, 30, 1, 123456, tzinfo=utc)
    assert first["at"].tzinfo is not None and first["at"].utcoffset() == dt.timedelta(0)
    assert first["naive"].tzinfo is None
    assert type(first["price"]) is decimal.Decimal
    assert type(first["blob"]) is bytes
    assert first["ratio"] == 1.5 and added[2]["ratio"] == math.inf


def test_to_pylist_is_linear_on_dictionary_columns() -> None:
    # #284: each value of a dictionary-encoded (categorical) column used to
    # copy every key of the column, so converting n rows took O(n^2).
    pl = pytest.importorskip("polars")
    n = 100_000
    df = pl.DataFrame(
        {
            "id": pl.Series(range(n), dtype=pl.Int64),
            "kind": pl.Series(["abc"[i % 3] for i in range(n)], dtype=pl.Categorical),
        }
    )
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"t.parquet": _parquet(df.head(0))}, "empty", expected_head="any")
    repo.commit_files("dev", {"t.parquet": _parquet(df)}, "rows", expected_head="any")
    added = repo.diff_rows("dev~1", "dev", "t.parquet").added
    started = time.perf_counter()
    rows = added.to_pylist()
    took = time.perf_counter() - started
    assert len(rows) == n
    assert sorted({r["kind"] for r in rows}) == ["a", "b", "c"]
    assert {r["id"]: r["kind"] for r in rows}[4] == "b"
    # Linear takes a fraction of a second; the quadratic version took 6 s
    # here (and 4x that for every doubling of n).
    assert took < 2, f"to_pylist took {took:.1f} s for {n} rows"


def test_rows_and_catalog_follow_container_protocols(tmp_path) -> None:  # noqa: ANN001
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"p.csv": b"id,name\n1,Ada\n"}, "v1", expected_head="any")
    repo.commit_files("dev", {"p.csv": b"id,name\n1,Ada\n2,Grace\n"}, "v2", expected_head="any")
    d = repo.diff_rows("dev~1", "dev", "p.csv")
    assert list(d.added) == d.added.to_pylist() == [{"id": 2, "name": "Grace"}]
    assert bool(d.added) and not bool(d.removed)

    catalog = ledgers.Catalog.local(tmp_path)
    assert len(catalog) == 0 and list(catalog) == []
    catalog.create_repo("sales")
    catalog.create_repo("ops")
    assert len(catalog) == 2
    assert list(catalog) == ["ops", "sales"]
    assert "sales" in catalog
    assert isinstance(catalog["sales"], ledgers.Repository)
    with pytest.raises(KeyError):
        catalog["nope"]


def test_commit_files_uploads_every_file() -> None:
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    files = {f"part/{i:04}.bin": f"payload-{i}".encode() * (i % 7 + 1) for i in range(300)}
    files["gone"] = None  # deleting a path that doesn't exist is a no-op change
    repo.commit_files("dev", {"gone": b"x"}, "seed", expected_head="any")
    repo.commit_files("dev", files, "batch", expected_head="any")
    assert repo.get("dev", "gone") is None
    for path, data in files.items():
        if data is not None:
            assert repo.get("dev", path) == data, path
