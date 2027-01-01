"""Tests for #195 (PY-04, PY-05, PY-07): streaming uploads, detailed diffs,
typed metadata records with UTC datetimes, and the `run_branch` context manager.
"""

from __future__ import annotations

import copy
import datetime as dt
import gc as py_gc
import io
import itertools
import json
import pickle
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import ledgers
import pytest


@pytest.fixture(params=["embedded", "server"])
def repo(request: pytest.FixtureRequest) -> ledgers.Repository:
    """Run every Repository test against both embedded and HTTP server backends."""
    if request.param == "embedded":
        r = ledgers.Repository.in_memory()
    else:
        url = request.getfixturevalue("server_url")
        r = ledgers.Repository.connect(url, f"t-{uuid.uuid4().hex[:12]}", create=True)
    r.set_protected_branches([])
    return r


# ---- PY-04: Streaming uploads ----------------------------------------------


def test_put_file_local_path_and_fileobj(
    repo: ledgers.Repository, tmp_path: Path
) -> None:
    # >8 MiB file exercises multi-part streaming across both embedded and HTTP server.
    payload = (b"0123456789abcdef" * 64) * (9 * 1024)  # 9 MiB
    src = tmp_path / "big.bin"
    src.write_bytes(payload)

    repo.put_file(
        "main",
        "from_path.bin",
        src,
        content_type="application/octet-stream",
        metadata={"k": "v"},
    )
    repo.put_file("main", "from_str.bin", str(src))
    empty = tmp_path / "empty.bin"
    empty.write_bytes(b"")
    repo.put_file("main", "empty.bin", empty)

    class _ChunkedReader:
        def __init__(self, data: bytes) -> None:
            self._buf = io.BytesIO(data)
            self.calls: list[int] = []

        def read(self, size: int = -1) -> bytes:
            self.calls.append(size)
            return self._buf.read(size)

    reader = _ChunkedReader(payload)
    repo.put_file("main", "from_reader.bin", reader)
    # Streaming read requests fixed-size chunks (1 MiB), not read(-1).
    assert len(reader.calls) >= 10
    assert all(c > 0 for c in reader.calls)

    repo.commit("main", "streamed uploads")

    assert repo.get("main", "from_path.bin") == payload
    assert repo.get("main", "from_str.bin") == payload
    assert repo.get("main", "from_reader.bin") == payload
    assert repo.get("main", "empty.bin") == b""
    st = repo.stat("main", "from_path.bin")
    assert st is not None
    assert st.content_type == "application/octet-stream"
    assert st.metadata == {"k": "v"}
    assert st.size == len(payload)


def test_put_file_errors_never_stage_partial_files(
    repo: ledgers.Repository, tmp_path: Path
) -> None:
    with pytest.raises(FileNotFoundError):
        repo.put_file("main", "missing.bin", tmp_path / "does-not-exist.bin")
    assert repo.stat("main", "missing.bin") is None

    class _FailingReader:
        def __init__(self) -> None:
            self._n = 0

        def read(self, size: int = -1) -> bytes:
            self._n += 1
            if self._n == 1:
                return b"x" * min(size, 64 * 1024)
            raise RuntimeError("boom mid-stream")

    with pytest.raises(RuntimeError, match="boom mid-stream"):
        repo.put_file("main", "partial.bin", _FailingReader())
    assert repo.stat("main", "partial.bin") is None

    with pytest.raises(TypeError):
        repo.put_file("main", "text.txt", io.StringIO("not bytes"))  # type: ignore[arg-type]
    assert repo.stat("main", "text.txt") is None

    with pytest.raises(TypeError):
        repo.put_file("main", "bad.bin", 12345)  # type: ignore[arg-type]


