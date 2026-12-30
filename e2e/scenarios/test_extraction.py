from __future__ import annotations

from io import BytesIO
from typing import TYPE_CHECKING
from zipfile import ZIP_DEFLATED, ZipFile

import pytest

from e2e.isolation import local, require
from e2e.model import BlockedError, DriverError, UnknownResultError

if TYPE_CHECKING:
    from pathlib import Path

    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence
    from e2e.windows.driver import Window

_ORIGINAL = "原有的出行安排".encode()
_REVISION = "第二天改为乘船出发".encode()
_ROUTE = "码头至观鸟岛".encode()
_NOTES = "随包说明，请保留".encode()


def _zip(members: dict[str, bytes]) -> bytes:
    with BytesIO() as buffer:
        with ZipFile(buffer, "w", compression=ZIP_DEFLATED) as archive:
            for name, data in members.items():
                archive.writestr(name, data)
        return buffer.getvalue()


def _prepare(root: Path) -> bytes:
    # 可由 ZIP 引擎打开的普通扩展包不应计入解压数量，也不应展开。
    extension = _zip({"资源.txt": b"resource"})
    nested = _zip({"路线.txt": _ROUTE, "说明.txt": _NOTES})
    outer = _zip({"计划.txt": _REVISION, "附件/路线.zip": nested})
    folder = root / "旅行"
    try:
        root.mkdir()
        folder.mkdir()
        (folder / "附件").mkdir()
        _ = local(folder / "附件")
        for name, data in {
            "行程.ZIP": outer,
            "行程.txt": _NOTES,
            "计划.txt": _ORIGINAL,
            "附件/说明.txt": _NOTES,
            "插件.jar": extension,
        }.items():
            with (folder / name).open("xb") as stream:
                _ = stream.write(data)
    except OSError:
        message = "无法独占创建本轮解压目录和资料"
        raise BlockedError(message) from None
    return extension


def _review(window: Window, root: Path) -> bool:
    window.set_text(str(root), placeholder=r"选择或输入要解压的目录，例如 D:\Downloads")
    window.invoke("Button", name="开始解压")
    _ = window.wait_text(("完整解压后将永久删除原包及分卷",))
    summary = window.file_summary()
    return all(
        part in summary
        for part in (
            "按当前范围清点到 1 个压缩包。",
            f"目标目录：{root}",
            "解压位置：各压缩包所在目录",
            "全部成员写入后，永久删除该包及分卷，不经回收站、不可恢复",
            "未能解开：保留原包",
            "原因见日志",
            "保留已有文件，只为新文件自动改文件名，扩展名与复合扩展名不变",
        )
    )


def _extract(window: Window, root: Path) -> bool:
    window.confirm_files(root, "我已确认：成功原包及分卷永久删除（不可恢复）")
    try:
        result = window.wait_text(("解压结束：", "解压已停止", "已取消解压"), timeout=30.0)
    except DriverError:
        message = "已确认解压，未能确定本次解压终态"
        raise UnknownResultError(message) from None
    return result.startswith("解压结束：成功 2 包") and "未完全解开" not in result


def _matches(path: Path, data: bytes) -> bool:
    return path.is_file(follow_symlinks=False) and local(path).read_bytes() == data


def _names(path: Path) -> set[str]:
    return {item.name for item in local(path).iterdir()} if path.is_dir(follow_symlinks=False) else set()


@pytest.mark.acceptance(
    {
        "recursive-extraction/single-confirmation": "20d83257735bb988e4b10bcb83f885c7c14a4d84ffbc3cc98fcb864a6d9b8677",
        "recursive-extraction/confirmation-scope": "c00958975d5956f788916d2824d6a46fcffe799931d9af909f0482e42dbad7fa",
        "recursive-extraction/nested-in-place": "1ae6732a90442c7cdb79c878b571159fef7b092953bd74151da8884a7cdb2460",
        "recursive-extraction/preserve-original": "1f416b96702edc27bfcd932e9d9ebe962b6756a9351fd68f7729719952733176",
        "recursive-extraction/retain-identical-copy": (
            "13f43c7f31aedbc14f7ea54bc6f03bf19e6e988e5bba8b07be85c794030b755a"
        ),
        "recursive-extraction/successful-source-cleanup": (
            "5a4e7923b51d93d17e594756641b954a7853fe1d2b6df4f60f1d5e114d8a2238"
        ),
        "recursive-extraction/preserve-same-stem": "0a0e347e9cced1174b00a6299d6ced45a76e3f411f13e16bbc0753a44409c6a0",
        "recursive-extraction/non-archive-preserved": (
            "1dbdb43baba6698862a806117131a8066240ea4015712b40bb46d25055e4dc6c"
        ),
    },
)
def test_extraction(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    root = session.files / "下载"
    folder = root / "旅行"
    attachments = folder / "附件"
    extension = _prepare(root)
    window = toolbox.open("递归解压")
    scope = _review(window, root)
    evidence.check("recursive-extraction/confirmation-scope", matched=scope)
    require(scope)
    completed = _extract(window, root)
    revised = _matches(folder / "计划 (1).txt", _REVISION)
    copied = _matches(attachments / "说明 (1).txt", _NOTES)
    in_place = revised and copied and _matches(attachments / "路线.txt", _ROUTE)
    evidence.check("recursive-extraction/single-confirmation", matched=completed and in_place)
    evidence.check("recursive-extraction/nested-in-place", matched=in_place)
    evidence.check(
        "recursive-extraction/preserve-original",
        matched=revised and _matches(folder / "计划.txt", _ORIGINAL),
    )
    evidence.check(
        "recursive-extraction/retain-identical-copy",
        matched=copied and _matches(attachments / "说明.txt", _NOTES),
    )
    evidence.check("recursive-extraction/preserve-same-stem", matched=_matches(folder / "行程.txt", _NOTES))
    names = _names(folder)
    evidence.check(
        "recursive-extraction/non-archive-preserved",
        matched=_matches(folder / "插件.jar", extension) and "资源.txt" not in names,
    )
    # 同时核对完整落盘集合及本轮删源数，不能把移动到隔离目录当作成功删源。
    metrics = window.texts()
    deleted = any("成功原包及分卷已永久删除 2 个" in text and "运行中新发现 1 包" in text for text in metrics)
    evidence.check(
        "recursive-extraction/successful-source-cleanup",
        matched=completed
        and in_place
        and _names(root) == {"旅行"}
        and names == {"计划.txt", "计划 (1).txt", "行程.txt", "附件", "插件.jar"}
        and _names(attachments) == {"说明.txt", "说明 (1).txt", "路线.txt"}
        and deleted,
    )
