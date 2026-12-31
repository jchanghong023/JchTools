from __future__ import annotations

from typing import TYPE_CHECKING

from e2e.isolation import local, require
from e2e.model import BlockedError, DriverError
from e2e.windows.driver import Desktop

if TYPE_CHECKING:
    from pathlib import Path

    from e2e.environment import Session
    from e2e.windows.driver import Window

_COMPLETED = "合并完成："
_TERMINAL = (_COMPLETED, "MD 整理失败：", "MD 整理已取消；", "所选范围内没有 .md 文件，未生成输出：")


class Toolbox:
    MD_IDLE = "合并请选择输入目录，拆分请选择 .md 文件"

    def __init__(self, session: Session) -> None:
        self._session: Session = session
        self._main: Window | None = None

    def open(self, page: str) -> Window:
        pid = self._session.launch()
        window = Desktop(self._session.owns).window(pid, "秒启工具箱")
        if page in {"代理管理", "系统压力记录"}:
            window.set_text(page, placeholder="搜索工具")
        window.invoke("Button", name=page)
        self._main = window
        return window

    def merge_markdown(self, input_dir: Path, output_dir: Path) -> bool:
        window = self._main
        if window is None:
            message = "请先打开工具箱"
            raise DriverError(message)
        try:
            for directory in (input_dir, output_dir):
                require(self._session.work in directory.parents and local(directory).is_dir())
            require(not any(output_dir.iterdir()))
            require(all(local(entry).is_file() for entry in input_dir.iterdir()))
        except OSError:
            message = "无法确认本轮合并目录"
            raise BlockedError(message) from None

        if window.wait_text_prefix((self.MD_IDLE, *_TERMINAL), timeout=10.0) != self.MD_IDLE:
            message = "合并页已有任务结果，不能确认本轮初态"
            raise DriverError(message)
        window.set_text(str(input_dir), placeholder=r"选择或输入包含 Markdown 文件的目录，例如 D:\Docs")
        window.set_text(str(output_dir), placeholder="合并结果保存位置")
        return window.submit("开始合并", _TERMINAL).startswith(_COMPLETED)
