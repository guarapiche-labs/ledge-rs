"""Copy the docstrings of the compiled `ledgers._ledgers` module into its stub.

The Rust doc comments (`///`) are the single source of the Python API docs:
PyO3 turns them into `__doc__` at runtime, but static tools (type checkers,
IDEs, the docs site's mkdocstrings/Griffe, #71) read `_ledgers.pyi` and never
import the extension. This writes each runtime docstring into the stub, so the
docs site can be built without compiling Rust.

    uv run --project crates/ledge-rs-py --no-sync python crates/ledge-rs-py/tools/sync_stub_docs.py
    ... --check   # exit 1 if the stub is out of date (tests/test_stub_docs.py runs this)

Rules: a public class, function or method with a runtime docstring gets that
docstring in the stub (replacing a handwritten one); members without one keep
the stub's text. Dunder methods, `@overload` declarations (the docstring goes
on the general signature that follows them) and stub-only types
(`TypedDict`s) are left alone.
"""

from __future__ import annotations

import ast
import inspect
import sys
from pathlib import Path

STUB = Path(__file__).resolve().parents[1] / "python" / "ledgers" / "_ledgers.pyi"


def runtime_doc(obj: object) -> str | None:
    doc = getattr(obj, "__doc__", None)
    if not doc or not doc.strip():
        return None
    return inspect.cleandoc(doc)


def quote(doc: str, indent: str) -> str:
    """`doc` as a triple-quoted docstring at `indent`."""
    body = doc.replace("\\", "\\\\").replace('"""', '\\"\\"\\"')
    lines = body.split("\n")
    out = [f'{indent}"""{lines[0]}']
    out += [f"{indent}{line}" if line else "" for line in lines[1:]]
    if len(lines) == 1:
        return f'{indent}"""{lines[0]}"""'
    out[-1] += '"""'
    return "\n".join(out)


def targets(tree: ast.Module, module: object) -> list[tuple[ast.AST, str]]:
    """(stub node, wanted docstring) for every member whose docs come from Rust."""
    out = []
    for node in tree.body:
        if not isinstance(node, (ast.ClassDef, ast.FunctionDef)) or node.name.startswith("_"):
            continue
        obj = getattr(module, node.name, None)
        if obj is None:  # stub-only (TypedDict)
            continue
        if (doc := runtime_doc(obj)) is not None and not (
            isinstance(node, ast.ClassDef) and doc == runtime_doc(type)
        ):
            out.append((node, doc))
        if isinstance(node, ast.ClassDef):
            for member in node.body:
                if not isinstance(member, ast.FunctionDef) or member.name.startswith("__"):
                    continue
                if any(getattr(d, "id", None) == "overload" for d in member.decorator_list):
                    continue  # documented once, on the general signature after them
                attr = inspect.getattr_static(obj, member.name, None)
                if attr is None:
                    continue
                if isinstance(attr, (staticmethod, classmethod)):
                    attr = attr.__func__
                if (doc := runtime_doc(attr)) is not None:
                    out.append((member, doc))
    return out


def synced(source: str, module: object) -> str:
    tree = ast.parse(source)
    lines = source.split("\n")
    edits = sorted(targets(tree, module), key=lambda t: t[0].lineno, reverse=True)
    for node, doc in edits:
        indent = " " * (node.col_offset + 4)
        first = node.body[0]
        text = quote(doc, indent).split("\n")
        if ast.get_docstring(node, clean=False) is not None:
            # replace the existing docstring
            lines[first.lineno - 1 : first.end_lineno] = text
        elif (
            len(node.body) == 1
            and isinstance(first, ast.Expr)
            and isinstance(first.value, ast.Constant)
            and first.value.value is Ellipsis
        ):
            # `def f(...) -> T: ...` / `class E(Base): ...`: the docstring replaces `...`
            row = first.lineno - 1
            head = lines[row][: first.col_offset].rstrip()
            tail = lines[row][first.end_col_offset :]
            lines[row : row + 1] = [head, *text] + ([tail] if tail.strip() else [])
        else:
            # a class with members: the docstring goes before the first one
            row = min([first.lineno, *(d.lineno for d in getattr(first, "decorator_list", []))]) - 1
            lines[row:row] = [*text, ""]
    return "\n".join(lines)


def main() -> int:
    import ledgers._ledgers as module

    check = "--check" in sys.argv[1:]
    source = STUB.read_text()
    new = synced(source, module)
    if new == source:
        print(f"{STUB.name}: docstrings in sync")
        return 0
    if check:
        print(
            f"{STUB.name} is out of date with the Rust doc comments; run "
            "crates/ledge-rs-py/tools/sync_stub_docs.py",
            file=sys.stderr,
        )
        return 1
    STUB.write_text(new)
    print(f"{STUB.name}: docstrings updated")
    return 0


if __name__ == "__main__":
    sys.exit(main())
