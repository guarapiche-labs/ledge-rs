"""DataFrames in and out (#300): write_table, read_table, and tables in put and commit_files.

Every producer (Polars, pandas with and without `__arrow_c_stream__`, PyArrow,
DuckDB) and every format, on an embedded repository and through ledge-server.
"""

import os
import sys
import threading
import time
import uuid
import warnings
from collections.abc import Callable
from pathlib import Path

import pytest

import ledgers

pa = pytest.importorskip("pyarrow")
pl = pytest.importorskip("polars")
pd = pytest.importorskip("pandas")
duckdb = pytest.importorskip("duckdb")

FORMATS = ["t.parquet", "t.csv", "t.tsv", "t.jsonl", "t.ndjson", "t.json", "no-extension", "t.unknown"]

EXPECTED = pa.table(
    {
        "id": pa.array([1, 2, 3], pa.int64()),
        "name": pa.array(["Ada", "Grace", None], pa.string()),
        "score": pa.array([1.5, None, 3.25], pa.float64()),
    }
)


@pytest.fixture(params=["embedded", "server"])
def repo(request: pytest.FixtureRequest, tmp_path: Path) -> ledgers.Repository:
    if request.param == "embedded":
        r = ledgers.Repository.local(tmp_path, create=True)
    else:
        catalog = ledgers.Catalog.connect(request.getfixturevalue("server_url"))
        r = catalog.create_repo(f"df-{uuid.uuid4().hex[:8]}")
    r.set_protected_branches([])
    return r


def pandas_without_capsule(monkeypatch: pytest.MonkeyPatch) -> Callable[[], object]:
    """pandas before 2.2 had no `__arrow_c_stream__`: the pyarrow fallback."""
    monkeypatch.delattr(pd.DataFrame, "__arrow_c_stream__", raising=False)
    return lambda: EXPECTED.to_pandas()


PRODUCERS: dict[str, Callable[[pytest.MonkeyPatch], Callable[[], object]]] = {
    "polars": lambda _: lambda: pl.from_arrow(EXPECTED),
    "pandas": lambda _: lambda: EXPECTED.to_pandas(),
    "pandas-without-capsule": pandas_without_capsule,
    "pyarrow": lambda _: lambda: EXPECTED,
    "duckdb": lambda _: lambda: duckdb.from_arrow(EXPECTED),
}


def table(reader: ledgers.TableReader) -> object:
    """Read back as PyArrow, without schema metadata (pandas and Polars add some)."""
    return pa.table(reader).replace_schema_metadata(None)


def same(got: object, want: object = EXPECTED) -> bool:
    """Equal values and logical types. Parquet keeps each producer's exact
    string type (Polars writes `string_view`, pandas `large_string`)."""
    return got.column_names == want.column_names and got.cast(want.schema).equals(want)


@pytest.mark.parametrize("producer", PRODUCERS)
@pytest.mark.parametrize("path", FORMATS)
def test_every_producer_and_format_round_trips(
    repo: ledgers.Repository, monkeypatch: pytest.MonkeyPatch, producer: str, path: str
) -> None:
    make = PRODUCERS[producer](monkeypatch)
    repo.write_table("main", path, make())
    repo.commit("main", "write")
    got = table(repo.read_table("main", path))
    # Every format keeps these values and types (CSV and JSON infer them back).
    assert same(got), got


@pytest.mark.parametrize("path", ["t.parquet", "t.csv", "t.jsonl"])
def test_writing_the_same_table_again_is_a_no_op(repo: ledgers.Repository, path: str) -> None:
    df = pl.from_arrow(EXPECTED)
    repo.write_table("main", path, df)
    first = repo.commit("main", "first")
    # Same data, same settings: the same bytes, so there is nothing to commit.
    # Until then the write counts as uncommitted all the same (#395).
    repo.write_table("main", path, pl.from_arrow(EXPECTED))
    assert repo.uncommitted("main") == [(path, "changed")]
    with pytest.raises(ledgers.NoChangesError):
        repo.commit("main", "again")
    assert repo.resolve("main") == first
    # A different batching of the same rows still gives the same bytes.
    rebatched = pa.Table.from_batches(EXPECTED.to_batches(max_chunksize=1))
    repo.write_table("main", path, pl.from_arrow(rebatched, rechunk=False))
    with pytest.raises(ledgers.NoChangesError):
        repo.commit("main", "rebatched")
    assert repo.uncommitted("main") == []


