"""Direct-read locations and lazy Polars / DuckDB Parquet scans (#412)."""

from __future__ import annotations

import datetime as dt
import http.server
import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid
from pathlib import Path
from typing import Any

import ledgers
import pytest

pl = pytest.importorskip("polars")

ROOT = Path(__file__).resolve().parents[3]


def _make_wide_parquet_df(rows: int = 1000, group_size: int = 200) -> Any:
    return pl.DataFrame(
        {
            "id": list(range(rows)),
            "grp": [i // group_size for i in range(rows)],
            "payload": [f"val-{i:04d}-" + "x" * 200 for i in range(rows)],
        }
    )


def _start_range_server(
    data: bytes,
) -> tuple[http.server.ThreadingHTTPServer, int, dict[str, int]]:
    stats = {"bytes_served": 0, "range_requests": 0}
    lock = threading.Lock()
    total = len(data)

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_HEAD(self) -> None:
            self.send_response(200)
            self.send_header("Content-Length", str(total))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()

        def do_GET(self) -> None:
            rng = self.headers.get("Range")
            if rng and rng.startswith("bytes="):
                raw_start, raw_end = rng[6:].split("-", 1)
                if raw_start == "":
                    suffix = int(raw_end)
                    start = max(0, total - suffix)
                    end = total - 1
                else:
                    start = int(raw_start)
                    end = min(int(raw_end) if raw_end else total - 1, total - 1)
                chunk = data[start : end + 1]
                with lock:
                    stats["bytes_served"] += len(chunk)
                    stats["range_requests"] += 1
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                self.send_header("Content-Length", str(len(chunk)))
                self.send_header("Accept-Ranges", "bytes")
                self.end_headers()
                self.wfile.write(chunk)
            else:
                with lock:
                    stats["bytes_served"] += total
                self.send_response(200)
                self.send_header("Content-Length", str(total))
                self.end_headers()
                self.wfile.write(data)

        def log_message(self, format: str, *args: Any) -> None:
            del format, args

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, port, stats


def test_locations_local_and_catalog(tmp_path: Path) -> None:
    repo = ledgers.Repository.local(tmp_path, create=True)
    repo.set_protected_branches([])
    repo.put("main", "a.parquet", b"aaa")
    c1 = repo.commit("main", "seed")
    repo.put("main", "staged.parquet", b"sss")

    locs = repo.locations("main", ["staged.parquet", "missing.parquet", "a.parquet"])
    assert isinstance(locs, ledgers.Locations)
    assert locs.commit == c1
    assert locs.expires_at_ms is None
    assert locs.expires_at is None
    assert locs.missing == ["missing.parquet"]
    assert [f.path for f in locs.files] == ["staged.parquet", "a.parquet"]
    for f in locs.files:
        assert isinstance(f, ledgers.LocatedFile)
        assert f.url.startswith("file://")
        local_path = Path(urllib.parse.unquote(urllib.parse.urlparse(f.url).path))
        assert local_path.is_file()
        assert "<redacted>" in repr(f)
        assert f.url not in repr(f)
        assert f.url not in str(f)
        assert f.url not in repr(locs)
        assert f.url not in str(locs)

    assert (
        Path(
            urllib.parse.unquote(urllib.parse.urlparse(locs.files[0].url).path)
        ).read_bytes()
        == b"sss"
    )
    assert (
        Path(
            urllib.parse.unquote(urllib.parse.urlparse(locs.files[1].url).path)
        ).read_bytes()
        == b"aaa"
    )

    empty = repo.locations("main", [])
    assert empty.commit == c1
    assert empty.files == []
    assert empty.missing == []

    with pytest.raises(TypeError, match="not a single str or bytes"):
        repo.locations("main", "a.parquet")  # type: ignore[arg-type]
    with pytest.raises(ledgers.NotFoundError):
        repo.locations("no-such-ref", ["a.parquet"])

    # Catalog.local repositories support locations too.
    cat = ledgers.Catalog.local(tmp_path / "cat")
    sales = cat.create_repo("sales")
    sales.set_protected_branches([])
    sales.commit_files("main", {"t.parquet": b"xyz"}, "init")
    cat_locs = cat.repo("sales").locations("main", ["t.parquet"])
    assert len(cat_locs.files) == 1
    assert cat_locs.files[0].url.startswith("file://")
    assert (
        Path(
            urllib.parse.unquote(urllib.parse.urlparse(cat_locs.files[0].url).path)
        ).read_bytes()
        == b"xyz"
    )


def test_locations_unavailable_on_in_memory_and_local_server(server_url: str) -> None:
    mem = ledgers.Repository.in_memory()
    mem.set_protected_branches([])
    mem.commit_files("main", {"a.parquet": b"123"}, "init")
    with pytest.raises(ledgers.LedgeError, match="direct-reads-unavailable"):
        mem.locations("main", ["a.parquet"])

    name = f"loc-{uuid.uuid4().hex[:8]}"
    remote = ledgers.Repository.connect(server_url, name, create=True)
    remote.set_protected_branches([])
    remote.commit_files("main", {"a.parquet": b"123"}, "init")
    with pytest.raises(ledgers.LedgeError, match="direct-reads-unavailable"):
        remote.locations("main", ["a.parquet"])
    empty = remote.locations("main", [])
    assert empty.files == [] and empty.missing == []


def test_located_file_redacts_presigned_url_in_repr_and_str() -> None:
    secret_url = "https://bucket.example/data/00/abc?X-Amz-Signature=supersecret"
    entry = ledgers.LocatedFile._from_dict(
        {"path": "t.parquet", "size": 10, "checksum": "deadbeef", "url": secret_url}
    )
    locs = ledgers.Locations._from_dict(
        {
            "commit": "abc",
            "expires_at_ms": 1_700_000_000_000,
            "files": [entry],
            "missing": [],
        }
    )
    assert "supersecret" not in repr(entry)
    assert "supersecret" not in str(entry)
    assert "supersecret" not in repr(locs)
    assert "supersecret" not in str(locs)
    assert entry.url == secret_url
    assert locs.expires_at == dt.datetime(
        2023, 11, 14, 22, 13, 20, tzinfo=dt.timezone.utc
    )


def test_scan_parquet_matching_and_prefix_isolation(tmp_path: Path) -> None:
    repo = ledgers.Repository.local(tmp_path, create=True)
    repo.set_protected_branches([])
    df1 = pl.DataFrame({"id": [1, 2], "v": ["a", "b"]})
    df2 = pl.DataFrame({"id": [3, 4], "v": ["c", "d"]})
    df_other = pl.DataFrame({"id": [99], "v": ["other"]})
    repo.write_table("main", "sales/part-0.parquet", df1)
    repo.write_table("main", "sales/part-1.parquet", df2)
    repo.write_table("main", "sales_archive/old.parquet", df_other)
    repo.write_table("main", "raw_no_ext", df1)
    repo.put("main", "sales/_SUCCESS", b"")
    repo.commit("main", "seed")

    # Single exact file (with and without .parquet extension).
    assert (
        repo.scan_parquet("main", "sales/part-0.parquet")
        .collect()
        .sort("id")
        .equals(df1)
    )
    assert repo.scan_parquet("main", "raw_no_ext").collect().sort("id").equals(df1)

    # Prefix with and without trailing slash isolates `sales` from `sales_archive`.
    want = pl.concat([df1, df2]).sort("id")
    assert repo.scan_parquet("main", "sales").collect().sort("id").equals(want)
    assert repo.scan_parquet("main", "sales/").collect().sort("id").equals(want)

    with pytest.raises(ledgers.NotFoundError):
        repo.scan_parquet("main", "empty_prefix/")


@pytest.mark.parametrize("backend", ["local", "memory", "server"])
def test_scan_parquet_snapshot_isolation_and_queries(
    backend: str, tmp_path: Path, server_url: str
) -> None:
    if backend == "local":
        repo = ledgers.Repository.local(tmp_path, create=True)
    elif backend == "memory":
        repo = ledgers.Repository.in_memory()
    else:
        repo = ledgers.Repository.connect(
            server_url, f"scan-{uuid.uuid4().hex[:8]}", create=True
        )
    repo.set_protected_branches([])

    v1_a = pl.DataFrame(
        {"id": [1, 2, 3], "name": ["a", "b", "c"], "score": [10, 20, 30]}
    )
    v1_b = pl.DataFrame(
        {"id": [4, 5, 6], "name": ["d", "e", "f"], "score": [40, 50, 60]}
    )
    repo.write_table("main", "tbl/p0.parquet", v1_a)
    repo.write_table("main", "tbl/p1.parquet", v1_b)
    repo.commit("main", "v1")

    lf = repo.scan_parquet("main", "tbl/")
    assert isinstance(lf, pl.LazyFrame)

    # Move branch forward before collecting.
    v2 = pl.DataFrame({"id": [100], "name": ["z"], "score": [999]})
    repo.write_table("main", "tbl/p0.parquet", v2)
    repo.write_table("main", "tbl/p2.parquet", v2)
    repo.commit("main", "v2")

    got = lf.collect().sort("id")
    assert got.equals(pl.concat([v1_a, v1_b]).sort("id"))

    # Projection, predicate, limit, len, empty result.
    assert lf.select("name").collect()["name"].sort().to_list() == [
        "a",
        "b",
        "c",
        "d",
        "e",
        "f",
    ]
    assert lf.filter(pl.col("score") >= 40).select("id").collect()[
        "id"
    ].sort().to_list() == [4, 5, 6]
    assert lf.head(4).collect().height == 4
    assert lf.head(0).collect().height == 0
    assert lf.select(pl.len()).collect().item() == 6
    assert lf.filter(pl.col("score") > 10_000).collect().height == 0


def test_scan_parquet_fallback_modes_and_plain_error(server_url: str) -> None:
    name = f"mode-{uuid.uuid4().hex[:8]}"
    auto = ledgers.Repository.connect(server_url, name, create=True, direct="auto")
    auto.set_protected_branches([])
    df = pl.DataFrame({"id": [1, 2, 3], "v": ["x", "y", "z"]})
    auto.write_table("main", "t.parquet", df)
    auto.commit("main", "v1")

    # direct="never" uses the IO plugin fallback and returns the data.
    never = ledgers.Repository.connect(server_url, name, direct="never")
    lf = never.scan_parquet("main", "t.parquet")
    assert "PYTHON[ledgers]" in lf.explain()
    assert lf.collect().equals(df)

    # direct="always" refuses to fall back when server has no direct reads.
    always = ledgers.Repository.connect(server_url, name, direct="always")
    with pytest.raises(ledgers.LedgeError, match="direct-reads-unavailable"):
        always.scan_parquet("main", "t.parquet")

    # plain=True refuses to fall back when disabled on server.
    with pytest.raises(ledgers.LedgeError, match="direct-reads-unavailable"):
        auto.scan_parquet("main", "t.parquet", plain=True)


def test_scan_parquet_http_range_pruning_bytes() -> None:
    df = _make_wide_parquet_df(rows=10_000, group_size=1_000)
    with tempfile.NamedTemporaryFile(suffix=".parquet") as tmp:
        df.write_parquet(tmp.name, row_group_size=1_000, compression="uncompressed")
        data = Path(tmp.name).read_bytes()

    srv, port, stats = _start_range_server(data)
    try:
        signed_url = f"http://127.0.0.1:{port}/data/7a/01jabc?X-Amz-Signature=deadbeef"

        class _ProxyRepo:
            def _direct_mode(self) -> str:
                return "auto"

            def _parquet_targets(
                self, reference: str, path_or_prefix: str
            ) -> tuple[str, list[str], bool]:
                del reference, path_or_prefix
                return ("c" * 64, ["wide.parquet"], False)

            def locations(
                self, reference: str, paths: list[str], *, plain: bool = False
            ) -> ledgers.Locations:
                del reference, paths, plain
                f = ledgers.LocatedFile._from_dict(
                    {
                        "path": "wide.parquet",
                        "size": len(data),
                        "checksum": "00",
                        "url": signed_url,
                    }
                )
                return ledgers.Locations._from_dict(
                    {
                        "commit": "c" * 64,
                        "expires_at_ms": None,
                        "files": [f],
                        "missing": [],
                    }
                )

        from ledgers._scan import scan_parquet

        out = (
            scan_parquet(_ProxyRepo(), "main", "wide.parquet")
            .filter(pl.col("grp") == 2)
            .select("id")
            .collect()
        )  # type: ignore[arg-type]
        assert out["id"].sort().to_list() == list(range(2000, 3000))
        assert stats["range_requests"] > 0
        assert stats["bytes_served"] < len(data) // 4, (
            f"expected pruning to read <25% of {len(data)} bytes, got {stats['bytes_served']}"
        )
    finally:
        srv.shutdown()


