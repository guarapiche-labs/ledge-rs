import ledgers


def test_version_matches_core() -> None:
    assert ledgers.__version__ == "0.0.1"