def test_parquet_footer_names_ledge_without_a_version(repo: ledgers.Repository) -> None:
    pq = pytest.importorskip("pyarrow.parquet")
    repo.write_table("main", "t.parquet", EXPECTED)
    import io

    meta = pq.ParquetFile(io.BytesIO(repo.get("main", "t.parquet"))).metadata
    assert meta.created_by == "ledge-rs-py"
    assert meta.row_group(0).column(0).compression == "SNAPPY"


def test_writer_options(repo: ledgers.Repository) -> None:
    pq = pytest.importorskip("pyarrow.parquet")
    import io

    big = pa.table({"i": pa.array(range(10_000), pa.int64())})
    repo.write_table("main", "z.parquet", big, compression="zstd", compression_level=5, row_group_size=4096)
    meta = pq.ParquetFile(io.BytesIO(repo.get("main", "z.parquet"))).metadata
    assert meta.row_group(0).column(0).compression == "ZSTD"
    assert [meta.row_group(i).num_rows for i in range(meta.num_row_groups)] == [4096, 4096, 1808]
    with pytest.raises(ledgers.InvalidArgumentError, match="Parquet only"):
        repo.write_table("main", "z.csv", big, compression="zstd")
    with pytest.raises(ledgers.InvalidArgumentError, match="unknown compression"):
        repo.write_table("main", "z.parquet", big, compression="lzo")
    with pytest.raises(ledgers.InvalidArgumentError, match="needs compression"):
        repo.write_table("main", "z.parquet", big, compression_level=3)


def test_put_and_commit_files_take_tables(repo: ledgers.Repository) -> None:
    repo.put("main", "put.parquet", pl.from_arrow(EXPECTED))
    repo.put("main", "raw.bin", b"bytes still work")
    repo.put("main", "array.bin", bytearray(b"and bytearray"))
    repo.commit("main", "put")
    repo.commit_files(
        "main",
        {"cf.csv": EXPECTED.to_pandas(), "cf.bin": b"raw", "raw.bin": None},
        "commit_files",
    )
    assert repo.list("main") == ["array.bin", "cf.bin", "cf.csv", "put.parquet"]
    assert same(table(repo.read_table("main", "put.parquet")))
    assert same(table(repo.read_table("main", "cf.csv")))
    assert repo.get("main", "array.bin") == b"and bytearray"


def test_readers_feed_polars_pyarrow_duckdb_and_pandas(repo: ledgers.Repository) -> None:
    repo.write_table("main", "t.parquet", EXPECTED)
    repo.commit("main", "t")
    assert pl.DataFrame(repo.read_table("main", "t.parquet")).equals(pl.from_arrow(EXPECTED))
    assert pa.table(repo.read_table("main", "t.parquet")).equals(EXPECTED)
    rel = duckdb.from_arrow(repo.read_table("main", "t.parquet"))
    assert rel.fetchall() == [(1, "Ada", 1.5), (2, "Grace", None), (3, None, 3.25)]
    df = pa.table(repo.read_table("main", "t.parquet")).to_pandas()
    assert list(df["name"])[:2] == ["Ada", "Grace"]
    # A reader can go straight back in: copy a table through Arrow.
    repo.write_table("main", "copy.parquet", repo.read_table("main", "t.parquet"))
    assert repo.get("main", "copy.parquet") == repo.get("main", "t.parquet")


@pytest.mark.parametrize("path", ["t.parquet", "t.csv", "t.jsonl"])
def test_columns_are_read_in_the_order_asked_for(repo: ledgers.Repository, path: str) -> None:
    repo.write_table("main", path, EXPECTED)
    repo.commit("main", "t")
    r = repo.read_table("main", path, columns=["score", "id"])
    assert r.columns == ["score", "id"]
    assert same(table(r), EXPECTED.select(["score", "id"]))
    with pytest.raises(ledgers.InvalidArgumentError, match='no column "nope"'):
        repo.read_table("main", path, columns=["nope"])


