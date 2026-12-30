from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence


@pytest.mark.acceptance(
    {"application-contract/independent-tool-state": "c3ebbee686c50ed86d69a7c59826ad75e6066dad24b03e5b3d5c778bfa5d2573"}
)
def test_switch_between_file_tasks(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    archives = session.files / "下载"
    papers = session.files / "资料"
    archives.mkdir()
    papers.mkdir()
    extract = r"选择或输入要解压的目录，例如 D:\Downloads"
    organize = r"选择或输入要整理的目录，例如 D:\Downloads"
    window = toolbox.open("递归解压")
    window.set_text(str(archives), placeholder=extract)
    window.invoke("TabItem", name="进度与日志")
    _ = window.wait_text(("最新在上 · 最近 300 条",))
    window.invoke("Button", name="目录整理")
    window.set_text(str(papers), placeholder=organize)
    window.invoke("TabItem", name="进度与日志")
    _ = window.wait_text(("最新在上 · 最近 300 条",))
    window.invoke("Button", name="MD 整理")
    window.invoke("TabItem", name="拆分 MD")
    _ = window.value("选择要拆分的 .md 文件")
    window.invoke("Button", name="Git 工具")
    repo = window.value(r"选择或输入本地 Git 项目目录，例如 D:\code\my-project")
    window.invoke("Button", name="MD 整理")
    merge = window.value(r"选择或输入包含 Markdown 文件的目录，例如 D:\Docs")
    window.invoke("Button", name="目录整理")
    restored_papers = window.value("整理目录")
    organize_rules = window.enabled("Button", name="去重")
    window.invoke("Button", name="递归解压")
    evidence.check(
        "application-contract/independent-tool-state",
        matched=restored_papers == str(papers)
        and window.value("解压目录") == str(archives)
        and organize_rules
        and window.enabled("Button", name="解压")
        and {repo, merge}.isdisjoint({str(papers), str(archives)}),
    )
