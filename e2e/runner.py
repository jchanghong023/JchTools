"""获准后用 pytest 串行运行完整流程，只向报告传递结构化结果."""

from __future__ import annotations

import os
import traceback
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from time import perf_counter
from typing import TYPE_CHECKING, final

import pytest

from e2e.environment import Reservation, build_desktop, build_payload
from e2e.model import BlockedError, DriverError, Finding, Status, UnknownResultError
from e2e.pages.toolbox import Toolbox
from e2e.reporting import BLOCKED_REASONS
from e2e.windows.native import load_module

if TYPE_CHECKING:
    from collections.abc import Iterator

    from e2e.environment import Session
    from e2e.model import Flow, Plan
    from e2e.reporting import Report

_RUN_ERRORS = (
    BlockedError,
    DriverError,
    UnknownResultError,
    OSError,
    RuntimeError,
    ValueError,
    ImportError,
    KeyboardInterrupt,
)


@final
class Evidence:
    def __init__(self, flow: Flow, report: Report, session: Session | None = None) -> None:
        self.flow = flow
        self.report = report
        self.session = session
        self.started = perf_counter()
        self.pending = set(flow.checks)

    def check(self, check: str, *, matched: bool) -> None:
        if self.session is None or not self.session.started:
            message = "本流程尚未启动并核实被测产品，不能记录验收判定。"
            raise DriverError(message)
        if check not in self.flow.checks or type(matched) is not bool:
            message = "验收判定必须属于当前流程并给出明确的布尔结果。"
            raise DriverError(message)
        self.pending.discard(check)
        status = Status.PASS if matched else Status.FAIL
        self.report.findings.append(Finding(self.flow.nodeid, check, status, "call", perf_counter() - self.started))

    def incomplete(self, status: Status, stage: str) -> None:
        self.report.issues.append(f"{stage}_{status.value}")
        seconds = perf_counter() - self.started
        self.report.findings.extend(
            Finding(self.flow.nodeid, check, status, stage, seconds) for check in sorted(self.pending)
        )
        self.pending.clear()


def _record_status(report: Report, error: BaseException) -> Status:
    if isinstance(error, (UnknownResultError, KeyboardInterrupt)):
        return Status.UNKNOWN
    if isinstance(error, BlockedError) and (reason := str(error)) in BLOCKED_REASONS:
        report.issues.append(reason)
    if isinstance(error.__cause__, UnknownResultError):
        return Status.UNKNOWN
    if isinstance(error, (BlockedError, ImportError, pytest.skip.Exception)):
        return Status.BLOCKED
    return Status.DRIVER


def _matches(item: pytest.Item, flow: Flow) -> bool:
    marks = list(item.iter_markers(name="acceptance"))
    if len(marks) != 1:
        return False
    marker = marks[0]
    return marker.args == (flow.checks,) and (
        marker.kwargs == {"special": flow.special} or (not marker.kwargs and not flow.special)
    )


@final
class _Plugin:
    def __init__(self, plan: Plan, report: Report, reservation: Reservation) -> None:
        self.flows = {flow.nodeid: flow for flow in plan.flows}
        self.report = report
        self.reservation = reservation
        self.current: Evidence | None = None
        self.collection_started = perf_counter()

    def pytest_collection_finish(self) -> None:
        self.report.timings["collection"] = perf_counter() - self.collection_started

    def pytest_collectreport(self, report: pytest.CollectReport) -> None:
        if not report.passed:
            self.report.issues.append("collection_blocked" if report.skipped else "collection_driver")

    def pytest_collection_modifyitems(self, items: list[pytest.Item]) -> None:
        if sorted(item.nodeid for item in items) != sorted(self.flows) or not all(
            _matches(item, self.flows[item.nodeid]) for item in items
        ):
            items.clear()
            self.report.issues.append("collection_mismatch")

    def pytest_runtest_logstart(self, nodeid: str) -> None:
        self.current = Evidence(self.flows[nodeid], self.report)

    @pytest.fixture(autouse=True)
    def session(self) -> Iterator[Session]:
        with self.reservation.session() as active:
            yield active

    @pytest.fixture
    def toolbox(self, session: Session) -> Toolbox:
        return Toolbox(session)

    @pytest.fixture
    def evidence(self, session: Session) -> Evidence:
        assert self.current is not None
        self.current.session = session
        return self.current

    def pytest_runtest_makereport(self, item: pytest.Item, call: pytest.CallInfo[object]) -> None:
        assert self.current is not None
        if call.excinfo is not None:
            error = call.excinfo.value
            self.current.incomplete(_record_status(self.report, error), call.when)
            # 仅保留验收代码的调用位置，不落盘异常原文、参数、业务正文或控件树。
            folder = Path(__file__).parent
            self.report.locations[f"{item.nodeid}:{call.when}"] = [
                f"e2e/{path.relative_to(folder).as_posix()}:{number}"
                for frame, number in traceback.walk_tb(error.__traceback__)
                if (path := Path(frame.f_code.co_filename)).is_relative_to(folder)
            ]
            item.session.shouldstop = "验收异常，停止后续操作。"
        elif call.when == "call" and self.current.pending:
            self.current.incomplete(Status.NOT_RUN, call.when)
        if call.when == "teardown":
            self.report.timings[item.nodeid] = perf_counter() - self.current.started
            self.current = None

    def pytest_keyboard_interrupt(self) -> None:
        if self.current is not None:
            self.current.incomplete(Status.UNKNOWN, "call")
            self.report.timings[self.current.flow.nodeid] = perf_counter() - self.current.started
            self.current = None


