"""The README's examples run as written (#23), so the quick start can't rot."""

import contextlib
import io
import re
from pathlib import Path

README = Path(__file__).resolve().parents[1] / "README.md"


def _blocks() -> list[str]:
    blocks = re.findall(r"```python\n(.*?)```", README.read_text(encoding="utf-8"), re.S)
    # blocks that need a server or a lake on disk are shown, not run
    return [b for b in blocks if "https://" not in b and "ledge://" not in b]


def test_readme_examples_run() -> None:
    blocks = _blocks()
    assert len(blocks) >= 2
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        for b in blocks:
            exec(compile(b, str(README), "exec"), {})  # noqa: S102 - our own README
    printed = out.getvalue()
    assert "[{'id': 3, 'name': 'Edsger'}]" in printed
    assert "(2, 2)" in printed and "[]" in printed
    assert "['sales'] True" in printed
