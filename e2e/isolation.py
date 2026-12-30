"""独占本次桌面操作和主程序文件，拒绝重定向路径."""

from __future__ import annotations

import os
import re
import shutil
import stat
from pathlib import Path
from typing import TYPE_CHECKING, cast

from e2e.model import BlockedError
from e2e.windows.native import load_module

if TYPE_CHECKING:
    from collections.abc import Callable
    from contextlib import ExitStack
    from typing import Protocol

    class _Handle(Protocol):
        Close: Callable[[], None]

    class _Events(Protocol):
        CreateMutex: Callable[[None, int, str], _Handle]

    class _Api(Protocol):
        GetLastError: Callable[[], int]

    class _Files(Protocol):
        GetDriveType: Callable[[str], int]
        CreateFile: Callable[[str, int, int, None, int, int, None], _Handle]
        GENERIC_READ: int
        FILE_SHARE_READ: int
        OPEN_EXISTING: int


def require(condition: object) -> None:
    if not condition:
        message = "无法确认本机环境或资源归属"
        raise BlockedError(message)


def local(path: Path) -> Path:
    files = cast("_Files", load_module("win32file"))
    fixed = 3
    require(path.is_absolute() and re.fullmatch("[a-zA-Z]:", path.drive) is not None)
    require(files.GetDriveType(path.anchor) == fixed)
    for part in reversed((path, *path.parents)):
        require(part.name != ".." and ":" not in part.name)
        require(not part.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
    require(path.resolve(strict=True) == path)
    return path


def system_git() -> Path:
    # 禁止重定向本轮仓库、配置、索引或对象目录，保留普通的编辑器和非交互提示设置。
    harmless = {"GIT_EDITOR", "GIT_PAGER", "GIT_SEQUENCE_EDITOR", "GIT_TERMINAL_PROMPT"}
    require(not any(key.startswith("GIT_") and key not in harmless for key in os.environ))
    executable = shutil.which("git.exe")
    if not executable:
        message = "找不到系统 Git"
        raise BlockedError(message)
    return local(Path(executable))


def reserve_desktop(locks: ExitStack) -> None:
    events = cast("_Events", load_module("win32event"))
    api = cast("_Api", load_module("win32api"))
    mutex = events.CreateMutex(None, 0, r"Local\JchTools-E2E")
    status = api.GetLastError()
    _ = locks.callback(mutex.Close)
    require(status == 0)


def lock_executable(path: Path, locks: ExitStack) -> os.stat_result:
    files = cast("_Files", load_module("win32file"))
    original = local(path).stat()
    handle = files.CreateFile(str(path), files.GENERIC_READ, files.FILE_SHARE_READ, None, files.OPEN_EXISTING, 0, None)
    _ = locks.callback(handle.Close)
    require(os.path.samestat(original, path.stat()))
    return original
