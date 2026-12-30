from __future__ import annotations

import os
from dataclasses import dataclass
from typing import TYPE_CHECKING

import pytest

from e2e.isolation import local, require
from e2e.model import BlockedError, DriverError, UnknownResultError

if TYPE_CHECKING:
    from pathlib import Path

    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence
    from e2e.windows.driver import Window

_DIRECTORY = r"选择或输入要整理的目录，例如 D:\Downloads"
_APPLY = "确认并执行整理"
_ACK = "我已确认目录、规则及可能的永久删除行为（不可恢复）"


@dataclass(frozen=True)
class _Tree:
    directories: set[str]
    files: dict[str, bytes]
    modified: dict[str, int]


def _snapshot(root: Path) -> _Tree:
    result = _Tree(set(), {}, {})
    pending = [root]
    while pending:
        for entry in local(pending.pop()).iterdir():
            path = local(entry)
            key = path.relative_to(root).as_posix()
            result.modified[key] = path.stat().st_mtime_ns
            if path.is_dir():
                result.directories.add(key)
                pending.append(path)
            else:
                result.files[key] = path.read_bytes()
    return result


def _prepare(root: Path) -> _Tree:
    # 三份同名同尺寸的合同，只有旧稿和甲方合同完全相同。
    inputs = {
        "旧稿/合同.txt": b"price=1200",
        "甲方/合同.txt": b"price=1200",
        "乙方/合同.txt": b"price=1500",
        "旧稿/图标.svg": b'<svg xmlns="http://www.w3.org/2000/svg"><circle r="2"/></svg>',
        "旧稿/工具/README.md": b"# Tools",
    }
    try:
        root.mkdir()
        _ = local(root)
        (root / "待归档/空箱").mkdir(parents=True)
        (root / "旧稿/工具/.git").mkdir(parents=True)
        for name, data in inputs.items():
            path = root / name
            path.parent.mkdir(exist_ok=True)
            with path.open("xb") as stream:
                _ = stream.write(data)
        os.utime(root / "旧稿/合同.txt", (1_700_000_000, 1_700_000_000))
        before = _snapshot(root)
        require(before.modified["旧稿/合同.txt"] < before.modified["甲方/合同.txt"])
    except OSError:
        message = "无法独占创建本轮整理资料"
        raise BlockedError(message) from None
    return before


def _review(window: Window, root: Path) -> bool:
    # 只查看本机规则，绝不切换保留策略或修改删除授权。
    _ = window.wait_text(("重复组内保留修改时间最新",))
    window.set_text(str(root), placeholder=_DIRECTORY)
    _ = window.submit("开始分析", ("分析完成（只读）", "目录与当前计划一致"))
    window.invoke("Button", name=_APPLY)
    confirmation = window.file_summary()
    require("已缩小处理范围" not in confirmation and "重复副本：永久删除" in confirmation)
    return (
        f"目标目录：{root}" in confirmation
        and "原计划：删除 1 项 · 移动 4 项（含 Git 项目 1 项）" in confirmation
        and "当前勾选：删除 1 项 · 移动 4 项" in confirmation
        and "实际：已永久删除 0 项" in confirmation
        and "已移动 0 项" in confirmation
        and "错误 0 项" in confirmation
    )


def _execute(window: Window, root: Path) -> bool:
    window.confirm_files(root, _ACK)
    try:
        status = window.wait_text(("整理结束：",), timeout=30.0)
    except (BlockedError, DriverError):
        message = "未确认本次整理终态，不能重复执行"
        raise UnknownResultError(message) from None
    return "错误 0 项" in status and any("已移动 4 项" in text for text in window.texts())


@pytest.mark.acceptance(
    {
        "directory-organization/review-before-execution": (
            "79d7e6640fed85d4a731fd39af633f4755b7420614f34b7724c00617bf04de55"
        ),
        "directory-organization/newest-copy-kept": "8001032a81406fe7f4983746c8464003fc0ad423e3c357513c9e39b1409f3325",
        "directory-organization/category-and-project-layout": (
            "63683799256d8085a82cd06ce9823934964e2b323313c0e13900b97d47ef377c"
        ),
        "directory-organization/empty-directories-removed": (
            "fa41a9bb6811c460d048c35e644f344fee2d363e661336340c62cf935c9d2f98"
        ),
        "directory-organization/preserve-both-conflicting-files": (
            "345eeff4f5a28ed87314ed9fc3777308018f7b8aebc1633887cc344cc62b15fb"
        ),
    },
)
def test_organize(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    root = session.files / "整理资料"
    before = _prepare(root)
    window = toolbox.open("目录整理")
    reviewed = _review(window, root) and _snapshot(root) == before
    if not reviewed:
        evidence.check("directory-organization/review-before-execution", matched=reviewed)
        message = "计划或待整理资料与本轮预期不符，停止确认"
        raise BlockedError(message)

    completed = _execute(window, root)
    after = _snapshot(root)
    contracts = {
        "文档/甲方_合同.txt": before.files["甲方/合同.txt"],
        "文档/乙方_合同.txt": before.files["乙方/合同.txt"],
    }
    expected = {
        **contracts,
        "图片/图标.svg": before.files["旧稿/图标.svg"],
        "Git项目集合/工具/README.md": before.files["旧稿/工具/README.md"],
    }
    directories = {"文档", "图片", "Git项目集合", "Git项目集合/工具", "Git项目集合/工具/.git"}
    evidence.check(
        "directory-organization/review-before-execution",
        matched=completed and after.files == expected and after.directories == directories,
    )
    evidence.check(
        "directory-organization/newest-copy-kept",
        matched=after.modified.get("文档/甲方_合同.txt") == before.modified["甲方/合同.txt"]
        and after.files.get("文档/甲方_合同.txt") == before.files["甲方/合同.txt"]
        and sum(data == before.files["甲方/合同.txt"] for data in after.files.values()) == 1,
    )
    evidence.check(
        "directory-organization/preserve-both-conflicting-files",
        matched={name: data for name, data in after.files.items() if name.endswith("合同.txt")} == contracts,
    )
    evidence.check(
        "directory-organization/category-and-project-layout",
        matched=after.files == expected and after.directories == directories,
    )
    evidence.check(
        "directory-organization/empty-directories-removed",
        matched=completed
        and root.is_dir()
        and after.directories == directories
        and after.files.get("Git项目集合/工具/README.md") == before.files["旧稿/工具/README.md"],
    )
