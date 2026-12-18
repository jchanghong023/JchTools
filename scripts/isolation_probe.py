"""验收进程的隔离启动证据；不依赖 GUI 驱动或业务验收模块。."""

from __future__ import annotations

import re
import secrets
import time
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import subprocess
    from collections.abc import Mapping

__all__ = [
    "_CURRENT_PRODUCT_LOG",
    "_HISTORICAL_PRODUCT_LOG",
    "_ISOLATED_LOG_DIRECTORIES",
    "_is_under_tmp",
    "_isolated_log_paths",
    "_wait_process_isolation",
    "launch_environment",
]

ROOT = Path(__file__).resolve().parent.parent
TMP_ROOT = ROOT / ".tmp"
_PRODUCT_LOG_DATE = r"[0-9]{4}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12][0-9]|3[01])"
_CURRENT_PRODUCT_LOG = re.compile(r"(?:debug|info|warn|error)\.log")
_HISTORICAL_PRODUCT_LOG = re.compile(
    rf"(?:jchtools\.{_PRODUCT_LOG_DATE}\.[0-9]+-[0-9]+-[0-9]+(?:\.[0-9]+)?\.log"
    rf"|jchtools\.{_PRODUCT_LOG_DATE}\.[0-9]+(?:\.[0-9]+)?\.log|jchtools\.log\.{_PRODUCT_LOG_DATE})"
)
_DIAGNOSTIC_LOG_FILES = ("debug.log", "info.log", "warn.log", "error.log")
_ISOLATED_LOG_DIRECTORIES = ("logs", "logs-fallback")
_LOG_FIELDS = re.compile(r'(?P<key>[A-Za-z_][A-Za-z0-9_]*)=(?P<value>"(?:[^"\\]|\\.)*"|[^\s"]+)')
_STARTUP_PREFIX = re.compile(r"\S+ \[[^\[\]\r\n]+\] \[INFO\] ")
_STARTUP_KEYS = ("component", "event", "role", "run_id", "test_launch")


def _is_under_tmp(path: Path) -> bool:
    """解析链接后确认路径仍位于仓库 .tmp，避免验收输入/产物绕出隔离区。."""
    try:
        resolved = path.resolve()
    except (OSError, RuntimeError, ValueError):
        return False
    return resolved.is_relative_to(TMP_ROOT)


def _isolated_log_paths(state: Path) -> list[Path]:
    """仅枚举隔离主/备用目录中当前分级诊断文件，不接受任意 .log 文件。."""
    return [
        path
        for directory in _ISOLATED_LOG_DIRECTORIES
        for name in _DIAGNOSTIC_LOG_FILES
        if (path := state / directory / name).is_file() and _is_under_tmp(path)
    ]


def _normalized(value: str) -> str:
    """去掉字段值的成对引号，使带引号与裸值两种写法可比。."""
    if len(value) > 1 and value.startswith('"') and value.endswith('"'):
        return value[1:-1]
    return value


def _startup_fields(line: str) -> dict[str, list[str]] | None:
    """校验时间/服务名/[INFO] 前缀并提取真实结构字段；缺失或重复归属字段不算启动证据。."""
    prefix = _STARTUP_PREFIX.match(line)
    if prefix is None:
        return None
    fields: dict[str, list[str]] = {key: [] for key in _STARTUP_KEYS}
    for match in _LOG_FIELDS.finditer(line, prefix.end()):
        key = match["key"]
        if key in fields:
            fields[key].append(_normalized(match["value"]))
    if fields["component"] != ["logging"] or fields["event"] != ["application_started"]:
        return None
    if len(fields["role"]) != 1 or len(fields["run_id"]) != 1 or not fields["run_id"][0]:
        return None
    return fields


def launch_environment(environment: Mapping[str, str]) -> tuple[dict[str, str], str]:
    """单次启动标记仅交给被验收的子进程，避免并发同角色实例相互授权。."""
    marker = secrets.token_hex(16)
    return {**environment, "JCHTOOLS_TEST_LAUNCH": marker}, marker


def _process_isolation_ready(state: Path, role: str, marker: str) -> bool:
    """隔离 SQLite 和本次启动的同角色日志必须同时存在。."""
    database = state / "config.sqlite3"
    if not database.is_file() or not _is_under_tmp(database):
        return False
    for path in _isolated_log_paths(state):
        if path.name != "info.log":
            continue
        try:
            with path.open(encoding="utf-8", errors="replace") as stream:
                for line in stream:
                    if marker not in line:
                        continue
                    fields = _startup_fields(line)
                    if fields and fields["role"] == [role] and fields["test_launch"] == [marker]:
                        return True
        except OSError:
            continue
    return False


def _wait_process_isolation(
    state: Path,
    proc: subprocess.Popen[bytes],
    role: str,
    marker: str,
    deadline: float,
) -> bool:
    """在发起业务操作前有界等待实际隔离证据，无法证明时 fail-closed 拒绝。."""
    while time.monotonic() < deadline:
        if _process_isolation_ready(state, role, marker):
            return True
        if proc.poll() is not None:
            return False
        time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
    return False