def test_open_write_streaming_and_abort(repo: ledgers.Repository) -> None:
    with repo.open_write(
        "main",
        "chunks.bin",
        content_type="application/octet-stream",
        metadata={"a": "1"},
    ) as w:
        assert not w.closed
        assert w.write(b"hello ") == 6
        assert w.write(bytearray(b"world")) == 5
        assert w.write(memoryview(b"!")) == 1
        assert w.write(b"") == 0
    assert w.closed
    with pytest.raises(ValueError):
        w.write(b"after close")

    assert repo.get("main", "chunks.bin") == b"hello world!"
    st = repo.stat("main", "chunks.bin")
    assert (
        st is not None
        and st.metadata == {"a": "1"}
        and st.content_type == "application/octet-stream"
    )

    # Explicit abort stages nothing, and finish() after abort() raises ValueError.
    w2 = repo.open_write("main", "aborted.bin")
    w2.write(b"x" * 1024)
    w2.abort()
    assert w2.closed
    with pytest.raises(ValueError):
        w2.finish()
    assert repo.stat("main", "aborted.bin") is None

    # Exception inside context manager aborts without staging partial data.
    with (
        pytest.raises(RuntimeError, match="crash"),
        repo.open_write("main", "crashed.bin") as w3,
    ):
        w3.write(b"y" * 1024)
        raise RuntimeError("crash")
    assert repo.stat("main", "crashed.bin") is None

    # Dropping an unfinished writer never stages a truncated file.
    w4 = repo.open_write("main", "dropped.bin")
    w4.write(b"z" * 1024)
    del w4
    py_gc.collect()
    assert repo.stat("main", "dropped.bin") is None

    # 0-byte object via open_write.
    with repo.open_write("main", "zero.bin"):
        pass
    assert repo.get("main", "zero.bin") == b""


