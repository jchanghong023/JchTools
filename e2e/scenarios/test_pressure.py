from __future__ import annotations

import csv
import os
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from itertools import groupby
from math import isfinite
from pathlib import Path
from time import monotonic, sleep
from typing import TYPE_CHECKING, cast

import pytest

from e2e.isolation import local, require
from e2e.model import BlockedError, DriverError, UnknownResultError
from e2e.windows.native import load_module

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping
    from typing import Protocol

    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence
    from e2e.windows.driver import Window

    class _Api(Protocol):
        GetTempPath: Callable[[], str]

    class _System(Protocol):
        def disk_io_counters(self, *, perdisk: bool, nowrap: bool) -> Mapping[str, object]: ...


_NAME = "秒启工具箱-performance.csv"
_IDLE = "未运行 · 记录已停止"
_RUNNING = "正在记录 · 独立后台运行中"
_WARNING = "记录异常 · 独立后台仍在运行"
_ERROR = "记录已停止 · 请查看错误"
_PERIOD = 2.0
_HEADER = [
    "timestamp_utc",
    "cpu_percent",
    "memory_percent",
    "physical_disk_number",
    "disk_busy_percent",
    "disk_read_MiB_per_s",
    "disk_write_MiB_per_s",
]
_PERCENT = 100


def _require_absent(path: Path) -> None:
    try:
        _ = path.lstat()
    except FileNotFoundError:
        return
    message = "压力记录输出位置已有文件，不能启动采集"
    raise BlockedError(message)


def _unused_output() -> Path:
    # 不尝试打开已有文件；即使失效链接、备用落点或其他登录会话占用也不接管。
    try:
        temp = local(Path(cast("_Api", load_module("win32api")).GetTempPath()))
        drives = os.listdrives()
        require(drives)
        drive = Path("D:/")
        root = local(drive) if drive in map(Path, drives) else temp
        for folder in {temp, root}:
            _require_absent(folder / _NAME)
    except OSError as error:
        message = "无法确认压力记录输出位置空闲"
        raise BlockedError(message) from error
    return root / _NAME


def _read(path: Path) -> bytes:
    try:
        info = local(path).lstat()
        require(info.st_nlink == 1 and path.is_file(follow_symlinks=False))
        return path.read_bytes()
    except FileNotFoundError:
        return b""


def _samples(content: bytes, started: datetime) -> list[list[list[str]]]:
    try:
        rows = csv.reader(content.decode().splitlines(), strict=True)
        if next(rows, None) != _HEADER:
            return []
        samples: list[list[list[str]]] = []
        # CSV 时间精度为毫秒。
        previous = started - timedelta(milliseconds=1)
        for stamp, group in groupby(rows, key=lambda row: row[0] if row else ""):
            at = datetime.fromisoformat(stamp)
            sample = list(group)
            if not stamp.endswith("Z") or not previous < at <= datetime.now(UTC):
                return []
            if any(len(row) != len(_HEADER) for row in sample):
                return []
            samples.append(sample)
            previous = at
    except (ValueError, csv.Error):
        return []
    return samples


def _measured(sample: list[list[str]], disks: set[str]) -> bool:
    if len(sample) != len(disks) or {row[3] for row in sample} != disks:
        return False
    try:
        for row in sample:
            if row[1:3] != sample[0][1:3] or not all(0 <= float(row[i]) <= _PERCENT for i in (1, 2, 4)):
                return False
            if not all(isfinite(rate) and rate >= 0 for rate in map(float, row[5:])):
                return False
    except ValueError:
        return False
    return True


@dataclass
class _Observation:
    first: bytes = b""
    latest: bytes = b""

    def observe(self, path: Path) -> None:
        # 保存已观察的版本，即使第二次采样中断也不靠收尾时的文件认领。
        self.first = _read(path)
        until = monotonic() + 3 * _PERIOD
        while monotonic() < until:
            sleep(0.1)
            latest = _read(path)
            if latest and latest != self.first:
                if self.first:
                    self.latest = latest
                    return
                self.first = latest


def _retained(window: Window, path: Path, latest: bytes) -> os.stat_result | None:
    stopped = _read(path)
    before = path.lstat() if stopped else None
    # 跨过下一个真实采样周期，同时检查没有用相同内容重写或替换文件。
    sleep(_PERIOD + 0.5)
    after = _read(path)
    info = path.lstat() if after else None
    stable = (
        before is not None
        and info is not None
        and os.path.samestat(before, info)
        and before.st_mtime_ns == info.st_mtime_ns
        and stopped == after
    )
    idle = window.has_text(_IDLE) and not window.enabled("Button", name="停止记录")
    if not after:
        message = "未能观察到本轮采样文件"
        raise UnknownResultError(message)
    return info if latest and idle and stable and after.startswith(latest) else None


