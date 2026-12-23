import importlib.metadata
import tomllib
from pathlib import Path

import ledgers

# The workspace's Cargo.toml: release PRs bump the version there, so the test
# must not hardcode it (it failed on the v0.1.0 release PR, like #260 did).
WORKSPACE = Path(__file__).resolve().parents[3] / "Cargo.toml"


def test_version_matches_core() -> None:
    version = tomllib.loads(WORKSPACE.read_text())["workspace"]["package"]["version"]
    assert ledgers.__version__ == version
    # the wheel's metadata (maturin takes it from Cargo.toml) agrees too
    assert importlib.metadata.version("ledge-rs-py") == version
