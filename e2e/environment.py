"""在当前登录桌面打开工具箱，只操作本轮主进程和合成资料."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import tempfile
from contextlib import ExitStack, contextmanager, suppress
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Self, cast

from e2e.isolation import local, lock_executable, require, reserve_desktop
from e2e.model import BlockedError, DriverError, UnknownResultError
from e2e.windows.driver import Desktop
from e2e.windows.native import load_module

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Sequence
    from types import TracebackType
    from typing import Protocol

    class _Api(Protocol):
        error: type[Exception]
        GetFileVersionInfo: Callable[[str, str], dict[str, int]]

    class _Process(Protocol):
        def exe(self) -> str: ...
        def create_time(self) -> float: ...
        def cmdline(self) -> list[str]: ...

    class _System(Protocol):
        Error: type[Exception]
        Process: Callable[[int], _Process]

    class _Terminal(Protocol):
        ProcessIdToSessionId: Callable[[int], int]
        WTSEnumerateProcesses: Callable[[], Sequence[tuple[int, int, str | None, object]]]


_MAIN = "JchTools.exe"
_CARGO_MISSING = "cargo_missing"
_BUILD_FAILED = "build_failed"
_ARTIFACT_MISSING = "build_artifact_missing"
_parse_json: Callable[[bytes], object] = json.loads
_MISSING = "local_target_missing"
_BUSY = "local_desktop_busy"
_MISMATCH = "local_process_mismatch"
_CLEANUP = "local_cleanup_failed"
_DEPENDENCY = "dependency_missing"


@contextmanager
def _windows(reason: str) -> Generator[None]:
    if os.name != "nt":
        raise BlockedError(_DEPENDENCY)
    try:
        api = cast("_Api", load_module("win32api"))
        system = cast("_System", load_module("psutil"))
        try:
            yield
        except (api.error, system.Error, BlockedError, OSError, ValueError) as error:
            raise BlockedError(reason) from error
    except (ImportError, AttributeError) as error:
        raise BlockedError(_DEPENDENCY) from error


def _desktop_artifact(root: Path, output: bytes) -> Path:
    manifest = root.absolute() / "Cargo.toml"
    products: set[Path] = set()
    for line in output.splitlines():
        match _parse_json(line):
            case {
                "reason": "compiler-artifact",
                "manifest_path": str(source),
                "target": {"kind": ["bin"], "name": "JchTools"},
                "profile": {"test": False},
                "executable": str(path),
            } if Path(source) == manifest:
                products.add(Path(path))
            case _:
                continue
    if len(products) != 1:
        raise BlockedError(_ARTIFACT_MISSING)
    executable = products.pop()
    if not executable.is_absolute() or executable.name != _MAIN or not executable.is_file():
        raise BlockedError(_ARTIFACT_MISSING)
    return executable.parent


def build_desktop(root: Path) -> Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        raise BlockedError(_CARGO_MISSING)
    command = [
        cargo,
        "build",
        "--locked",
        "-p",
        "jchtools",
        "--bin",
        "JchTools",
        "--message-format=json-render-diagnostics",
    ]
    try:
        output = subprocess.check_output(command, cwd=root)
    except (OSError, subprocess.CalledProcessError) as error:
        raise BlockedError(_BUILD_FAILED) from error
    try:
        return _desktop_artifact(root, output)
    except (OSError, ValueError) as error:
        raise BlockedError(_ARTIFACT_MISSING) from error


def build_payload(root: Path) -> Path:
    # 复用开发目录的构建、资产组装及校验，不猜测最近的输出目录。
    shell = shutil.which("pwsh.exe") or shutil.which("powershell.exe")
    reason = "payload_build_failed"
    if not shell:
        raise BlockedError(reason)
    script = (
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
        ". ./scripts/prepare-dev.ps1 -Offline -Debug:$false; [Console]::WriteLine('E2E_PAYLOAD=' + $payload.directory)"
    )
    try:
        output = subprocess.check_output([shell, "-NoProfile", "-NonInteractive", "-Command", script], cwd=root)
        paths = [
            Path(line.removeprefix(b"E2E_PAYLOAD=").decode())
            for line in output.splitlines()
            if line.startswith(b"E2E_PAYLOAD=")
        ]
        if len(paths) == 1 and paths[0].parent.parent == root / ".tmp" and paths[0].name == "payload":
            return local(paths[0])
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        raise BlockedError(reason) from error
    raise BlockedError(reason)


def _version(executable: Path) -> str:
    api = cast("_Api", load_module("win32api"))
    try:
        info = api.GetFileVersionInfo(str(executable), "\\")
    except api.error:
        return "unknown"
    high, low = info["FileVersionMS"], info["FileVersionLS"]
    return f"{high >> 16}.{high & 0xFFFF}.{low >> 16}.{low & 0xFFFF}"


def _remove_readonly(operation: object, name: str, error: BaseException) -> None:
    # Windows 上 Git 对象默认为只读。只处理本轮目录中删除失败的独占普通文件。
    if operation is not os.unlink or not isinstance(error, PermissionError):
        raise error
    path = local(Path(name))
    info = path.stat()
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_nlink != 1
        or not info.st_file_attributes & stat.FILE_ATTRIBUTE_READONLY
    ):
        raise error
    path.chmod(stat.S_IWRITE)
    path.unlink()


@dataclass
class Reservation:
    payload: Path
    identity: dict[str, str] = field(init=False, default_factory=dict)
    _locks: ExitStack | None = field(init=False, default=None)
    _image: os.stat_result = field(init=False)
    _dirty: bool = field(init=False, default=False)

    def __enter__(self) -> Self:
        with ExitStack() as locks:
            with _windows(_BUSY):
                require(self._locks is None and not self._dirty)
                reserve_desktop(locks)
            with _windows(_MISSING):
                self.payload = self.payload.absolute()
                executable = self.payload / _MAIN
                self._image = lock_executable(executable, locks)
                with executable.open("rb") as stream:
                    digest = hashlib.file_digest(stream, "sha256").hexdigest()
                self.identity = {"build": "Local", "version": _version(executable), "payload_sha256": digest}
            self._locks = locks.pop_all()
        return self

    def __exit__(
        self, _kind: type[BaseException] | None, _value: BaseException | None, _trace: TracebackType | None
    ) -> None:
        locks = self._locks
        self._locks = None
        if locks is not None:
            with _windows(_CLEANUP):
                locks.close()

    @contextmanager
    def session(self) -> Generator[Session]:
        if self._locks is None or self._dirty:
            raise BlockedError(_BUSY)
        with _windows(_CLEANUP):
            temp = Path(__file__).resolve().parents[1] / ".tmp"
            temp.mkdir(exist_ok=True)
            work = Path(tempfile.mkdtemp(prefix="e2e-work-", dir=local(temp)))
            session = Session(work, self.payload / _MAIN, self._image, local(work).stat())
        self._dirty = True
        try:
            yield session
        finally:
            session.close()
            self._dirty = False


@dataclass
class Session:
    work: Path
    _executable: Path
    _image: os.stat_result
    _original: os.stat_result
    started: bool = field(init=False, default=False)
    _root: subprocess.Popen[bytes] | None = field(init=False, default=None)
    _closed: bool = field(init=False, default=False)
    _external: tuple[Path, os.stat_result] | None = field(init=False, default=None)

    @property
    def files(self) -> Path:
        # H-06 会拒绝在仓库内运行整理和解压，独占的业务输入必须建在工作树外。
        if self._external is None:
            with _windows(_MISSING):
                parent = local(Path(tempfile.gettempdir()))
                require(not any((folder / ".git").exists() for folder in (parent, *parent.parents)))
                directory = Path(tempfile.mkdtemp(prefix="jchtools-e2e-", dir=parent))
                self._external = directory, local(directory).stat()
        return self._external[0]

    @property
    def payload(self) -> Path:
        return self._executable.parent

    def require_background(self) -> None:
        if not (self.payload / "JchTools.Background.exe").is_file(follow_symlinks=False):
            reason = "background_missing"
            raise BlockedError(reason)

    def background_identity(self) -> tuple[int, float] | None:
        with _windows("background_unconfirmed"):
            system = cast("_System", load_module("psutil"))
            terminal = cast("_Terminal", load_module("win32ts"))
            current = terminal.ProcessIdToSessionId(os.getpid())
            target = local(self.payload / "JchTools.Background.exe")
            matches: list[tuple[int, float]] = []
            for session, pid, name, _ in terminal.WTSEnumerateProcesses():
                if session == current and name and name.lower() == target.name.lower():
                    process = system.Process(pid)
                    if Path(process.exe()) == target and process.cmdline()[1:2] == ["--service"]:
                        matches.append((pid, process.create_time()))
            require(len(matches) <= 1)
            return matches[0] if matches else None

    def launch(self) -> int:
        with _windows(_MISSING):
            require(os.path.samestat(local(self._executable).stat(), self._image))
        with _windows(_BUSY):
            _ = Desktop(self.owns).native.foreground()
            terminal = cast("_Terminal", load_module("win32ts"))
            current = terminal.ProcessIdToSessionId(os.getpid())
            require(current > 0)
            processes = terminal.WTSEnumerateProcesses()
        if any(session == current and image and image.lower() == _MAIN.lower() for session, _, image, _ in processes):
            message = "local_main_open"
            raise BlockedError(message)
        with _windows(_MISMATCH):
            require(self._root is None and not self._closed)
            system = cast("_System", load_module("psutil"))
            self._root = subprocess.Popen([self._executable], cwd=self._executable.parent)
            pid = self._root.pid
            require(terminal.ProcessIdToSessionId(pid) == current)
            require(Path(system.Process(pid).exe()) == self._executable and self._root.poll() is None)
            self.started = True
            return pid

    def owns(self, pid: int) -> bool:
        # Popen 持有原进程句柄；退出后即使 PID 被复用，也不能再操作该窗口。
        root = self._root
        return self.started and root is not None and pid == root.pid and root.poll() is None

    def _quit(self, root: subprocess.Popen[bytes]) -> None:
        if root.poll() is None:
            require(self.started)
            window = Desktop(self.owns).window(root.pid, "秒启工具箱")
            # 不接管已有确认。只处理本轮关窗后同一前台出现的停止提示。
            prompt = "停止任务并关闭"
            require(not window.has_text(prompt))
            with suppress(UnknownResultError):
                window.invoke("Button", name="关闭")
            try:
                window.wait_for(lambda: root.poll() is not None or prompt in window.texts())
            except (BlockedError, DriverError):
                # 窗口可能先于进程消失；此后只等待原句柄，不再投递输入。
                require(root.wait(timeout=10) == 0)
                return
            if root.poll() is None:
                with suppress(UnknownResultError):
                    window.invoke("Button", name="停止并关闭")
        require(root.wait(timeout=10) == 0)

    def close_main(self) -> None:
        with _windows(_CLEANUP):
            if self._root is not None:
                try:
                    self._quit(self._root)
                except (DriverError, subprocess.TimeoutExpired) as error:
                    raise BlockedError(_CLEANUP) from error
                self._root = None

    def close(self) -> None:
        if self._closed:
            return
        self.close_main()
        with _windows(_CLEANUP):
            if self._external is not None:
                directory, original = self._external
                require(os.path.samestat(local(directory).stat(), original))
                shutil.rmtree(directory)
            require(os.path.samestat(local(self.work).stat(), self._original))
            shutil.rmtree(self.work, onexc=_remove_readonly)
            self._closed = True
