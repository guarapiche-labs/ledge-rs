"""The stub's docstrings match the compiled module's (the Rust doc comments).

The docs site reads `_ledgers.pyi` statically (#71). If this fails, run
`crates/ledge-rs-py/tools/sync_stub_docs.py` and commit the stub.
"""

import importlib.util
from pathlib import Path

import ledgers._ledgers

TOOL = Path(__file__).resolve().parents[1] / "tools" / "sync_stub_docs.py"


def test_stub_docstrings_match_the_rust_doc_comments():
    spec = importlib.util.spec_from_file_location("sync_stub_docs", TOOL)
    tool = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tool)
    source = tool.STUB.read_text()
    assert tool.synced(source, ledgers._ledgers) == source, (
        "_ledgers.pyi is out of date with the Rust doc comments; "
        "run crates/ledge-rs-py/tools/sync_stub_docs.py"
    )
