from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from e2e.isolation import local, require
from e2e.model import BlockedError

if TYPE_CHECKING:
    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence

_LIMIT = 1024
_COMPLETED = "拆分完成："


def _valid_utf8(data: bytes) -> bool:
    try:
        _ = data.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return True


@pytest.mark.acceptance(
    {
        "markdown-organization/split-original-preserved": (
            "f992158c1049068e2c845626e5b338a8f63bd29f9ac92c4f210204b40354b94d"
        ),
        "markdown-organization/split-byte-limit": "0b3611d3cfd55581b697fb846252103d82f1473a5867d36023f9d8c8628dcdbf",
        "markdown-organization/split-character-boundaries": (
            "922383cf06e6289b08220fddf3fb29bec46143e98c8426e3f6a27dc146bead19"
        ),
        "markdown-organization/split-lossless": "0cb4986192993a55148b863d42673411efc5fce5ce5728b1b8e6c9eecd04c3a6",
        "markdown-organization/split-numbered-files": (
            "16316cbf8f142dac3ece7b1a0bb7a67116e58cc2b889b2926432f0b481f5cdd4"
        ),
        "markdown-organization/split-output-directory": (
            "4424cdeea766ecf3edd8dbe961d6a13c493c42eba1c8bc501f158f211dddb81b"
        ),
    },
)
def test_markdown_split(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    source = session.work / "湿地观察笔记.md"
    output = session.work / "分片"
    # 同一章节内的记录超过上限，时间和数量不同，便于识别错序或重复。
    observations = "\n\n".join(
        f"**六点{minute}分** 白鹭在芦苇丛边觅食，浅滩上又来了{minute}只野鸭。沿木栈道向北，在地图标出位置。"
        for minute in range(1, 19)
    )
    note = f"# 湿地观察笔记\n\n## 北岸巡查\n\n{observations}\n\n## 待办\n\n- 整理照片和路线图。\n"
    original = note.encode()
    try:
        output.mkdir()
        with source.open("xb") as stream:
            _ = stream.write(original)
        require(local(source).is_file() and not any(local(output).iterdir()))
    except OSError:
        message = "无法独占创建本轮拆分笔记和空输出目录"
        raise BlockedError(message) from None

    window = toolbox.open("MD 整理")
    window.invoke("TabItem", name="拆分 MD")
    window.set_text(str(source), placeholder="选择要拆分的 .md 文件")
    window.set_text(str(output), placeholder="分片保存位置")
    # 沿用页面的 1 KB 上限，结合本次完成信息和实际文件核对字节数。
    result = window.submit("开始拆分", (_COMPLETED, "MD 整理失败：", "MD 整理已取消；"))
    evidence.check(
        "markdown-organization/split-original-preserved",
        matched=source.is_file(follow_symlinks=False) and local(source).read_bytes() == original,
    )
    paths = sorted(local(output).iterdir()) if output.is_dir(follow_symlinks=False) else []
    multiple = len(paths) > 1 and all(path.is_file(follow_symlinks=False) for path in paths)
    evidence.check(
        "markdown-organization/split-output-directory",
        matched=multiple and result.startswith(f"{_COMPLETED}{len(paths)} 片写入 "),
    )
    numbered = multiple and all(path.name == f"{source.stem}_{i:03d}.md" for i, path in enumerate(paths, 1))
    evidence.check("markdown-organization/split-numbered-files", matched=numbered)
    parts = [local(path).read_bytes() for path in paths] if multiple else []
    evidence.check(
        "markdown-organization/split-byte-limit",
        matched=multiple
        and result.endswith(f"（每片不超过 {_LIMIT} 字节）")
        and all(0 < len(part) <= _LIMIT for part in parts),
    )
    evidence.check(
        "markdown-organization/split-character-boundaries",
        matched=multiple and all(_valid_utf8(part) for part in parts),
    )
    evidence.check("markdown-organization/split-lossless", matched=numbered and b"".join(parts) == original)