def _run(root: Path, plugin: _Plugin) -> None:
    # 不接受环境注入的插件、重跑、过滤条件或日志目的地。
    os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    for name in ("PYTEST_ADDOPTS", "PYTEST_PLUGINS", "PYTEST_DEBUG"):
        _ = os.environ.pop(name, None)
    options = [
        f"--rootdir={root}",
        "-c",
        str(root / "pyproject.toml"),
        "-o",
        "addopts=",
        "-o",
        "markers=acceptance: 已审定的验收条件",
        "--noconftest",
        "--import-mode=importlib",
        "--assert=plain",
        "-p",
        "no:cacheprovider",
        "-p",
        "no:terminal",
        "-p",
        "no:logging",
        "-p",
        "no:faulthandler",
    ]
    with Path(os.devnull).open("w", encoding="utf-8") as sink, redirect_stdout(sink), redirect_stderr(sink):
        code = pytest.main([*options, *(str(root / nodeid) for nodeid in plugin.flows)], plugins=[plugin])
    if code != pytest.ExitCode.OK:
        plugin.report.issues.append("pytest_failed")


def _record_error(report: Report, stage: str, error: BaseException) -> None:
    status = Status.BLOCKED if isinstance(error, (OSError, KeyboardInterrupt)) else _record_status(report, error)
    report.issues.append(f"{stage}_{status.value}")
    if stage in {"build", "preflight"}:
        if isinstance(error, ImportError) or isinstance(error.__cause__, ImportError):
            report.issues.append("dependency_missing")
        report.findings.extend(
            Finding(flow.nodeid, check, status, stage) for flow in report.plan.flows for check in flow.checks
        )


def _check_dependencies() -> None:
    # 桌面驱动通常在启动主程序后才初始化，先确认运行依赖。
    try:
        for module in (
            "win32api",
            "win32event",
            "win32file",
            "win32gui",
            "win32process",
            "win32ts",
            "psutil",
            "pywinauto.uia_defines",
        ):
            _ = load_module(module)
    except (OSError, AttributeError) as error:
        reason = "dependency_missing"
        raise BlockedError(reason) from error


def execute(root: Path, plan: Plan, report: Report, payload: Path | None) -> None:
    if plan.special and len(plan.flows) != 1:
        report.issues.append("special_selection")
        return
    if plan.catalog.issues or plan.issues or not plan.selected or not plan.flows:
        return
    report.identity["source"] = "source" if payload is None else "payload"
    if payload is None:
        build_started = perf_counter()
        try:
            needs_host = any(key.startswith("system-pressure-logging/") for key in plan.selected)
            payload = build_payload(root) if needs_host else build_desktop(root)
        except _RUN_ERRORS as error:
            _record_error(report, "build", error)
            return
        finally:
            report.timings["build"] = perf_counter() - build_started
    stage = "preflight"
    acceptance_started = started = perf_counter()
    try:
        _check_dependencies()
        with Reservation(payload) as reservation:
            report.identity.update(reservation.identity)
            report.timings[stage] = perf_counter() - started
            plugin = _Plugin(plan, report, reservation)
            try:
                _run(root, plugin)
            except _RUN_ERRORS as error:
                # 在清理前记录原始故障，清理失败时仍能分别报告。
                _record_error(report, "collection", error)
            finally:
                stage = "restore"
                started = perf_counter()
                if "collection" not in report.timings:
                    report.timings["collection"] = started - plugin.collection_started
    except _RUN_ERRORS as error:
        _record_error(report, stage, error)
    finally:
        finished = perf_counter()
        report.timings[stage] = finished - started
        report.timings["acceptance"] = finished - acceptance_started
