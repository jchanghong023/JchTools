from __future__ import annotations

from contextlib import suppress
from math import isfinite
from time import monotonic, sleep
from typing import TYPE_CHECKING, cast, final

from e2e.model import BlockedError, DriverError, UnknownResultError
from e2e.windows.native import Native, load_module

if TYPE_CHECKING:
    from collections.abc import Callable
    from pathlib import Path
    from typing import Protocol

    class _Element(Protocol):
        CurrentHelpText: str
        CurrentIsPassword: bool

    class _Info(Protocol):
        name: str
        element: _Element

    class _Value(Protocol):
        CurrentIsReadOnly: bool
        CurrentValue: str
        SetValue: Callable[[str], None]

    class _Bounds(Protocol):
        left: int
        top: int
        right: int
        bottom: int

    class _Control(Protocol):
        element_info: _Info
        iface_value: _Value

        def descendants(self, *, control_type: str) -> list[_Control]: ...
        def is_visible(self) -> bool: ...
        def is_enabled(self) -> bool: ...
        def process_id(self) -> int: ...
        def rectangle(self) -> _Bounds: ...
        def invoke(self) -> None: ...

    class _UIA(Protocol):
        def windows(self, *, handle: int, visible_only: bool) -> list[_Control]: ...

    class _Library(Protocol):
        Desktop: Callable[[str], _UIA]

    class _Com(Protocol):
        COMError: type[Exception]

    class _Patterns(Protocol):
        NoPatternInterfaceError: type[Exception]


def _deadline(timeout: float) -> float:
    if not isfinite(timeout) or timeout <= 0:
        message = "观察时限无效"
        raise DriverError(message)
    return monotonic() + timeout


def _unique[T](items: list[T]) -> T | None:
    if len(items) > 1:
        message = "存在多个匹配目标，停止操作"
        raise DriverError(message)
    return items[0] if items else None


@final
class Desktop:
    def __init__(self, owns: Callable[[int], bool]) -> None:
        self._owns: Callable[[int], bool] = owns
        try:
            self.ui: _UIA = cast("_Library", load_module("pywinauto")).Desktop("uia")
            self.native: Native = Native()
            self.stale: tuple[type[Exception], ...] = (
                cast("_Com", load_module("_ctypes")).COMError,
                self.native.error,
            )
            self.errors: tuple[type[Exception], ...] = (
                *self.stale,
                cast("_Patterns", load_module("pywinauto.uia_defines")).NoPatternInterfaceError,
                OSError,
                RuntimeError,
                AttributeError,
                ValueError,
            )
        except (ImportError, OSError, AttributeError):
            message = "当前环境缺少 Windows 自动化能力"
            raise BlockedError(message) from None

    def wait[T](self, until: float, observe: Callable[[], T | None]) -> T:
        while monotonic() < until:
            try:
                result = observe()
            except self.stale:
                result = None
            except self.errors:
                message = "无法读取当前桌面状态"
                raise DriverError(message) from None
            if result is not None and monotonic() < until:
                return result
            sleep(max(0.0, min(0.05, until - monotonic())))
        message = "未能在限时内确认目标状态"
        raise DriverError(message)

    def window(self, pid: int, title: str, timeout: float = 10.0) -> Window:
        def find() -> int | None:
            if not self._owns(pid):
                message = "无法确认本轮进程身份"
                raise BlockedError(message)
            return _unique([h for h in self.native.handles(pid) if self.native.gui.GetWindowText(h) == title])

        return Window(self, pid, self.wait(_deadline(timeout), find), find)


