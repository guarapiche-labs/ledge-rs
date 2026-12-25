"""Behavior of the Python API (in-memory store; no services needed)."""

import uuid
from pathlib import Path

import pytest

import ledgers


@pytest.fixture(params=["embedded", "server"])
def repo(request: pytest.FixtureRequest) -> ledgers.Repository:
    """Every test below runs against both backends."""
    if request.param == "embedded":
        r = ledgers.Repository.in_memory()
    else:
        url = request.getfixturevalue("server_url")
        r = ledgers.Repository.connect(url, f"t-{uuid.uuid4().hex[:12]}", create=True)
    r.set_protected_branches([])  # these tests write to main directly
    return r


def test_put_get_commit_and_isolation(repo: ledgers.Repository) -> None:
    repo.put("main", "a.txt", b"1")
    assert repo.get("main", "a.txt") == b"1"
    assert repo.uncommitted("main") == [("a.txt", "added")]
    c = repo.commit("main", "first", {"run": "42"})
    assert repo.log("main")[0]["metadata"] == {"run": "42"}
    assert repo.get(c, "a.txt") == b"1"

    repo.create_branch("dev")
    repo.put("dev", "a.txt", b"2")
    repo.commit("dev", "change")
    assert repo.get("main", "a.txt") == b"1"
    assert repo.get("dev", "a.txt") == b"2"
    assert repo.diff("main", "dev") == [("a.txt", "changed")]
    assert repo.get("main", "missing") is None


def test_log_of_a_path(repo: ledgers.Repository) -> None:
    """Path history (design 0008): only the commits that changed the path."""
    repo.put("main", "data/a.csv", b"1")
    repo.commit("main", "add a")
    repo.put("main", "b.txt", b"1")
    repo.commit("main", "add b")
    repo.put("main", "data/a.csv", b"2")
    repo.commit("main", "change a")
    assert [c["message"] for c in repo.log("main", path="data/a.csv")] == ["change a", "add a"]
    assert [c["message"] for c in repo.log("main", path="data/")] == ["change a", "add a"]
    assert [c["message"] for c in repo.log("main", 1, path="data")] == ["change a"]
    assert repo.log("main", path="nope") == []


def test_ranged_reads(repo: ledgers.Repository) -> None:
    """get(..., start, end) is get(...)[start:end], fetching only the range (#118)."""
    data = bytes(range(100))
    repo.put("main", "a.bin", data)
    repo.commit("main", "a")
    for start, end in [(10, 20), (90, None), (-5, None), (98, 500), (0, 1), (100, None), (200, 300), (7, 7), (None, 3)]:
        assert repo.get("main", "a.bin", start, end) == data[start:end], (start, end)
    assert repo.get("main", "nope", 0, 1) is None
    with pytest.raises(ValueError):
        repo.get("main", "a.bin", -5, 10)
    with pytest.raises(ledgers.NotFoundError):
        repo.get("no-such-branch", "a.bin", 0, 1)


def test_diff_rows(repo: ledgers.Repository) -> None:
    """Row-level diffs (design 0009), as Arrow for Polars and as Python rows."""
    repo.put("main", "people.csv", b"id,name\n1,Ada\n2,Grace\n2,Grace\n")
    repo.put("main", "notes.txt", b"x")
    repo.commit("main", "v1")
    repo.put("main", "people.csv", b"id,name\n1,Ada\n2,Grace\n3,Edsger\n")
    repo.commit("main", "v2")
    d = repo.diff_rows("main~1", "main", "people.csv")
    assert d.columns == ["id", "name"]
    assert d.removed.to_pylist() == [{"id": 2, "name": "Grace"}]  # one of the two duplicates
    assert d.added.to_pylist() == [{"id": 3, "name": "Edsger"}]
    assert len(d.added) == 1 and bool(d)
    assert not repo.diff_rows("main", "main", "people.csv")
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.diff_rows("main~1", "main", "notes.txt")
    with pytest.raises(ledgers.NotFoundError):
        repo.diff_rows("main~1", "main", "nope.csv")

    pl = pytest.importorskip("polars")
    added = pl.DataFrame(d.added)  # Arrow PyCapsule stream
    assert added.to_dicts() == [{"id": 3, "name": "Edsger"}]
    assert added.schema["id"] == pl.Int64


