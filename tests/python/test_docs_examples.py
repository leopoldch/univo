"""The Python examples of the documentation run, and print what the page shows.

A ```python block followed by a ```text block must print exactly that text.
Blocks that load a semantic model run only when UNIVO_TEST_MODEL_DIR is set,
and those that import a table library only where it is installed.
"""

import contextlib
import importlib.util
import io
import os
import re
import textwrap
from pathlib import Path

import pytest

DOCS = Path(__file__).parents[2] / "docs"
PAGES = ["index.md", "guide.md"]
# Blocks may be indented, inside tabs; the output block has the same indent.
BLOCK = re.compile(
    r"^( *)```python\n(.*?)^\1```\n(?:\s*^\1```text\n(.*?)^\1```)?", re.DOTALL | re.MULTILINE
)


def examples() -> list[tuple[str, str, str | None]]:
    found = []
    for page in PAGES:
        text = (DOCS / page).read_text(encoding="utf-8")
        for number, match in enumerate(BLOCK.finditer(text), 1):
            indent, code, expected = match.groups()
            if indent:
                code = textwrap.dedent(code)
                expected = None if expected is None else textwrap.dedent(expected)
            found.append((f"{page}:{number}", code, expected))
    return found


@pytest.mark.parametrize(("name", "code", "expected"), examples(), ids=lambda value: value)
def test_example(
    name: str, code: str, expected: str | None, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    semantic = 'mode="semantic"' in code
    if semantic and not os.environ.get("UNIVO_TEST_MODEL_DIR"):
        pytest.skip("needs the default model (UNIVO_TEST_MODEL_DIR)")
    for library in re.findall(r"^import (polars|pandas|pyarrow|duckdb)\b", code, re.MULTILINE):
        pytest.importorskip(library)
    monkeypatch.chdir(tmp_path)
    output = io.StringIO()
    with contextlib.redirect_stdout(output):
        exec(compile(code, name, "exec"), {})
    if expected is not None:
        assert output.getvalue() == expected


def test_the_readme_from_top_to_bottom(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    rows = [f"{row},Person {row // 2},person{row // 2}@example.org\n" for row in range(600)]
    Path("customers.csv").write_text("id,name,email\n" + "".join(rows), encoding="utf-8")
    names: dict[str, object] = {}
    for _, code, expected in BLOCK.findall((DOCS.parent / "README.md").read_text(encoding="utf-8")):
        if "import pandas" in code and importlib.util.find_spec("pandas") is None:
            continue
        if 'mode="semantic"' in code and not os.environ.get("UNIVO_TEST_MODEL_DIR"):
            continue
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            exec(compile(code, "README.md", "exec"), names)
        assert output.getvalue() == expected
