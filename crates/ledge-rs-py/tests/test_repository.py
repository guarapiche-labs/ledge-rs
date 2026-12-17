"""Behavior of the Python API (in-memory store; no services needed)."""

import pytest

import ledgers


@pytest.fixture
def repo() -> ledgers.Repository:
    return ledgers.Repository.in_memory()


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