@pytest.mark.parametrize("backend", ["local", "memory", "server"])
def test_scan_duckdb_snapshot_isolation(
    backend: str, tmp_path: Path, server_url: str
) -> None:
    duckdb = pytest.importorskip("duckdb")
    if backend == "local":
        repo = ledgers.Repository.local(tmp_path, create=True)
    elif backend == "memory":
        repo = ledgers.Repository.in_memory()
    else:
        repo = ledgers.Repository.connect(
            server_url, f"duck-{uuid.uuid4().hex[:8]}", create=True
        )
    repo.set_protected_branches([])

    v1_a = pl.DataFrame({"id": [1, 2], "val": [10, 20]})
    v1_b = pl.DataFrame({"id": [3, 4], "val": [30, 40]})
    repo.write_table("main", "t/a.parquet", v1_a)
    repo.write_table("main", "t/b.parquet", v1_b)
    repo.commit("main", "v1")

    con = duckdb.connect()
    rel = repo.scan_duckdb("main", "t/", connection=con)

    # Move branch before materializing.
    repo.write_table("main", "t/a.parquet", pl.DataFrame({"id": [99], "val": [999]}))
    repo.commit("main", "v2")

    rows = rel.filter("val >= 20").project("id").order("id").fetchall()
    assert rows == [(2,), (3,), (4,)]


