"""The stub's docstrings match the compiled module's (the Rust doc comments).

The docs site reads `_ledgers.pyi` statically (#71). If this fails, run
`crates/ledge-rs-py/tools/sync_stub_docs.py` and commit the stub.
"""

import importlib.util
import re
from pathlib import Path

import ledgers
import ledgers._ledgers

TOOL = Path(__file__).resolve().parents[1] / "tools" / "sync_stub_docs.py"
API_MD = Path(__file__).resolve().parents[3] / "docs" / "python" / "api.md"


def test_stub_docstrings_match_the_rust_doc_comments():
    spec = importlib.util.spec_from_file_location("sync_stub_docs", TOOL)
    tool = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tool)
    source = tool.STUB.read_text()
    assert tool.synced(source, ledgers._ledgers) == source, (
        "_ledgers.pyi is out of date with the Rust doc comments; "
        "run crates/ledge-rs-py/tools/sync_stub_docs.py"
    )


def test_api_md_covers_all_public_exports():
    text = API_MD.read_text()
    documented = set(re.findall(r"^:::\s+ledgers\.(\w+)\s*$", text, re.MULTILINE))
    expected = set(ledgers.__all__) - {"__version__"}
    missing = sorted(expected - documented)
    assert not missing, f"docs/python/api.md is missing public exports: {missing}"
