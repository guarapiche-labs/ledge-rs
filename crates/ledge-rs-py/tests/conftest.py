"""Shared fixtures."""

import shutil
import socket
import subprocess
import tempfile
import time
import urllib.request
from collections.abc import Iterator
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]


@pytest.fixture(scope="session")
def server_url() -> Iterator[str]:
    """A real ledge-server (auth off) for the whole session; skipped without cargo."""
    if not shutil.which("cargo"):
        pytest.skip("cargo not available")
    subprocess.run(["cargo", "build", "-q", "-p", "ledge-rs-server"], cwd=ROOT, check=True)
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    with tempfile.TemporaryDirectory() as storage:
        proc = subprocess.Popen(
            [str(ROOT / "target/debug/ledge-server"), "--storage", storage, "--auth", "none",
             "--listen", f"127.0.0.1:{port}", "--metrics-listen", "127.0.0.1:0"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        url = f"http://127.0.0.1:{port}"
        for _ in range(100):
            try:
                urllib.request.urlopen(f"{url}/healthz", timeout=1)
                break
            except OSError:
                time.sleep(0.1)
        yield url
        proc.terminate()
        proc.wait(timeout=10)