@final
class Window:
    def __init__(self, desktop: Desktop, pid: int, hwnd: int, locate: Callable[[], int | None]) -> None:
        self._desktop: Desktop = desktop
        self._pid: int = pid
        self._hwnd: int = hwnd
        self._locate: Callable[[], int | None] = locate

    def _current(self) -> None:
        if self._locate() != self._hwnd:
            message = "原窗口已关闭或重建"
            raise DriverError(message)

    def _controls(self, role: str) -> list[_Control]:
        self._current()
        root = _unique(self._desktop.ui.windows(handle=self._hwnd, visible_only=True))
        if root is None or root.process_id() != self._pid or not root.is_visible():
            return []
        return [
            child
            for child in root.descendants(control_type=role)
            if child.process_id() == self._pid and child.is_visible()
        ]

    def _find(self, role: str, matches: Callable[[_Info], bool]) -> _Control | None:
        item = _unique([child for child in self._controls(role) if matches(child.element_info)])
        if item is not None and item.element_info.element.CurrentIsPassword:
            message = "不能读取或操作受保护输入"
            raise BlockedError(message)
        return item

    def _ready(self, role: str, label: str, until: float) -> _Control:
        if not label.strip():
            message = "控件标识不能为空"
            raise DriverError(message)

        def matches(info: _Info) -> bool:
            return info.name == label or (role == "Edit" and info.element.CurrentHelpText == label)

        def enabled() -> _Control | None:
            item = self._find(role, matches)
            if item is None or not item.is_enabled():
                return None
            self._desktop.native.focus(self._hwnd)
            return item

        return self._desktop.wait(until, enabled)

    def wait_for(self, predicate: Callable[[], bool], *, timeout: float = 10.0) -> None:
        _ = self._desktop.wait(_deadline(timeout), lambda: True if predicate() else None)

    def texts(self) -> list[str]:
        return [item.element_info.name for item in self._controls("Text")]

    def has_text(self, text: str) -> bool:
        # 仅重读失效的控件；成功读取后即使不匹配也立即返回。
        return self._desktop.wait(_deadline(10.0), lambda: text in self.texts())

    def enabled(self, role: str, *, name: str, timeout: float = 10.0) -> bool:
        def state() -> bool | None:
            item = self._find(role, lambda info: info.name == name)
            return item.is_enabled() if item is not None else None

        return self._desktop.wait(_deadline(timeout), state)

    def value(self, placeholder: str, *, timeout: float = 10.0) -> str:
        def read() -> str | None:
            item = self._find("Edit", lambda info: placeholder in (info.name, info.element.CurrentHelpText))
            return item.iface_value.CurrentValue if item is not None else None

        return self._desktop.wait(_deadline(timeout), read)

    def scroll_down(self, *, anchor: str) -> None:
        bounds = self._ready("Button", anchor, _deadline(10)).rectangle()
        point = ((bounds.left + bounds.right) // 2, (bounds.top + bounds.bottom) // 2)
        self._desktop.native.scroll_down(self._hwnd, point)

    def file_summary(self) -> str:
        def read() -> str | None:
            values = [
                item.iface_value.CurrentValue
                for item in self._controls("Edit")
                if not item.element_info.element.CurrentIsPassword and item.iface_value.CurrentIsReadOnly
            ]
            return _unique(
                [value for value in values if any(line.startswith("目标目录：") for line in value.splitlines())]
            )

        return self._desktop.wait(_deadline(10), read)

    def wait_text(self, prefixes: tuple[str, ...], *, timeout: float = 10.0) -> str:
        if not prefixes or not all(prefix.strip() for prefix in prefixes):
            message = "文本前缀不能为空"
            raise DriverError(message)
        previous: str | None = None

        def stable() -> str | None:
            nonlocal previous
            last, previous = previous, None
            item = self._find("Text", lambda info: info.name.startswith(prefixes))
            if item is None:
                return None
            text = item.element_info.name
            previous = text
            if text != last:
                return None
            return text

        return self._desktop.wait(_deadline(timeout), stable)

    def wait_text_prefix(self, prefixes: tuple[str, ...], *, timeout: float = 10.0) -> str:
        text = self.wait_text(prefixes, timeout=timeout)
        return next(prefix for prefix in prefixes if text.startswith(prefix))

    def invoke(self, role: str, *, name: str, timeout: float = 10.0) -> None:
        item = self._ready(role, name, _deadline(timeout))
        try:
            item.invoke()
        except self._desktop.errors:
            message = "操作送达状态未知"
            raise UnknownResultError(message) from None

    def confirm_files(self, directory: Path, acknowledgement: str) -> None:
        # 确认框里才是即将执行的范围，不能只凭此前输入的路径勾选永久删除。
        expected = f"目标目录：{directory}"
        if expected not in self.file_summary().splitlines() or self.enabled("Button", name="确认"):
            message = "文件确认范围与本轮输入不一致或已被勾选"
            raise BlockedError(message)
        self.invoke("CheckBox", name=acknowledgement)
        self.wait_for(lambda: self.enabled("Button", name="确认"))
        if expected not in self.file_summary().splitlines():
            message = "确认时文件处理范围已改变"
            raise BlockedError(message)
        self.invoke("Button", name="确认")

    def submit(self, name: str, prefixes: tuple[str, ...], *, timeout: float = 30.0) -> str:
        with suppress(UnknownResultError):
            self.invoke("Button", name=name)
        try:
            return self.wait_text(prefixes, timeout=timeout)
        except (BlockedError, DriverError, KeyboardInterrupt) as error:
            message = "无法确认本次操作的最终结果"
            raise UnknownResultError(message) from error

    def set_text(self, value: str, *, placeholder: str, timeout: float = 10.0) -> None:
        until = _deadline(timeout)
        item = self._ready("Edit", placeholder, until)
        try:
            pattern = item.iface_value
            if pattern.CurrentValue == value:
                return
            if pattern.CurrentIsReadOnly:
                message = "目标输入框为只读状态"
                raise BlockedError(message)
            self._current()
            self._desktop.native.focus(self._hwnd)
        except self._desktop.errors:
            message = "无法确认输入框状态"
            raise DriverError(message) from None
        if monotonic() >= until:
            message = "输入前观察时限已耗尽"
            raise DriverError(message)

        # 写入后占位文字可能消失。只回读原控件，不按位置重新定位或再次写入。
        def written() -> bool | None:
            self._current()
            return True if pattern.CurrentValue == value else None

        try:
            with suppress(*self._desktop.errors):
                pattern.SetValue(value)
            _ = self._desktop.wait(until, written)
        except (BlockedError, DriverError, KeyboardInterrupt):
            message = "未能确认本次输入结果"
            raise UnknownResultError(message) from None