def test_try_direct_urls_snapshot_pin_and_error_prefix() -> None:
    from ledgers._scan import _try_direct_urls, scan_parquet

    seen_refs: list[str] = []
    commit = "a" * 64
    other_commit = "b" * 64

    class _PinRepo:
        def _direct_mode(self) -> str:
            return "auto"

        def _parquet_targets(
            self, reference: str, path_or_prefix: str
        ) -> tuple[str, list[str], bool]:
            del reference, path_or_prefix
            return (commit, ["t.parquet"], False)

        def locations(
            self, reference: str, paths: list[str], *, plain: bool = False
        ) -> ledgers.Locations:
            del paths, plain
            seen_refs.append(reference)
            return ledgers.Locations._from_dict(
                {
                    "commit": other_commit,
                    "expires_at_ms": None,
                    "files": [],
                    "missing": [],
                }
            )

    with pytest.raises(ledgers.ConcurrentUpdateError):
        scan_parquet(_PinRepo(), "main", "t.parquet")  # type: ignore[arg-type]
    assert seen_refs == [commit]

    class _SubstringErrRepo:
        def _direct_mode(self) -> str:
            return "auto"

        def locations(
            self, reference: str, paths: list[str], *, plain: bool = False
        ) -> ledgers.Locations:
            del reference, paths, plain
            raise ledgers.LedgeError("bad path: direct-reads-unavailable")

    with pytest.raises(ledgers.LedgeError, match="bad path"):
        _try_direct_urls(_SubstringErrRepo(), "main", ["t.parquet"], plain=False)  # type: ignore[arg-type]


