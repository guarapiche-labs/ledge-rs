"""ledge:// through fsspec (design 0010): pandas, Polars and plain fsspec."""

import uuid
from pathlib import Path

import pytest

import ledgers

fsspec = pytest.importorskip("fsspec")

from ledgers.fs import LedgeFileSystem  # noqa: E402


@pytest.fixture(params=["embedded", "server"])
def opts(request: pytest.FixtureRequest, tmp_path: Path) -> dict:
    """storage_options for a catalog with a `silver` repository (unique name per test)."""
    if request.param == "embedded":
        catalog = ledgers.Catalog.local(tmp_path)
        location = str(tmp_path)
    else:
        location = request.getfixturevalue("server_url")
        catalog = ledgers.Catalog.connect(location)
    name = f"silver-{uuid.uuid4().hex[:8]}"
    repo = catalog.create_repo(name)
    repo.set_protected_branches([])
    repo.commit_files(
        "main",
        {"customers.csv": b"id,name\n1,Ada\n2,Grace\n", "raw/2026/a.json": b'{"x":1}\n', "raw/b.txt": b"b"},
        "load",
    )
    repo.create_branch("feature")
    return {"location": location, "repo": name}


def fs_of(opts: dict, **kw) -> LedgeFileSystem:
    return fsspec.filesystem("ledge", location=opts["location"], **kw)


def test_registered_for_the_protocol() -> None:
    assert fsspec.get_filesystem_class("ledge") is LedgeFileSystem


def test_listing_and_info(opts: dict) -> None:
    fs, r = fs_of(opts), opts["repo"]
    assert r in fs.ls("ledge://", detail=False)
    assert set(fs.ls(f"ledge://{r}", detail=False)) == {f"{r}/feature", f"{r}/main"}
    assert fs.ls(f"ledge://{r}/main", detail=False) == [f"{r}/main/customers.csv", f"{r}/main/raw"]
    assert fs.ls(f"{r}/main/raw", detail=False) == [f"{r}/main/raw/2026", f"{r}/main/raw/b.txt"]
    info = fs.info(f"ledge://{r}/main/customers.csv")
    assert (info["type"], info["size"]) == ("file", 22)
    assert fs.info(f"ledge://{r}/main/raw")["type"] == "directory"
    assert fs.isdir(f"ledge://{r}/main") and fs.isfile(f"ledge://{r}/main/raw/b.txt")
    assert not fs.exists(f"ledge://{r}/main/nope")
    assert not fs.exists(f"ledge://{r}/no-such-branch/x")
    assert sorted(fs.find(f"ledge://{r}/main/raw")) == [f"{r}/main/raw/2026/a.json", f"{r}/main/raw/b.txt"]
    assert fs.glob(f"ledge://{r}/main/raw/*.txt") == [f"{r}/main/raw/b.txt"]
    with pytest.raises(FileNotFoundError):
        fs.info(f"ledge://{r}/main/nope")
    with pytest.raises(FileNotFoundError):
        fs.ls("ledge://no-such-repo")


def test_read_at_any_ref(opts: dict) -> None:
    fs, r = fs_of(opts), opts["repo"]
    assert fs.cat(f"ledge://{r}/main/customers.csv") == b"id,name\n1,Ada\n2,Grace\n"
    with fs.open(f"ledge://{r}/main/customers.csv") as f:
        assert f.read(2) == b"id"
        f.seek(8)
        assert f.read(5) == b"1,Ada"
    fs.pipe(f"ledge://{r}/main/customers.csv", b"id,name\n")
    fs.commit(f"ledge://{r}/main", "truncate")
    assert fs.cat(f"ledge://{r}/main~1/customers.csv").startswith(b"id,name\n1,Ada")
    assert fs.cat(f"ledge://{r}/main/customers.csv") == b"id,name\n"