def _stop(
    session: Session, window: Window, host: tuple[int, float], path: Path, observed: bytes
) -> os.stat_result | None:
    # 启动操作被中断时，仅观察原请求；处理中按钮暂时禁用，不代表采集已停止。
    terminal = window.wait_text((_RUNNING, _WARNING, _ERROR, _IDLE), timeout=30.0)
    require(session.background_identity() == host and window.has_text(str(path)))
    if terminal in {_RUNNING, _WARNING}:
        result = window.submit("停止记录", (_IDLE, _ERROR))
        if result != _IDLE:
            message = "无法确认本轮压力采集已正常停止"
            raise UnknownResultError(message)
    if terminal != _RUNNING or not observed:
        message = "没有本轮正常采集期间的文件证据，不能认领 CSV"
        raise UnknownResultError(message)
    return _retained(window, path, observed)


def _cleanup(path: Path, info: os.stat_result | None, started: datetime) -> None:
    if info is None or not _samples(_read(path), started):
        message = "无法确认本轮采样文件归属"
        raise BlockedError(message)
    require(os.path.samestat(local(path).lstat(), info) and path.stat().st_mtime_ns == info.st_mtime_ns)
    path.unlink()


@pytest.mark.acceptance(
    {
        "system-pressure-logging/live-csv": "a06db84c549a5ad283c8424dc5ca6346814fb1029784ab79ff514d8efd90a521",
        "system-pressure-logging/initial-interval-unavailable": (
            "0bf91c57b8919303cd84390927261782b3e7716f00482d07d4c91be87b5ca1d2"
        ),
        "system-pressure-logging/sampled-load": "8b470ac8cbcc610c8710508913e8ea6bd8df0f8578699c52cd2925e660e05634",
        "system-pressure-logging/stopped-records-preserved": (
            "64d7b90ed8074b1d234e2dc035897b7a78cb5f0378a6603da92fd21356a3c16f"
        ),
    },
    special=True,
)
def test_pressure(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    session.require_background()
    path = _unused_output()
    system = cast("_System", load_module("psutil"))
    disks = {name.removeprefix("PhysicalDrive") for name in system.disk_io_counters(perdisk=True, nowrap=False)}
    require(disks and all(number.isdecimal() for number in disks))
    window = toolbox.open("系统压力记录")
    require(window.wait_text((_IDLE, _RUNNING, _WARNING, _ERROR)) == _IDLE)
    require(str(path) in window.texts() and not window.enabled("Button", name="停止记录"))
    window.wait_for(lambda: session.background_identity() is not None)
    host = session.background_identity()
    require(host is not None and _unused_output() == path)
    assert host is not None
    started = datetime.now(UTC)
    observation = _Observation()
    completed = False
    try:
        status = window.submit("开始记录", (_RUNNING, _WARNING, _ERROR))
        recording = status == _RUNNING
        if not recording:
            evidence.check("system-pressure-logging/live-csv", matched=recording)
            message = "压力采集没有正常启动"
            raise UnknownResultError(message)
        observation.observe(path)
        running = {_RUNNING, str(path)}.issubset(window.texts())
        completed = True
    finally:
        try:
            info = _stop(session, window, host, path, observation.latest or observation.first)
            if completed:
                evidence.check("system-pressure-logging/stopped-records-preserved", matched=info is not None)
            require(session.background_identity() == host and window.has_text(str(path)))
            _cleanup(path, info, started)
        except (BlockedError, DriverError, UnknownResultError, OSError, KeyboardInterrupt):
            # 收尾失败单列，不能覆盖采样中断的原始判定和位置。
            evidence.report.issues.append("pressure_cleanup_failed")
            if completed:
                raise
    first, latest = observation.first, observation.latest
    if not latest:
        message = "未确认本轮 CSV 的连续两次更新"
        raise UnknownResultError(message)
    samples = _samples(latest, started)
    evidence.check(
        "system-pressure-logging/live-csv",
        matched=running and bool(_samples(first, started)) and latest.startswith(first) and bool(samples[1:]),
    )
    evidence.check(
        "system-pressure-logging/initial-interval-unavailable",
        matched=bool(samples) and all(row[1] == "N/A" and row[4:] == ["N/A"] * 3 for row in samples[0]),
    )
    measured = any(_measured(sample, disks) for sample in samples[1:])
    unavailable = any("N/A" in row for sample in samples[1:] for row in sample)
    if measured or not unavailable:
        evidence.check("system-pressure-logging/sampled-load", matched=measured)
    if not measured and unavailable:
        message = "当前系统未取得完整的压力指标"
        raise BlockedError(message)
