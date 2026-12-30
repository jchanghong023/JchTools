from __future__ import annotations

from importlib import import_module
from typing import TYPE_CHECKING, cast, final

from e2e.model import BlockedError

if TYPE_CHECKING:
    from collections.abc import Callable
    from typing import Protocol

    class _Gui(Protocol):
        EnumWindows: Callable[[Callable[[int, None], bool], None], None]
        GetWindowText: Callable[[int], str]
        GetForegroundWindow: Callable[[], int]
        GetCursorPos: Callable[[], tuple[int, int]]
        ScreenToClient: Callable[[int, tuple[int, int]], tuple[int, int]]
        WindowFromPoint: Callable[[tuple[int, int]], int]
        PostMessage: Callable[[int, int, int, int], None]
        IsWindowVisible: Callable[[int], bool]
        IsWindowEnabled: Callable[[int], bool]

    class _Win(Protocol):
        error: type[Exception]

    class _Process(Protocol):
        GetWindowThreadProcessId: Callable[[int], tuple[int, int]]


def load_module(name: str) -> object:
    return import_module(name)


@final
class Native:
    def __init__(self) -> None:
        self.gui: _Gui = cast("_Gui", load_module("win32gui"))
        self.error: type[Exception] = cast("_Win", load_module("pywintypes")).error
        self._process: _Process = cast("_Process", load_module("win32process"))

    def handles(self, pid: int) -> list[int]:
        matches: list[int] = []

        def collect(hwnd: int, _: None) -> bool:
            if self.gui.IsWindowVisible(hwnd) and self._process.GetWindowThreadProcessId(hwnd)[1] == pid:
                matches.append(hwnd)
            return True

        self.gui.EnumWindows(collect, None)
        return matches

    def foreground(self) -> int:
        # GetCursorPos 要求调用线程在当前输入桌面上，锁屏或安全桌面时不能继续。
        try:
            _ = self.gui.GetCursorPos()
        except (OSError, self.error):
            message = "当前输入桌面不可访问"
            raise BlockedError(message) from None
        hwnd = self.gui.GetForegroundWindow()
        if not hwnd:
            message = "无法确认当前前台窗口"
            raise BlockedError(message)
        return hwnd

    def scroll_down(self, hwnd: int, point: tuple[int, int]) -> None:
        # 只向应用自己的滚动区域投递滚轮，不移动用户鼠标、不抢焦点。
        self.focus(hwnd)
        if self.gui.WindowFromPoint(point) != hwnd:
            message = "滚动位置不属于本轮窗口"
            raise BlockedError(message)
        x, y = self.gui.ScreenToClient(hwnd, point)
        self.gui.PostMessage(hwnd, 0x0200, 0, (y << 16) | x)
        screen = ((point[1] & 0xFFFF) << 16) | (point[0] & 0xFFFF)
        self.gui.PostMessage(hwnd, 0x020A, (-120 * 40) << 16, screen)

    def focus(self, hwnd: int) -> None:
        if self.foreground() != hwnd or not self.gui.IsWindowEnabled(hwnd):
            message = "目标窗口不在前台或已被弹窗阻断"
            raise BlockedError(message)
