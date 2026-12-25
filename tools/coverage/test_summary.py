"""Tests for summary.py (pytest style, #316). Run: mise run tools:test"""

import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
import summary  # noqa: E402


def file(name: str, lines: tuple[int, int], functions=(1, 1), regions=(1, 1)) -> dict:
    def s(c):
        return {"covered": c[0], "count": c[1], "percent": 100 * c[0] / c[1] if c[1] else 0}

    return {"filename": name, "summary": {"lines": s(lines), "functions": s(functions), "regions": s(regions)}}


EXPORT = {
    "data": [
        {
            "files": [
                file("/work/ledge-rs/crates/ledge-rs-core/src/tree/io.rs", (90, 100)),
                file("/work/ledge-rs/crates/ledge-rs-core/src/repo/gc.rs", (10, 100), (1, 4)),
                file("/work/ledge-rs/crates/ledge-rs-ui/src/pages/sql.rs", (0, 50), (0, 2)),
                file("/home/u/.cargo/registry/src/serde-1.0/src/lib.rs", (1, 1000)),
            ]
        }
    ]
}


@pytest.mark.parametrize(
    ("path", "crate"),
    [
        ("/work/ledge-rs/crates/ledge-rs-core/src/lib.rs", "ledge-rs-core"),
        ("crates/ledge-rs-cli/src/main.rs", "ledge-rs-cli"),
        ("C:\\work\\crates\\ledge-rs-py\\src\\lib.rs", "ledge-rs-py"),
        ("/home/u/.cargo/registry/src/serde-1.0/src/lib.rs", None),
    ],
)
def test_crate_of(path, crate):
    assert summary.crate_of(path) == crate


def test_per_crate_totals_skip_dependencies():
    out = summary.summarize(EXPORT)
    assert "| `ledge-rs-core` | 50.0% | 40.0% | 100.0% |" in out
    assert "| `ledge-rs-ui` | 0.0% | 0.0% | 100.0% |" in out
    # 100 of 250 workspace lines; serde's 1000 lines don't count
    assert "| **all** | **40.0%** |" in out
    assert "serde" not in out


def test_files_are_listed_least_covered_first():
    out = summary.summarize(EXPORT, files=2)
    lines = [ln for ln in out.splitlines() if ln.startswith("| `crates/")]
    assert lines == [
        "| `crates/ledge-rs-ui/src/pages/sql.rs` | 0.0% | 0 / 50 |",
        "| `crates/ledge-rs-core/src/repo/gc.rs` | 10.0% | 10 / 100 |",
    ]
    assert "The 2 least-covered files" in out
    assert "Every file" in summary.summarize(EXPORT, files=0)


def test_empty_export_and_zero_counts():
    out = summary.summarize({"data": [{"files": [file("crates/x/src/lib.rs", (0, 0))]}]})
    assert "| `x` | n/a |" in out


def test_main_reads_a_file(tmp_path, capsys):
    p = tmp_path / "s.json"
    p.write_text(json.dumps(EXPORT))
    assert summary.main([str(p), "--files", "1"]) == 0
    assert "### Test coverage" in capsys.readouterr().out
