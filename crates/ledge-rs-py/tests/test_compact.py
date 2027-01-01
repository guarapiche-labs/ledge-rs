"""Staging compaction via Python (design 0026, #39)."""

import ledgers


def test_compact_preserves_reads_status_reset_and_commit() -> None:
    repo = ledgers.Repository.in_memory()
    repo.create_branch("dev", "main")
    repo.put("dev", "a.txt", b"one")
    repo.put("dev", "b.txt", b"two")
    repo.put("dev", "sub/c.txt", b"three")

    repo.compact("dev")

    assert repo.get("dev", "a.txt") == b"one"
    assert repo.list("dev") == ["a.txt", "b.txt", "sub/c.txt"]
    assert [p for p, _ in repo.uncommitted("dev")] == ["a.txt", "b.txt", "sub/c.txt"]

    # Resetting a path invalidates compaction and drops the staged change.
    repo.reset("dev", path="a.txt")
    assert repo.get("dev", "a.txt") is None
    assert repo.list("dev") == ["b.txt", "sub/c.txt"]

    repo.commit("dev", "after compact")
    assert repo.get("dev", "a.txt") is None
    assert repo.get("dev", "b.txt") == b"two"
    assert repo.get("dev", "sub/c.txt") == b"three"
