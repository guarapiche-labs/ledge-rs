"""The marimo demo runs end to end as a script."""

import os
import subprocess
import sys
from pathlib import Path

import pytest

DEMO = Path(__file__).resolve().parents[3] / "examples" / "python" / "demo.py"


def test_demo_runs(tmp_path: Path) -> None:
    pytest.importorskip("marimo")
    pytest.importorskip("polars")
    env = {**os.environ, "LEDGE_DEMO_DIR": str(tmp_path / "lake")}
    subprocess.run([sys.executable, str(DEMO)], env=env, check=True, cwd=tmp_path)

    import ledgers

    silver = ledgers.Catalog.local(tmp_path / "lake").repo("silver")
    assert silver.list("main") == ["customers.csv", "regions.csv"]
    assert silver.branches() == ["main"]
    merge = silver.log("main")[0]
    assert merge["message"] == "Merge enrich-customers"
    assert merge["author"] == "reviewer@example.com"
