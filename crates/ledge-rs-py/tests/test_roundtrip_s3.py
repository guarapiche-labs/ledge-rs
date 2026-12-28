"""Milestone 1: data written from Rust reads back from Python, and the reverse.

Needs an S3 endpoint (CI starts RustFS) and cargo; skipped otherwise.
"""

import os
import shutil
import subprocess
import uuid
from pathlib import Path

import pytest

import ledgers

ENDPOINT = os.environ.get("S3_ENDPOINT")
if os.environ.get("LEDGE_REQUIRE_S3") and not (ENDPOINT and shutil.which("cargo")):
    raise RuntimeError("LEDGE_REQUIRE_S3 is set but S3_ENDPOINT or cargo is missing")
pytestmark = pytest.mark.skipif(not ENDPOINT or not shutil.which("cargo"), reason="needs S3_ENDPOINT and cargo")
ROOT = Path(__file__).resolve().parents[3]


def rust(*args: str) -> str:
    cmd = ["cargo", "run", "-q", "-p", "ledge-rs-core", "--features", "s3", "--example", "roundtrip", "--", *args]
    return subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def open_repo(prefix: str, create: bool) -> ledgers.Repository:
    return ledgers.Repository.s3(
        os.environ.get("S3_BUCKET", "ledge-test"),
        prefix,
        create=create,
        endpoint=ENDPOINT,
        allow_http=True,
        region=os.environ.get("AWS_REGION", "us-east-1"),
    )


def test_python_writes_rust_reads() -> None:
    prefix = f"roundtrip/py-{uuid.uuid4().hex}"
    repo = open_repo(prefix, create=True)
    repo.set_protected_branches([])  # the round trip commits to main
    repo.commit_files("main", {"from-python.txt": "héllo from Python".encode()}, "written from Python", expected_head="any")
    assert rust("read", prefix, "main", "from-python.txt") == "héllo from Python"


def test_rust_writes_python_reads() -> None:
    prefix = f"roundtrip/rs-{uuid.uuid4().hex}"
    commit = rust("write", prefix, "from-rust.txt", "héllo from Rust").strip()
    repo = open_repo(prefix, create=False)
    assert repo.get("main", "from-rust.txt") == "héllo from Rust".encode()
    assert repo.resolve("main") == commit
    assert repo.log("main")[0]["committer"] == "rust-roundtrip"