def test_fsspec_writes_stream_in_chunks_and_discard_on_error(tmp_path: Path) -> None:
    fsspec = pytest.importorskip("fsspec")
    from ledgers.fs import LedgeFile, LedgeFileSystem

    assert LedgeFile.WRITE_BLOCK_SIZE == 8 * 1024 * 1024

    cat = ledgers.Catalog.local(tmp_path)
    r = cat.create_repo("lake")
    r.set_protected_branches([])
    fs = fsspec.filesystem("ledge", location=str(tmp_path))
    assert isinstance(fs, LedgeFileSystem)

    # Stream 5 MiB using 1 MiB blocks and verify buffer stays bounded (< 1 MiB) mid-write.
    block = 1024 * 1024
    chunk = bytes(range(256)) * (block // 256)
    with fs.open("ledge://lake/main/streamed.bin", "wb", block_size=block) as f:
        for _ in range(5):
            f.write(chunk)
            assert f.buffer.tell() < block
    assert fs.cat("ledge://lake/main/streamed.bin") == chunk * 5

    # Empty write via fsspec succeeds.
    with fs.open("ledge://lake/main/empty.bin", "wb"):
        pass
    assert fs.cat("ledge://lake/main/empty.bin") == b""

    # Exception after flushing >1 chunk discards the upload; nothing is staged.
    with (
        pytest.raises(RuntimeError, match="mid-write failure"),
        fs.open("ledge://lake/main/partial.bin", "wb", block_size=block) as f,
    ):
        f.write(chunk)
        f.write(chunk)
        raise RuntimeError("mid-write failure")
    assert not fs.exists("ledge://lake/main/partial.bin")

    # auto_commit=True still commits on clean close.
    auto_fs = fsspec.filesystem("ledge", location=str(tmp_path), auto_commit=True)
    with auto_fs.open("ledge://lake/main/auto.bin", "wb", block_size=block) as f:
        f.write(b"auto-data")
    assert r.log("main", 1)[0].message == "Write auto.bin"
    assert r.get("main", "auto.bin") == b"auto-data"


# ---- PY-05: Detailed diffs and typed metadata records ----------------------


def test_diff_and_uncommitted_detail(repo: ledgers.Repository) -> None:
    repo.put("main", "keep.txt", b"old", content_type="text/plain", metadata={"v": "1"})
    repo.put("main", "drop.txt", b"bye")
    base = repo.commit("main", "base")

    repo.put(
        "main",
        "keep.txt",
        b"new-content",
        content_type="text/plain",
        metadata={"v": "2"},
    )
    repo.put("main", "add.txt", b"hello")
    repo.delete("main", "drop.txt")

    # Default stays list[tuple[str, str]]
    assert repo.uncommitted("main") == [
        ("add.txt", "added"),
        ("drop.txt", "removed"),
        ("keep.txt", "changed"),
    ]

    # detail=True returns Change records with before/after ObjectStats
    staged = {c.path: c for c in repo.uncommitted("main", detail=True)}
    assert set(staged) == {"add.txt", "drop.txt", "keep.txt"}
    assert isinstance(staged["add.txt"], ledgers.Change)
    assert staged["add.txt"].kind == "added"
    assert staged["add.txt"].before is None
    assert staged["add.txt"].after is not None and staged["add.txt"].after.size == 5

    assert staged["drop.txt"].kind == "removed"
    assert staged["drop.txt"].before is not None and staged["drop.txt"].before.size == 3
    assert staged["drop.txt"].after is None

    changed = staged["keep.txt"]
    assert changed.kind == "changed"
    assert changed.before is not None and changed.after is not None
    assert changed.before.size == 3 and changed.before.metadata == {"v": "1"}
    assert changed.after.size == len(b"new-content") and changed.after.metadata == {
        "v": "2"
    }
    assert changed.before.checksum != changed.after.checksum
    assert changed.after.mtime.tzinfo == dt.timezone.utc

    head = repo.commit("main", "update")
    assert repo.diff(base, head) == [
        ("add.txt", "added"),
        ("drop.txt", "removed"),
        ("keep.txt", "changed"),
    ]

    detailed = {c.path: c for c in repo.diff(base, head, detail=True)}
    assert (
        detailed["keep.txt"].before is not None
        and detailed["keep.txt"].before.size == 3
    )
    assert detailed["keep.txt"].after is not None and detailed[
        "keep.txt"
    ].after.size == len(b"new-content")
    assert detailed["add.txt"]["kind"] == "added"
    assert detailed["drop.txt"]["after"] is None


def test_typed_records_attributes_utc_datetime_and_mapping_compat(
    repo: ledgers.Repository,
) -> None:
    repo.put(
        "main", "a.txt", b"abc", content_type="text/plain", metadata={"env": "test"}
    )
    cid = repo.commit("main", "initial", {"run": "1"}, author="alice@example.com")

    st = repo.stat("main", "a.txt")
    assert isinstance(st, ledgers.ObjectStat)
    assert st.path == "a.txt"
    assert st.size == 3
    assert st.content_type == "text/plain"
    assert st.metadata == {"env": "test"}
    assert isinstance(st.mtime, dt.datetime) and st.mtime.tzinfo == dt.timezone.utc
    assert st.mtime == dt.datetime(1970, 1, 1, tzinfo=dt.timezone.utc) + dt.timedelta(
        milliseconds=st.mtime_ms
    )
    # Mapping & dict compatibility (`isinstance(..., dict)`, `[]`, `get`, `in`, `{**st}`, `to_dict`, `json`, `pickle`)
    assert isinstance(st, dict)
    assert st["size"] == 3 and st.get("missing", "x") == "x"
    assert "checksum" in st and "nope" not in st and 123 not in st
    assert "mtime" not in st
    assert st.get(123, "x") == "x"
    assert {**st, "extra": 1}["size"] == 3
    assert (st | {"extra": 1}) == {**st, "extra": 1}
    assert ({"a": 1} | st)["size"] == 3
    assert st == st.to_dict()
    assert json.loads(json.dumps(st)) == st
    for proto in range(pickle.HIGHEST_PROTOCOL + 1):
        roundtripped = pickle.loads(pickle.dumps(st, protocol=proto))
        assert type(roundtripped) is ledgers.ObjectStat and roundtripped == st
    assert type(copy.copy(st)) is ledgers.ObjectStat and copy.copy(st) == st
    assert type(copy.deepcopy(st)) is ledgers.ObjectStat and copy.deepcopy(st) == st
    with pytest.raises(KeyError):
        _ = st["nope"]
    with pytest.raises(KeyError):
        _ = st[123]
    for mutate in (
        lambda: st.__setitem__("size", 99),
        lambda: st.__delitem__("size"),
        lambda: st.pop("size"),
        lambda: st.popitem(),
        lambda: st.clear(),
        lambda: st.update({"size": 99}),
        lambda: st.setdefault("x", 1),
        lambda: st.__ior__({"x": 1}),
        lambda: ledgers.ObjectStat(),
    ):
        with pytest.raises(TypeError):
            mutate()
    with pytest.raises(AttributeError):
        st.size = 99  # type: ignore[misc]
    with pytest.raises(AttributeError):
        st.extra = 1  # type: ignore[attr-defined]

    log = repo.log("main", 1)
    commit = log[0]
    assert isinstance(commit, ledgers.CommitInfo) and isinstance(commit, dict)
    assert commit.id == cid
    assert commit.message == "initial"
    assert commit.author == "alice@example.com"
    assert commit.metadata == {"run": "1"}
    assert "committed_at" not in commit
    assert (
        isinstance(commit.committed_at, dt.datetime)
        and commit.committed_at.tzinfo == dt.timezone.utc
    )
    assert commit.committed_at == dt.datetime(
        1970, 1, 1, tzinfo=dt.timezone.utc
    ) + dt.timedelta(milliseconds=commit.time_ms)
    assert commit["id"] == cid and commit == commit.to_dict()
    assert json.loads(json.dumps(log)) == log
    for proto in range(pickle.HIGHEST_PROTOCOL + 1):
        unpickled_commit = pickle.loads(pickle.dumps(commit, protocol=proto))
        assert (
            type(unpickled_commit) is ledgers.CommitInfo and unpickled_commit == commit
        )
        assert unpickled_commit.committed_at == commit.committed_at

    gc_rep = repo.gc(grace_seconds=0, dry_run=True)
    assert isinstance(gc_rep, ledgers.GcReport) and isinstance(gc_rep, dict)
    assert gc_rep.dry_run is True and gc_rep["dry_run"] is True
    assert gc_rep == gc_rep.to_dict()
    assert json.loads(json.dumps(gc_rep)) == gc_rep
    assert pickle.loads(pickle.dumps(gc_rep)) == gc_rep

    fsck_rep = repo.fsck(verify_data="all")
    assert isinstance(fsck_rep, ledgers.FsckReport) and isinstance(fsck_rep, dict)
    assert fsck_rep.problems == [] and fsck_rep.data_verified == 1
    assert fsck_rep["data_verified"] == 1 and fsck_rep == fsck_rep.to_dict()
    assert json.loads(json.dumps(fsck_rep)) == fsck_rep
    assert pickle.loads(pickle.dumps(fsck_rep)) == fsck_rep

    sig_rep = repo.verify_signatures("main")
    assert isinstance(sig_rep, ledgers.SignatureReport) and isinstance(sig_rep, dict)
    assert sig_rep.problems == [] and sig_rep.commits >= 1
    assert sig_rep["commits"] == sig_rep.commits and sig_rep == sig_rep.to_dict()
    assert json.loads(json.dumps(sig_rep)) == sig_rep
    assert pickle.loads(pickle.dumps(sig_rep)) == sig_rep

    # Detailed diff records are also JSON-serializable and picklable (including nested ObjectStats).
    changes = repo.diff("main~1", "main", detail=True)
    assert json.loads(json.dumps(changes)) == changes
    unpickled_changes = pickle.loads(pickle.dumps(changes))
    assert unpickled_changes == changes
    assert type(unpickled_changes[0]) is ledgers.Change
    assert type(unpickled_changes[0].after) is ledgers.ObjectStat


def test_records_dataframe_compat() -> None:
    repo = ledgers.Repository.in_memory(committer="bot")
    with repo.run_branch(
        "seed", merge_into="main", message="initial", metadata={"run": "1"}
    ) as b:
        repo.put(b, "a.bin", b"xyz")
    log = repo.log("main", 1)
    cid = log[0].id
    expected_cols = [
        "id",
        "message",
        "parents",
        "committer",
        "author",
        "time_ms",
        "metadata",
    ]

    pl = pytest.importorskip("polars")
    df_pl = pl.DataFrame(log)
    assert df_pl.columns == expected_cols
    assert df_pl["id"].to_list() == [cid]

    try:
        import pandas as pd  # type: ignore[import-not-found]
    except ImportError:
        pass
    else:
        df_pd = pd.DataFrame(log)
        assert list(df_pd.columns) == expected_cols
        assert df_pd["id"].tolist() == [cid]


# ---- PY-07: `with repo.run_branch(...)` context manager --------------------


def test_run_branch_happy_path_and_protected_main() -> None:
    repo = ledgers.Repository.in_memory(committer="etl-bot")
    assert repo.protected_branches() == ["main"]

    run = repo.run_branch(
        "run-42",
        merge_into="main",
        message="daily load",
        metadata={"job": "42"},
        author="alice@example.com",
    )
    assert isinstance(run, ledgers.RunBranch)
    assert (run.name, run.source, run.merge_into) == ("run-42", "main", "main")
    with run as branch:
        assert branch == "run-42"
        assert "run-42" in repo.branches()
        repo.put(branch, "out/data.csv", b"id\n1\n")
        assert repo.get("main", "out/data.csv") is None

    assert "run-42" not in repo.branches()
    assert run.commit_id is not None
    assert run.merge_commit_id is not None
    assert repo.get("main", "out/data.csv") == b"id\n1\n"
    head = repo.log("main", 1)[0]
    assert head.id == run.merge_commit_id
    assert head.author == "alice@example.com"
    assert head.metadata == {"job": "42"}

    # Writing via put_file / open_write to protected main raises BranchProtectedError.
    with pytest.raises(ledgers.BranchProtectedError):
        repo.put_file("main", "blocked.bin", io.BytesIO(b"no"))
    with (
        pytest.raises(ledgers.BranchProtectedError),
        repo.open_write("main", "blocked2.bin") as w,
    ):
        w.write(b"no")


def test_run_branch_edge_cases(repo: ledgers.Repository) -> None:
    repo.put("main", "shared.txt", b"v0")
    repo.commit("main", "seed")

    # 1. Exception or Ctrl-C with only uncommitted writes cleans up branch and leaves main untouched.
    for exc_cls in (RuntimeError, KeyboardInterrupt):
        name = f"run-err-{exc_cls.__name__.lower()}"
        with (
            pytest.raises(exc_cls, match="etl failed"),
            repo.run_branch(name, merge_into="main") as branch,
        ):
            repo.put(branch, "partial.txt", b"bad")
            raise exc_cls("etl failed")
        assert name not in repo.branches()
    assert repo.get("main", "partial.txt") is None

    # 1b. Exception or Ctrl-C (KeyboardInterrupt) NEVER deletes a branch that already has commits.
    for exc_cls in (RuntimeError, KeyboardInterrupt):
        name = f"run-committed-{exc_cls.__name__.lower()}"
        with (
            pytest.raises(exc_cls),
            repo.run_branch(name, merge_into="main") as branch,
        ):
            repo.put(branch, "step1.txt", b"saved")
            repo.commit(branch, "step 1 done")
            repo.put(branch, "step2.txt", b"in-flight")
            raise exc_cls("interrupted")
        assert name in repo.branches()
        assert repo.get(name, "step1.txt") == b"saved"
        assert repo.get("main", "step1.txt") is None
        repo.delete_branch(name)

    # 1c. Deleting the branch manually inside the block before raising never masks the exception.
    with (
        pytest.raises(RuntimeError, match="boom"),
        repo.run_branch("run-deleted-early", merge_into="main") as branch,
    ):
        repo.delete_branch(branch)
        raise RuntimeError("boom")

    # 2. delete_on_error=False keeps the branch for inspection.
    with (
        pytest.raises(RuntimeError),
        repo.run_branch(
            "run-keep-err", merge_into="main", delete_on_error=False
        ) as branch,
    ):
        repo.put(branch, "debug.txt", b"info")
        raise RuntimeError("inspect me")
    assert "run-keep-err" in repo.branches()
    assert repo.get("run-keep-err", "debug.txt") == b"info"
    repo.delete_branch("run-keep-err")

    # 3. delete_on_merge=False keeps the branch after merging.
    with repo.run_branch(
        "run-keep", merge_into="main", delete_on_merge=False
    ) as branch:
        repo.put(branch, "kept.txt", b"ok")
    assert "run-keep" in repo.branches()
    assert repo.get("main", "kept.txt") == b"ok"
    repo.delete_branch("run-keep")

    # 4. merge_into=None commits on the branch and keeps it.
    run_no_merge = repo.run_branch("run-staging", message="staged work")
    with run_no_merge as branch:
        repo.put(branch, "x.txt", b"1")
    assert "run-staging" in repo.branches()
    assert run_no_merge.commit_id is not None and run_no_merge.merge_commit_id is None
    assert repo.get("main", "x.txt") is None
    assert repo.get("run-staging", "x.txt") == b"1"
    repo.delete_branch("run-staging")

    # 5. Manual commit_files inside the block still merges cleanly.
    run_batch = repo.run_branch("run-batch", merge_into="main")
    with run_batch as branch:
        repo.commit_files(branch, {"batch.txt": b"done"}, "batch")
    assert "run-batch" not in repo.branches()
    assert run_batch.commit_id is None and run_batch.merge_commit_id is not None
    assert repo.get("main", "batch.txt") == b"done"

    # 6. No-op run cleans up cleanly without raising NoChangesError / NothingToMergeError.
    run_empty = repo.run_branch("run-empty", merge_into="main")
    with run_empty:
        pass
    assert "run-empty" not in repo.branches()
    assert run_empty.commit_id is None and run_empty.merge_commit_id is None

    # 7. Conflict on merge preserves the committed run branch so work isn't lost.
    with (
        pytest.raises(ledgers.ConflictError),
        repo.run_branch("run-conflict", merge_into="main") as branch,
    ):
        repo.put("main", "shared.txt", b"main-edit")
        repo.commit("main", "concurrent main edit")
        repo.put(branch, "shared.txt", b"branch-edit")
    assert "run-conflict" in repo.branches()
    assert repo.get("run-conflict", "shared.txt") == b"branch-edit"
    assert repo.get("main", "shared.txt") == b"main-edit"
    repo.delete_branch("run-conflict")

    # 8. strategy="source-wins" resolves conflicts cleanly.
    with repo.run_branch(
        "run-wins", merge_into="main", strategy="source-wins"
    ) as branch:
        repo.put("main", "shared.txt", b"main-edit-2")
        repo.commit("main", "concurrent main edit 2")
        repo.put(branch, "shared.txt", b"winner")
    assert "run-wins" not in repo.branches()
    assert repo.get("main", "shared.txt") == b"winner"

    # 9. Invalid strategy raises eagerly; re-entering raises InvalidArgumentError.
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.run_branch("bad", strategy="bogus")  # type: ignore[arg-type]
    with pytest.raises(ledgers.InvalidArgumentError), run_empty:
        pass


# ---- #415: ListEntry records & paginated list_iter / diff_iter -------------


def test_list_detail_returns_typed_list_entries(repo: ledgers.Repository) -> None:
    repo.put(
        "main",
        "dir/a.txt",
        b"alpha",
        content_type="text/plain",
        metadata={"k": "v"},
    )
    repo.put("main", "root.bin", b"0123")
    repo.commit("main", "seed")

    files = repo.list("main", recursive=True, detail=True)
    assert [e.path for e in files] == ["dir/a.txt", "root.bin"]
    first = files[0]
    assert isinstance(first, ledgers.ListEntry) and isinstance(first, dict)
    assert first.path == "dir/a.txt"
    assert first.type == "file"
    assert first.size == 5
    assert first.content_type == "text/plain"
    assert first.metadata == {"k": "v"}
    assert isinstance(first.checksum, str) and len(first.checksum) > 0
    assert isinstance(first.address, str) and len(first.address) > 0
    assert isinstance(first.mtime_ms, int)
    assert (
        isinstance(first.mtime, dt.datetime) and first.mtime.tzinfo == dt.timezone.utc
    )
    assert first.mtime == dt.datetime(
        1970, 1, 1, tzinfo=dt.timezone.utc
    ) + dt.timedelta(milliseconds=first.mtime_ms)
    assert first["size"] == 5 and first["address"] == first.address
    assert "mtime" not in first
    assert "ListEntry(" in repr(first) and "type='file'" in repr(first)
    assert first == first.to_dict()
    assert json.loads(json.dumps(files)) == files
    for proto in range(pickle.HIGHEST_PROTOCOL + 1):
        roundtripped = pickle.loads(pickle.dumps(first, protocol=proto))
        assert type(roundtripped) is ledgers.ListEntry and roundtripped == first
    assert type(copy.copy(first)) is ledgers.ListEntry and copy.copy(first) == first
    assert (
        type(copy.deepcopy(first)) is ledgers.ListEntry
        and copy.deepcopy(first) == first
    )
    for mutate in (
        lambda: first.__setitem__("size", 99),
        lambda: first.update({"size": 99}),
        lambda: ledgers.ListEntry(),
    ):
        with pytest.raises(TypeError):
            mutate()
    with pytest.raises(AttributeError):
        first.size = 99  # type: ignore[misc]

    # Non-recursive listing returns both directory and file ListEntry records
    top = repo.list("main", recursive=False, detail=True)
    assert [e.path for e in top] == ["dir/", "root.bin"]
    dir_entry = top[0]
    assert isinstance(dir_entry, ledgers.ListEntry) and isinstance(dir_entry, dict)
    assert dir_entry.path == "dir/"
    assert dir_entry.type == "directory"
    assert set(dir_entry.keys()) == {"path", "type"}
    assert dir_entry.size is None
    assert dir_entry.checksum is None
    assert dir_entry.content_type is None
    assert dir_entry.mtime_ms is None
    assert dir_entry.mtime is None
    assert dir_entry.metadata is None
    assert dir_entry.address is None
    assert repr(dir_entry) == "ListEntry(path='dir/', type='directory')"
    assert json.loads(json.dumps(dir_entry)) == dir_entry
    assert type(pickle.loads(pickle.dumps(dir_entry))) is ledgers.ListEntry

    # DataFrame compatibility (kept last so importorskip never hides directory checks)
    expected_cols = [
        "path",
        "type",
        "size",
        "checksum",
        "content_type",
        "mtime_ms",
        "metadata",
        "address",
    ]
    pl = pytest.importorskip("polars")
    df_pl = pl.DataFrame(files)
    assert df_pl.columns == expected_cols
    assert df_pl["path"].to_list() == ["dir/a.txt", "root.bin"]
    try:
        import pandas as pd  # type: ignore[import-not-found]
    except ImportError:
        pass
    else:
        df_pd = pd.DataFrame(files)
        assert list(df_pd.columns) == expected_cols
        assert df_pd["path"].tolist() == ["dir/a.txt", "root.bin"]


def test_list_iter_pagination_and_edge_cases(repo: ledgers.Repository) -> None:
    committed = {f"data/sub-{i % 3}/f{i:02d}.txt": f"v-{i}".encode() for i in range(12)}
    committed["top-a.txt"] = b"a"
    committed["top-b.txt"] = b"b"
    repo.commit_files("main", committed, "seed")
    # Mix in uncommitted add, modify, and delete on the branch.
    repo.put("main", "data/sub-0/f00.txt", b"modified")
    repo.put("main", "data/sub-3/staged.txt", b"new")
    repo.delete("main", "data/sub-1/f01.txt")

    for recursive in (True, False):
        for prefix in ("", "data/"):
            want_paths = repo.list("main", prefix, recursive=recursive, detail=False)
            want_detail = repo.list("main", prefix, recursive=recursive, detail=True)
            for page_size in (1, 2, 4, 1000):
                got_paths = list(
                    repo.list_iter(
                        "main",
                        prefix,
                        recursive=recursive,
                        detail=False,
                        page_size=page_size,
                    )
                )
                assert got_paths == want_paths
                got_detail = list(
                    repo.list_iter(
                        "main",
                        prefix,
                        recursive=recursive,
                        detail=True,
                        page_size=page_size,
                    )
                )
                assert got_detail == want_detail
                assert all(isinstance(e, ledgers.ListEntry) for e in got_detail)

    assert list(repo.list_iter("main", "no-such-prefix/")) == []
    it = repo.list_iter("main", page_size=2)
    assert iter(it) is it
    head = list(itertools.islice(it, 3))
    assert head == repo.list("main")[:3]

    for bad in (0, -1):
        with pytest.raises(ledgers.InvalidArgumentError):
            repo.list_iter("main", page_size=bad)

    missing = repo.list_iter("no-such-ref")
    with pytest.raises(ledgers.NotFoundError):
        next(missing)
    with pytest.raises(StopIteration):
        next(missing)


def test_diff_iter_pagination_pinning_and_edge_cases(repo: ledgers.Repository) -> None:
    base_files = {f"f{i:02d}.txt": f"old-{i}".encode() for i in range(8)}
    base = repo.commit_files("main", base_files, "base")

    repo.create_branch("dev", base)
    updates: dict[str, bytes | None] = {
        "f00.txt": b"new-0",
        "f01.txt": None,
        "f02.txt": b"new-2",
        "f03.txt": None,
    }
    for i in range(8, 16):
        updates[f"f{i:02d}.txt"] = f"added-{i}".encode()
    head = repo.commit_files("dev", updates, "changes")

    want_pairs = repo.diff(base, head, detail=False)
    want_detail = repo.diff(base, head, detail=True)
    assert len(want_pairs) == 12
    for page_size in (1, 2, 5, 1000):
        assert (
            list(repo.diff_iter(base, head, detail=False, page_size=page_size))
            == want_pairs
        )
        got_detail = list(repo.diff_iter(base, head, detail=True, page_size=page_size))
        assert got_detail == want_detail
        assert all(isinstance(c, ledgers.Change) for c in got_detail)

    assert list(repo.diff_iter(head, head)) == []

    # Refs are resolved once on the first page fetch, so moving "dev" mid-iteration
    # never mixes commits across pages.
    pinned = repo.diff_iter("main", "dev", page_size=2)
    assert iter(pinned) is pinned
    first_two = [next(pinned), next(pinned)]
    repo.commit_files("dev", {"z_later.txt": b"after"}, "later commit")
    rest = list(pinned)
    assert first_two + rest == want_pairs
    assert all(p != "z_later.txt" for p, _ in first_two + rest)

    for bad in (0, -1):
        with pytest.raises(ledgers.InvalidArgumentError):
            repo.diff_iter(base, head, page_size=bad)

    missing = repo.diff_iter("no-such-left", head)
    with pytest.raises(ledgers.NotFoundError):
        next(missing)
    with pytest.raises(StopIteration):
        next(missing)


def test_iterators_safe_under_concurrent_next(repo: ledgers.Repository) -> None:
    base_files = {f"f{i:03d}.txt": f"v-{i}".encode() for i in range(40)}
    base = repo.commit_files("main", base_files, "base")
    repo.create_branch("dev", base)
    head = repo.commit_files(
        "dev", {f"f{i:03d}.txt": f"new-{i}".encode() for i in range(40)}, "update"
    )

    def drain(it: object) -> list[object]:
        def pull(_: int) -> list[object]:
            return list(it)  # type: ignore[call-overload]

        with ThreadPoolExecutor(max_workers=4) as pool:
            chunks = list(pool.map(pull, range(4)))
        return [item for chunk in chunks for item in chunk]

    got_list = drain(repo.list_iter("main", page_size=2))
    assert sorted(got_list) == repo.list("main")
    assert len(got_list) == 40

    got_diff = drain(repo.diff_iter(base, head, page_size=2))
    assert sorted(got_diff) == repo.diff(base, head)
    assert len(got_diff) == 40