def test_a_reader_is_pinned_to_its_commit_and_read_once(repo: ledgers.Repository) -> None:
    repo.write_table("main", "t.parquet", EXPECTED)
    first = repo.commit("main", "v1")
    r = repo.read_table("main", "t.parquet")
    assert r.commit == first
    assert "t.parquet" in repr(r) and first in repr(r)
    repo.write_table("main", "t.parquet", EXPECTED.slice(0, 1))
    repo.commit("main", "v2")
    assert same(table(r)), "still the version at the commit it resolved to"
    with pytest.raises(ledgers.LedgeError, match="already consumed"):
        pa.table(r)
    # Uncommitted changes are not read; a tag or `~N` works like any ref.
    repo.write_table("main", "t.parquet", EXPECTED.slice(0, 2))
    assert table(repo.read_table("main", "t.parquet")).num_rows == 1
    assert same(table(repo.read_table("main~1", "t.parquet")))
    with pytest.raises(ledgers.NotFoundError, match="main:missing.parquet"):
        repo.read_table("main", "missing.parquet")


def test_pandas_index_is_dropped_unless_kept(repo: ledgers.Repository) -> None:
    df = pd.DataFrame({"x": [1, 2]}, index=pd.Index(["a", "b"], name="key"))
    repo.write_table("main", "drop.parquet", df)
    repo.write_table("main", "keep.parquet", df, index=True)
    repo.commit("main", "t")
    assert table(repo.read_table("main", "drop.parquet")).column_names == ["x"]
    kept = table(repo.read_table("main", "keep.parquet"))
    assert kept.column_names == ["key", "x"] and kept["key"].to_pylist() == ["a", "b"]
    with pytest.raises(ledgers.InvalidArgumentError, match="pandas DataFrames only"):
        repo.write_table("main", "p.parquet", EXPECTED, index=True)


@pytest.mark.parametrize("own_capsule", [True, False])
def test_pandas_without_pyarrow_says_how_to_fix_it(
    repo: ledgers.Repository, monkeypatch: pytest.MonkeyPatch, own_capsule: bool
) -> None:
    df = EXPECTED.to_pandas()
    if not own_capsule:
        monkeypatch.delattr(pd.DataFrame, "__arrow_c_stream__", raising=False)
    monkeypatch.setitem(sys.modules, "pyarrow", None)  # `import pyarrow` now fails
    with pytest.raises(ImportError, match="pip install pyarrow"):
        repo.write_table("main", "p.parquet", df)


def test_casts_warn_and_strict_refuses(repo: ledgers.Repository) -> None:
    df = pl.DataFrame({"id": [1, 2], "tags": [[1, 2], []]})
    with pytest.warns(ledgers.TypeCoercionWarning, match=r'column "tags": .*List.* → JSON text'):
        repo.write_table("main", "t.csv", df)
    repo.commit("main", "t")
    assert table(repo.read_table("main", "t.csv"))["tags"].to_pylist() == ["[1,2]", "[]"]
    with warnings.catch_warnings():
        warnings.simplefilter("error")  # no cast, so no warning
        repo.write_table("main", "t.jsonl", df)
        repo.write_table("main", "t.parquet", df)
    with pytest.raises(ledgers.InvalidArgumentError, match=r"strict=True"):
        repo.write_table("main", "s.csv", df, strict=True)
    assert "s.csv" not in repo.list("main")
    # Parquet decodes run-end encoded columns.
    ree = pa.table({"r": pa.RunEndEncodedArray.from_arrays([2, 3], [7, 9])})
    with pytest.warns(ledgers.TypeCoercionWarning, match=r'column "r": RunEndEncoded'):
        repo.write_table("main", "r.parquet", ree)


