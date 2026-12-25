"""The wall's engines import nothing outside the standard library (#316).

wall.py, lock.py and workflow.py run in every harness hook with the machine's
`python3`, and fail closed: a missing third-party module would block every
agent tool call. Their tests may run under pytest; the engines themselves
must never import it, or anything else that isn't in the standard library.
Run: mise run tools:test
"""

import ast
import sys
from pathlib import Path

import pytest

TOOLS = Path(__file__).resolve().parent
ENGINES = [
    TOOLS / "clean-room" / "wall.py",
    TOOLS / "clean-room" / "lock.py",
    TOOLS / "guardrails" / "workflow.py",
]


def imported_modules(path: Path) -> set[str]:
    """Top-level names of every module `path` imports, anywhere in the file."""
    names = set()
    for node in ast.walk(ast.parse(path.read_text(), str(path))):
        if isinstance(node, ast.Import):
            names.update(a.name.split(".")[0] for a in node.names)
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            names.add(node.module.split(".")[0])
    return names


@pytest.mark.parametrize("engine", ENGINES, ids=lambda p: p.name)
def test_engine_imports_only_the_standard_library(engine: Path):
    siblings = {p.stem for p in engine.parent.glob("*.py")}
    outside = {
        m
        for m in imported_modules(engine)
        if m not in sys.stdlib_module_names and m != "__future__" and m not in siblings
    }
    assert not outside, f"{engine.relative_to(TOOLS)} imports {sorted(outside)}"


def test_the_check_catches_a_third_party_import(tmp_path: Path):
    p = tmp_path / "engine.py"
    p.write_text("import os\ntry:\n    import pytest\nexcept ImportError:\n    pass\nfrom yaml import safe_load\n")
    assert imported_modules(p) >= {"os", "pytest", "yaml"}
    assert {"pytest", "yaml"} - set(sys.stdlib_module_names) == {"pytest", "yaml"}