def test_run_branch_pattern(repo: ledgers.Repository) -> None:
    """Milestone 1: a run writes to its own branch; only a successful run is merged, as one commit."""
    before = len(repo.log("main"))
    repo.create_branch("run-1")
    head = repo.resolve("run-1")
    repo.commit_files("run-1", {f"out/part-{i}.parquet": b"x" * i for i in range(10)}, "run outputs", expected_head=head)
    assert repo.list("main", "out/") == []
    repo.merge("run-1", "main")
    assert len(repo.log("main")) == before + 1
    assert len(repo.list("main", "out/")) == 10
    with pytest.raises(ledgers.NothingToMergeError):
        repo.merge("run-1", "main")


def test_expected_head(repo: ledgers.Repository) -> None:
    """Design 0017: two writers from the same head can't silently overwrite each other."""
    repo.create_branch("dev")
    base = repo.resolve("dev")
    first = repo.commit_files("dev", {"orders.csv": b"a", "p=1/x": b"1"}, "first", expected_head=base)
    # A writer of other paths is unaffected.
    repo.commit_files("dev", {"p=2/x": b"2"}, "other", expected_head=base)
    head = repo.resolve("dev")
    with pytest.raises(ledgers.HeadMovedError) as e:
        repo.commit_files("dev", {"orders.csv": b"b", "p=3/x": b"3"}, "late", expected_head=base)
    assert isinstance(e.value, ledgers.ConflictError)  # existing handlers catch it
    assert e.value.paths == ["orders.csv"] == e.value.args[1]
    assert (e.value.expected, e.value.head) == (base, head)
    assert f"moved from {base} to {head}" in str(e.value)
    assert repo.get("dev", "orders.csv") == b"a" and repo.get("dev", "p=3/x") is None
    with pytest.raises(ledgers.HeadMovedError) as e:
        repo.commit_files("dev", {"p=4/x": b"4"}, "exact", expected_head=first, check="exact")
    assert e.value.paths == []
    repo.commit_files("dev", {"orders.csv": b"c"}, "now", expected_head=head, check="exact")
    repo.commit_files("dev", {"orders.csv": b"d"}, "no check", expected_head="any")
    assert repo.get("dev", "orders.csv") == b"d"
    for bad in ({"expected_head": "dev"}, {"expected_head": "any", "check": "paths"}, {"expected_head": head, "check": "x"}):
        with pytest.raises(ledgers.InvalidArgumentError):
            repo.commit_files("dev", {"y": b"1"}, "bad", **bad)
    with pytest.raises(TypeError):  # required
        repo.commit_files("dev", {"y": b"1"}, "missing")  # type: ignore[call-arg]


def test_conflicts_and_strategies(repo: ledgers.Repository) -> None:
    repo.put("main", "shared", b"base")
    repo.commit("main", "seed")
    repo.create_branch("a")
    repo.create_branch("b")
    repo.commit_files("a", {"shared": b"a"}, "a", expected_head="any")
    repo.commit_files("b", {"shared": b"b"}, "b", expected_head="any")
    repo.merge("a", "main")
    head = repo.resolve("main")
    with pytest.raises(ledgers.ConflictError) as e:
        repo.merge("b", "main")
    assert e.value.args[1] == ["shared"]
    assert repo.resolve("main") == head
    repo.merge("b", "main", strategy="source-wins")
    assert repo.get("main", "shared") == b"b"


def test_errors_are_typed(repo: ledgers.Repository) -> None:
    with pytest.raises(ledgers.NotFoundError):
        repo.create_branch("x", "no-such-ref")
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.create_branch("bad name")
    with pytest.raises(ledgers.NoChangesError):
        repo.commit("main", "nothing")
    repo.create_branch("dev")
    repo.commit_files("dev", {"x": b"1"}, "x", expected_head="any")
    repo.put("main", "dirty", b"1")
    with pytest.raises(ledgers.DirtyBranchError):
        repo.merge("dev", "main")
    assert issubclass(ledgers.ConflictError, ledgers.LedgeError)