def test_scan_parquet_and_locations_s3_rustfs() -> None:
    endpoint = os.environ.get("S3_ENDPOINT")
    if os.environ.get("LEDGE_REQUIRE_S3") and not (endpoint and shutil.which("cargo")):
        raise RuntimeError(
            "LEDGE_REQUIRE_S3 is set but S3_ENDPOINT or cargo is missing"
        )
    if not endpoint or not shutil.which("cargo"):
        pytest.skip("needs S3_ENDPOINT and cargo")

    bucket = os.environ.get("S3_BUCKET", "ledge-test")
    region = os.environ.get("AWS_REGION", "us-east-1")
    access_key = os.environ.get("AWS_ACCESS_KEY_ID", "admin")
    secret_key = os.environ.get("AWS_SECRET_ACCESS_KEY", "adminadmin")
    prefix = f"scan-parquet/{uuid.uuid4().hex}"

    # Embedded S3: presigned + plain locations.
    emb = ledgers.Repository.s3(
        bucket,
        prefix,
        create=True,
        endpoint=endpoint,
        allow_http=True,
        region=region,
        access_key_id=access_key,
        secret_access_key=secret_key,
    )
    emb.set_protected_branches([])
    df = _make_wide_parquet_df(rows=1000, group_size=200)
    emb.write_table("main", "wide.parquet", df, row_group_size=200)
    emb.commit("main", "v1")

    signed = emb.locations("main", ["wide.parquet"])
    assert signed.expires_at is not None
    assert "X-Amz-Signature" in signed.files[0].url
    assert "X-Amz-Signature" not in repr(signed.files[0])
    plain = emb.locations("main", ["wide.parquet"], plain=True)
    assert plain.expires_at is None
    assert plain.files[0].url.startswith(f"s3://{bucket}/{prefix}/data/")

    # Server backed by RustFS: presigned scan_parquet and snapshot isolation.
    subprocess.run(
        ["cargo", "build", "-q", "-p", "ledge-rs-server"], cwd=ROOT, check=True
    )
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    env = dict(os.environ)
    env.update(
        AWS_ENDPOINT_URL=endpoint,
        AWS_REGION=region,
        AWS_ACCESS_KEY_ID=access_key,
        AWS_SECRET_ACCESS_KEY=secret_key,
        AWS_ALLOW_HTTP="true",
    )
    proc = subprocess.Popen(
        [
            str(ROOT / "target/debug/ledge-server"),
            "--storage",
            f"s3://{bucket}/{prefix}/srv",
            "--auth",
            "none",
            "--direct-reads",
            "true",
            "--listen",
            f"127.0.0.1:{port}",
            "--metrics-listen",
            "127.0.0.1:0",
        ],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        url = f"http://127.0.0.1:{port}"
        for _ in range(100):
            try:
                urllib.request.urlopen(f"{url}/healthz", timeout=1)
                break
            except OSError:
                time.sleep(0.1)
        remote = ledgers.Repository.connect(url, "demo", create=True, direct="always")
        remote.set_protected_branches([])
        remote.write_table("main", "wide.parquet", df, row_group_size=200)
        remote.commit("main", "v1")
        lf = remote.scan_parquet("main", "wide.parquet")
        remote.write_table("main", "wide.parquet", df.head(5))
        remote.commit("main", "v2")
        got = lf.filter(pl.col("grp") == 2).select("id").collect()
        assert got["id"].sort().to_list() == list(range(400, 600))
    finally:
        proc.terminate()
        proc.wait(timeout=10)
