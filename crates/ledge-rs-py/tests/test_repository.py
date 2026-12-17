"""Behavior of the Python API (in-memory store; no services needed)."""

import pytest

import ledgers


@pytest.fixture
def repo() -> ledgers.Repository:
    r = ledgers.Repository.in_memory()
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


def test_run_branch_pattern(repo: ledgers.Repository) -> None:
    """Milestone 1: a run writes to its own branch; only a successful run is merged, as one commit."""
    before = len(repo.log("main"))
    repo.create_branch("run-1")
    repo.commit_files("run-1", {f"out/part-{i}.parquet": b"x" * i for i in range(10)}, "run outputs")
    assert repo.list("main", "out/") == []
    repo.merge("run-1", "main")
    assert len(repo.log("main")) == before + 1
    assert len(repo.list("main", "out/")) == 10
    with pytest.raises(ledgers.NothingToMergeError):
        repo.merge("run-1", "main")


def test_conflicts_and_strategies(repo: ledgers.Repository) -> None:
    repo.put("main", "shared", b"base")
    repo.commit("main", "seed")
    repo.create_branch("a")
    repo.create_branch("b")
    repo.commit_files("a", {"shared": b"a"}, "a")
    repo.commit_files("b", {"shared": b"b"}, "b")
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
    repo.commit_files("dev", {"x": b"1"}, "x")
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
    repo.commit_files("tmp", {"junk": b"x"}, "junk")
    repo.delete_branch("tmp")
    assert repo.gc(grace_seconds=0)["data_deleted"] == 1
    assert repo.gc(grace_seconds=0, dry_run=False)["data_deleted"] == 1
    assert repo.gc(grace_seconds=0)["data_deleted"] == 0


def test_main_protected_by_default_and_author() -> None:
    repo = ledgers.Repository.in_memory(committer="ci-pipeline")
    assert repo.protected_branches() == ["main"]
    with pytest.raises(ledgers.BranchProtectedError):
        repo.put("main", "x", b"1")
    repo.create_branch("run")
    repo.commit_files("run", {"x": b"1"}, "out", author="alice@example.com")
    repo.merge("run", "main", author="alice@example.com")
    head = repo.log("main", 1)[0]
    assert (head["committer"], head["author"]) == ("ci-pipeline", "alice@example.com")
    assert repo.get("main", "x") == b"1"