def test_local_repository_shared_between_handles(tmp_path) -> None:
    a = ledgers.Repository.local(tmp_path, "repo", create=True)
    a.set_protected_branches([])
    a.put("main", "t.parquet", b"x", content_type="application/vnd.apache.parquet", metadata={"rows": "1"})
    a.commit("main", "c")
    b = ledgers.Repository.local(tmp_path, "repo")
    st = b.stat("main", "t.parquet")
    assert st is not None and st["metadata"] == {"rows": "1"} and st["size"] == 1
    assert b.get("main~0", "t.parquet") == b"x"
    with pytest.raises(ledgers.AlreadyExistsError):
        ledgers.Repository.local(tmp_path, "repo", create=True)


def test_reset_and_revert(repo: ledgers.Repository) -> None:
    repo.put("main", "a", b"1")
    first = repo.commit("main", "first")
    repo.put("main", "a", b"2")
    repo.commit("main", "second")
    repo.revert("main", "main")
    assert repo.get("main", "a") == b"1"
    repo.put("main", "x", b"x")
    repo.put("main", "y/1", b"y")
    repo.reset("main", path="x")
    assert repo.uncommitted("main") == [("y/1", "added")]
    repo.reset("main")
    assert repo.uncommitted("main") == []
    assert repo.reset_hard("main", first[:8]) == first
    assert repo.get("main", "a") == b"1"


def test_gc_dry_run_then_delete(repo: ledgers.Repository) -> None:
    repo.create_branch("tmp")
    repo.commit_files("tmp", {"junk": b"x"}, "junk", expected_head="any")
    repo.delete_branch("tmp")
    assert repo.gc(grace_seconds=0)["data_deleted"] == 1
    assert repo.gc(grace_seconds=0, dry_run=False)["data_deleted"] == 1
    assert repo.gc(grace_seconds=0)["data_deleted"] == 0


def test_a_collected_commit_is_refused(repo: ledgers.Repository) -> None:
    # Design 0016 (#262): once GC deletes any of a commit's data, it is gone.
    repo.create_branch("tmp")
    gone = repo.commit_files("tmp", {"f": b"precious"}, "add f", expected_head="any")
    repo.delete_branch("tmp")
    assert repo.gc(grace_seconds=0, dry_run=False)["commits_retired"] == 1
    with pytest.raises(ledgers.CommitCollectedError) as e:
        repo.create_branch("revived", gone)
    # Existing handlers keep working: it is also a NotFoundError and a FileNotFoundError.
    assert isinstance(e.value, ledgers.NotFoundError)
    assert isinstance(e.value, FileNotFoundError)
    assert "revived" not in repo.branches()


def test_main_protected_by_default_and_author() -> None:
    repo = ledgers.Repository.in_memory(committer="ci-pipeline")
    assert repo.protected_branches() == ["main"]
    with pytest.raises(ledgers.BranchProtectedError):
        repo.put("main", "x", b"1")
    repo.create_branch("run")
    repo.commit_files("run", {"x": b"1"}, "out", author="alice@example.com", expected_head="any")
    repo.merge("run", "main", author="alice@example.com")
    head = repo.log("main", 1)[0]
    assert (head["committer"], head["author"]) == ("ci-pipeline", "alice@example.com")
    assert repo.get("main", "x") == b"1"


def test_tags_and_remote_errors(repo: ledgers.Repository) -> None:
    repo.put("main", "a", b"1")
    c = repo.commit("main", "c")
    repo.create_tag("v1", "main")
    assert repo.tags() == {"v1": c}
    repo.delete_tag("v1")
    assert repo.tags() == {}
    with pytest.raises(ledgers.NotFoundError):
        repo.get("no-such-branch", "a")
    assert repo.get("main", "missing") is None