def test_writes_are_staged_until_commit(opts: dict) -> None:
    fs, r = fs_of(opts), opts["repo"]
    repo = ledgers.Catalog.local(opts["location"]).repo(r) if "://" not in opts["location"] else (
        ledgers.Catalog.connect(opts["location"]).repo(r)
    )
    with fs.open(f"ledge://{r}/feature/out/x.csv", "wb") as f:
        f.write(b"a\n")
        f.write(b"1\n")
    assert repo.uncommitted("feature") == [("out/x.csv", "added")]
    assert fs.cat(f"ledge://{r}/feature/out/x.csv") == b"a\n1\n"  # branches show uncommitted writes
    assert not fs.exists(f"ledge://{r}/main/out/x.csv")
    commit = fs.commit(f"ledge://{r}/feature", "outputs")
    assert repo.log("feature", 1)[0]["id"] == commit
    with pytest.raises(ValueError):
        fs.commit(f"ledge://{r}/feature/out", "not a branch")

    # copies and moves are metadata-only; rm -r deletes a directory
    fs.cp(f"ledge://{r}/feature/out/x.csv", f"ledge://{r}/feature/out/y.csv")
    fs.cp(f"ledge://{r}/main/customers.csv", f"ledge://{r}/feature/c.csv")  # from another ref
    fs.mv(f"ledge://{r}/feature/out", f"ledge://{r}/feature/final", recursive=True)
    assert fs.ls(f"ledge://{r}/feature/final", detail=False) == [f"{r}/feature/final/x.csv", f"{r}/feature/final/y.csv"]
    assert fs.cat(f"ledge://{r}/feature/c.csv") == b"id,name\n1,Ada\n2,Grace\n"
    with pytest.raises(IsADirectoryError):
        fs.rm(f"ledge://{r}/feature/final")
    fs.rm(f"ledge://{r}/feature/final", recursive=True)
    assert not fs.exists(f"ledge://{r}/feature/final")
    fs.rm(f"ledge://{r}/feature/c.csv")
    assert {p for p, _ in repo.uncommitted("feature")} == {"out/x.csv"}  # back to the committed file, deleted


def test_auto_commit(opts: dict) -> None:
    fs, r = fs_of(opts, auto_commit=True), opts["repo"]
    fs.pipe(f"ledge://{r}/feature/a.txt", b"1")
    fs.rm(f"ledge://{r}/feature/raw", recursive=True)
    log = LedgeFileSystem(location=opts["location"]).catalog.repo(r).log("feature", 3)
    assert [c["message"] for c in log[:2]] == ["Delete raw", "Write a.txt"]


def test_writes_need_a_branch(opts: dict) -> None:
    fs, r = fs_of(opts), opts["repo"]
    repo = fs.catalog.repo(r)
    head = repo.resolve("main")
    with pytest.raises(ledgers.LedgeError):
        fs.pipe(f"ledge://{r}/{head}/x", b"1")


def test_configuration(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("LEDGE_CATALOG", raising=False)
    with pytest.raises(ValueError, match="LEDGE_CATALOG"):
        LedgeFileSystem()
    with pytest.raises(ValueError, match="catalog"):
        LedgeFileSystem(location="s3://bucket/prefix")
    cat = ledgers.Catalog.in_memory()
    cat.create_repo("lake")
    assert fsspec.filesystem("ledge", catalog=cat).ls("ledge://", detail=False) == ["lake"]


def test_env_location(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    ledgers.Catalog.local(tmp_path).create_repo("lake")
    monkeypatch.setenv("LEDGE_CATALOG", str(tmp_path))
    assert LedgeFileSystem().ls("", detail=False) == ["lake"]


def test_polars(opts: dict) -> None:
    """Polars reads fsspec file objects (its native readers don't dispatch custom protocols)."""
    pl = pytest.importorskip("polars")
    r = opts["repo"]
    with fsspec.open(f"ledge://{r}/main/customers.csv", location=opts["location"]) as f:
        df = pl.read_csv(f)
    assert df["name"].to_list() == ["Ada", "Grace"]
    with fsspec.open(f"ledge://{r}/feature/customers.parquet", "wb", location=opts["location"]) as f:
        df.write_parquet(f)
    with fsspec.open(f"ledge://{r}/feature/customers.parquet", location=opts["location"]) as f:
        assert pl.read_parquet(f).equals(df)


def test_pandas(opts: dict) -> None:
    pd = pytest.importorskip("pandas")
    pytest.importorskip("pyarrow")
    r = opts["repo"]
    storage = {"location": opts["location"]}
    df = pd.read_csv(f"ledge://{r}/main/customers.csv", storage_options=storage)
    df.to_parquet(f"ledge://{r}/feature/x.parquet", storage_options=storage)
    back = pd.read_parquet(f"ledge://{r}/feature/x.parquet", storage_options=storage)
    assert back.equals(df)


def test_example_runs() -> None:
    import subprocess
    import sys

    pytest.importorskip("pandas")
    pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    example = Path(__file__).resolve().parents[3] / "examples" / "python" / "fsspec_example.py"
    out = subprocess.run([sys.executable, str(example)], check=True, capture_output=True, text=True).stdout
    assert "Merge run-1 into main" in out
