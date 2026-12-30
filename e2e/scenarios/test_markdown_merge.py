from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from e2e.isolation import local
from e2e.model import BlockedError

if TYPE_CHECKING:
    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence

_EXPECTED = """# 01-计划.md

## 出行计划

周六去公园观鸟。

# 02-记录.md

### 观察记录

湖边有两只白鹭。"""


@pytest.mark.acceptance(
    {
        "markdown-organization/merge-originals-preserved": (
            "eb4a6f675601b723f2cc6097d32428013fc2c1c85d1d7273224a68118773cb3f"
        ),
        "markdown-organization/merge-document-structure": (
            "28c57da5dcc55e0b615c9be0dd014f27e1b93a0701f40481968128acff6ccfc7"
        ),
        "markdown-organization/merge-output-created": (
            "382baca6adb472bd8db3c7955297a391187e42633a153b6e2512bd6dd02a6732"
        ),
    },
)
def test_markdown_merge(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    inputs = session.work / "inputs"
    output = session.work / "output"
    notes = {
        inputs / "01-计划.md": "# 出行计划\n\n周六去公园观鸟。".encode(),
        inputs / "02-记录.md": "## 观察记录\n\n湖边有两只白鹭。".encode(),
    }
    try:
        inputs.mkdir()
        output.mkdir()
        _ = local(inputs)
        for path, content in notes.items():
            with path.open("xb") as stream:
                _ = stream.write(content)
    except OSError:
        message = "无法独占创建本轮合并目录和笔记"
        raise BlockedError(message) from None

    _ = toolbox.open("MD 整理")
    completed = toolbox.merge_markdown(inputs, output)
    evidence.check(
        "markdown-organization/merge-originals-preserved",
        matched=all(
            path.is_file(follow_symlinks=False) and local(path).read_bytes() == data for path, data in notes.items()
        ),
    )
    merged = local(output) / "merged.md"
    created = merged.is_file(follow_symlinks=False)
    evidence.check(
        "markdown-organization/merge-output-created",
        matched=completed and created and [item.name for item in output.iterdir()] == [merged.name],
    )
    evidence.check(
        "markdown-organization/merge-document-structure",
        matched=created and local(merged).read_text(encoding="utf-8", errors="replace").rstrip("\n") == _EXPECTED,
    )