def test_connect_errors(server_url: str) -> None:
    with pytest.raises(ledgers.NotFoundError):
        ledgers.Repository.connect(server_url, "does-not-exist")
    with pytest.raises(ledgers.InvalidArgumentError):
        ledgers.Repository.connect(server_url, "x", token="t", access_key_id="a", secret="s")


@pytest.fixture(params=["embedded", "server"])
def catalog(request: pytest.FixtureRequest, tmp_path: Path) -> ledgers.Catalog:
    if request.param == "embedded":
        return ledgers.Catalog.local(tmp_path)
    return ledgers.Catalog.connect(request.getfixturevalue("server_url"))


def test_catalog_holds_many_repositories(catalog: ledgers.Catalog) -> None:
    names = [f"{layer}-{uuid.uuid4().hex[:8]}" for layer in ("bronze", "silver", "gold")]
    for n in names:
        catalog.create_repo(n)
    assert set(names) <= set(catalog.repos())
    assert names[0] in catalog

    bronze = catalog.repo(names[0])
    bronze.set_protected_branches([])
    bronze.commit_files("main", {"raw.csv": b"a\n1\n"}, "load", expected_head="any")
    assert catalog.repo(names[0]).get("main", "raw.csv") == b"a\n1\n"
    assert catalog.repo(names[1]).list("main") == []  # repositories are isolated

    with pytest.raises(ledgers.AlreadyExistsError):
        catalog.create_repo(names[0])
    with pytest.raises(ledgers.InvalidArgumentError):
        catalog.create_repo("Bad_Name")
    catalog.delete_repo(names[2])
    assert names[2] not in catalog
    with pytest.raises(ledgers.NotFoundError):
        catalog.repo(names[2])


def test_embedded_catalog_layout_is_served_by_ledge_server(tmp_path: Path) -> None:
    """A directory written through Catalog.local is what ledge-server serves."""
    cat = ledgers.Catalog.local(tmp_path)
    bronze = cat.create_repo("bronze")
    bronze.set_protected_branches([])
    bronze.commit_files("main", {"x": b"1"}, "init", expected_head="any")
    assert (tmp_path / "repos" / "bronze").is_dir()
    assert ledgers.Catalog.local(tmp_path).repo("bronze").get("main", "x") == b"1"


def test_filesystem_operations() -> None:
    """Design 0006: copy, move, recursive delete and one-level listings."""
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"raw/2026/a.csv": b"a", "raw/2026/b.csv": b"b", "raw/readme": b"r"}, "raw", expected_head="any")
    assert repo.list("dev", "raw", recursive=False) == ["raw/2026/", "raw/readme"]
    assert repo.list("dev", recursive=False) == ["raw/"]
    assert repo.copy("dev", "raw/2026", "archive/2026", recursive=True) == 2
    assert repo.move("dev", "raw/readme", "README") == 1
    assert repo.delete("dev", "raw", recursive=True) == 2
    assert repo.delete("dev", "raw", recursive=True) == 0
    assert repo.delete("dev", "README") is None
    repo.commit("dev", "reorganise")
    assert repo.list("dev") == ["archive/2026/a.csv", "archive/2026/b.csv"]
    assert repo.copy("dev", "raw/readme", "restored", source_ref="dev~1") == 1
    assert repo.get("dev", "restored") == b"r"
    with pytest.raises(ledgers.NotFoundError):
        repo.copy("dev", "archive", "x")
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.copy("dev", "archive", "archive/inner", recursive=True)


def test_fsck() -> None:
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"a.csv": b"x\n1\n"}, "load", expected_head="any")
    report = repo.fsck(verify_data="all")
    assert report["problems"] == []
    assert report["data_verified"] == 1
    assert repo.fsck(sample=0.5)["problems"] == []
    with pytest.raises(ledgers.InvalidArgumentError):
        repo.fsck(verify_data="all", sample=0.1)


def test_verify_signatures_unsigned_history() -> None:
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev")
    repo.commit_files("dev", {"a": b"1"}, "a", expected_head="any")
    report = repo.verify_signatures("dev")
    assert report["problems"] == []
    assert (report["signed"], report["trusted_keys"]) == (0, 0)