def test_types_without_a_meaningful_cast_are_refused(repo: ledgers.Repository) -> None:
    union = pa.UnionArray.from_sparse(pa.array([0, 1], pa.int8()), [pa.array([1, 2]), pa.array(["a", "b"])])
    for path in ["u.parquet", "u.csv", "u.jsonl"]:
        with pytest.raises(ledgers.InvalidArgumentError, match='column "u"'):
            repo.write_table("main", path, pa.table({"u": union}))
    mdn = pa.array([pa.MonthDayNano([1, 2, 3])], pa.month_day_nano_interval())
    with pytest.raises(ledgers.InvalidArgumentError, match="month-day-nanosecond"):
        repo.write_table("main", "i.parquet", pa.table({"i": mdn}))
    assert repo.uncommitted("main") == []


def test_wrong_inputs_are_type_errors(repo: ledgers.Repository) -> None:
    for bad in [42, "text", pl.LazyFrame({"a": [1]}), [1, 2]]:
        with pytest.raises(TypeError, match="__arrow_c_stream__"):
            repo.put("main", "x.parquet", bad)
    with pytest.raises(TypeError, match="use put for bytes"):
        repo.write_table("main", "x.parquet", b"bytes")


def test_a_failing_producer_stores_nothing(repo: ledgers.Repository) -> None:
    schema = pa.schema([("i", pa.int64())])

    def batches():  # noqa: ANN202 - a generator
        yield pa.record_batch([pa.array([1, 2])], schema=schema)
        raise RuntimeError("the producer broke")

    reader = pa.RecordBatchReader.from_batches(schema, batches())
    with pytest.raises(ledgers.LedgeError, match="the producer broke"):
        repo.write_table("main", "x.parquet", reader)
    assert repo.uncommitted("main") == []


def test_the_gil_is_released_while_encoding_and_uploading(repo: ledgers.Repository) -> None:
    n = 2_000_000
    df = pl.DataFrame({"i": range(n), "s": [f"row {i}" for i in range(n)]})
    count = 0
    stop = threading.Event()

    def spin() -> None:
        nonlocal count
        while not stop.is_set():
            count += 1

    t = threading.Thread(target=spin)
    t.start()
    try:
        start = time.perf_counter()
        repo.write_table("main", "big.csv", df)
        elapsed = time.perf_counter() - start
        before = count
    finally:
        stop.set()
        t.join()
    # With the GIL held, the other thread would barely run while writing.
    assert elapsed > 0.05, "too fast to tell; make the table bigger"
    assert before > 10_000, f"the other thread ran {before} times in {elapsed:.2f} s"


@pytest.mark.skipif(not os.environ.get("LEDGE_BIG_TESTS"), reason="set LEDGE_BIG_TESTS=1 (writes 2 GB)")
def test_a_2_gb_table_writes_and_reads_with_bounded_memory(tmp_path: Path) -> None:
    import resource

    repo = ledgers.Repository.local(tmp_path, create=True)
    repo.set_protected_branches([])
    rows, batches = 1_000_000, 256  # 8-byte ints: 2 GB in all
    schema = pa.schema([("i", pa.int64())])

    def generate():  # noqa: ANN202 - a generator, so the input is never all in memory
        for b in range(batches):
            yield pa.record_batch([pa.array(range(b * rows, (b + 1) * rows), pa.int64())], schema=schema)

    def rss_mb() -> float:
        return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024

    base = rss_mb()
    repo.write_table("main", "big.parquet", pa.RecordBatchReader.from_batches(schema, generate()))
    repo.commit("main", "big")
    after_write = rss_mb()
    total = 0
    for batch in pa.RecordBatchReader.from_stream(repo.read_table("main", "big.parquet")):
        total += batch.num_rows
    after_read = rss_mb()
    assert total == rows * batches
    print(f"peak RSS: {base:.0f} MB before, +{after_write - base:.0f} MB writing, +{after_read - base:.0f} MB reading")
    assert after_write - base < 600, f"writing grew the peak RSS by {after_write - base:.0f} MB"
    assert after_read - base < 600, f"reading grew the peak RSS by {after_read - base:.0f} MB"
