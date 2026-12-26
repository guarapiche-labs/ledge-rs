"""Repositories and catalogs in Azure Blob Storage (Azurite in CI).

Skipped unless AZURE_TEST_CONTAINER names an existing container on the
emulator (CI starts Azurite and creates it). LEDGE_REQUIRE_AZURE turns the
skip into an error, so CI can't pass by skipping.
"""

import os
import uuid

import pytest

import ledgers

CONTAINER = os.environ.get("AZURE_TEST_CONTAINER")
if os.environ.get("LEDGE_REQUIRE_AZURE") and not CONTAINER:
    raise RuntimeError("LEDGE_REQUIRE_AZURE is set but AZURE_TEST_CONTAINER is missing")
pytestmark = pytest.mark.skipif(not CONTAINER, reason="needs AZURE_TEST_CONTAINER (Azurite)")


def test_repository_round_trip() -> None:
    prefix = f"py/{uuid.uuid4().hex}"
    repo = ledgers.Repository.azure(CONTAINER, prefix, create=True, use_emulator=True)
    repo.create_branch("load")
    repo.commit_files("load", {"a.csv": b"x\n1\n"}, "load", expected_head="any")
    repo.merge("load", "main")
    again = ledgers.Repository.azure(CONTAINER, prefix, use_emulator=True)
    assert again.get("main", "a.csv") == b"x\n1\n"
    assert repr(again).startswith(f"<ledgers.Repository az://{CONTAINER}/{prefix}")


def test_catalog() -> None:
    prefix = f"py-catalog/{uuid.uuid4().hex}"
    catalog = ledgers.Catalog.azure(CONTAINER, prefix, use_emulator=True)
    assert catalog.repos() == []
    assert repr(catalog) == f"<ledgers.Catalog az://{CONTAINER}/{prefix}>"
    catalog.create_repo("bronze")
    assert "bronze" in catalog
    assert ledgers.Catalog.azure(CONTAINER, prefix, use_emulator=True).repos() == ["bronze"]
