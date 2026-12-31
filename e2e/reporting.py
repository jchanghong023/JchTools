from __future__ import annotations

import json
import re
from dataclasses import dataclass
from itertools import chain
from typing import TYPE_CHECKING
from uuid import uuid4

from e2e.model import Status

if TYPE_CHECKING:
    from pathlib import Path

    from e2e.model import Condition, Finding, Plan, Source

_METHODS = {False: "e2e", True: "special"}
_LABELS = {
    Status.UNKNOWN: "结果未知",
    Status.FAIL: "产品不符合",
    Status.BLOCKED: "环境阻塞",
    Status.DRIVER: "驱动故障",
    Status.UNCOVERED: "未覆盖",
    Status.NOT_RUN: "未执行",
    Status.PASS: "通过",
}
_SHARED_STAGES = ("build", "acceptance", "preflight", "collection", "restore")
_STAGES = {
    "build": "编译主程序",
    "preflight": "环境预检",
    "collection": "流程收集",
    "setup": "流程准备",
    "call": "流程执行",
    "teardown": "流程清理",
    "restore": "本机清理",
}
BLOCKED_REASONS = {
    "cargo_missing": "找不到 Cargo，无法编译主程序",
    "build_failed": "当前工作区主程序编译失败",
    "build_artifact_missing": "找不到或无法确认本轮编译的 JchTools.exe",
    "dependency_missing": "缺少验收运行依赖",
    "payload_build_failed": "当前源码的完整开发目录组装失败，请检查离线构建缓存",
    "background_missing": "指定目录缺少统一后台，请使用完整开发目录",
    "background_unconfirmed": "无法确认本轮工具箱目录在当前会话中的后台进程",
    "local_target_missing": "找不到或无法读取指定的工具箱程序",
    "local_main_open": "工具箱主窗口已打开，请先自行关闭",
    "local_desktop_busy": "当前桌面被占用或无法安全操作",
    "local_process_mismatch": "无法确认目标进程属于本轮启动的工具箱",
    "local_cleanup_failed": "未能确认本轮主窗口已关闭或临时资料已清理",
    "pressure_cleanup_failed": "未能确认本轮压力采集已停止或本轮 CSV 已清理，请人工核实",
}
_MESSAGES = {
    "invalid-specs": "批准规格损坏或编码错误",
    "missing-specs": "批准规格缺失或不可读",
    "empty-selection": "当前范围没有匹配的验收条件",
    "no-runnable-flow": "所选条件没有可执行的验收流程",
    "special_selection": "专项执行必须明确选择一个已授权的完整流程",
    "invalid_declaration": "验收流程声明无效",
    "unmatched-check": "验收声明与流程中的实际检查不匹配",
    "literal-match": "验收检查的 matched 使用了固定值，而非实际观察结果",
    "collection_mismatch": "收集到的流程或检查与计划不一致",
    **BLOCKED_REASONS,
    "empty_plan": "计划中没有可执行流程，未启动产品",
    "pytest_failed": "验收运行器未正常通过，请查看各流程结果",
    "report_directory_failed": "无法创建验收报告目录",
    "report_write_failed": "验收报告写入失败",
    "invalid_issue": "未识别的诊断信息，已隐藏原文",
}
_STAGE_MESSAGES = {
    f"{stage}_{status.value}": f"{label}：{_LABELS[status]}"
    for stage, label in _STAGES.items()
    for status in (Status.BLOCKED, Status.DRIVER, Status.UNKNOWN, Status.NOT_RUN)
}
_DOMAIN = r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*"
_KEY = rf"{_DOMAIN}/[a-z]+(?:-[a-z]+)*"
_PLAN_ISSUES = re.compile(
    "|".join(
        (
            rf"(?:invalid-marker|orphan-marker|orphan-scenario|ambiguous-source):{_DOMAIN}:[0-9]+",
            rf"duplicate-key:{_KEY}:[0-9]+|unresolved-ref:{_KEY}:{_KEY}",
            r"(?:duplicate-flow|empty-flow|orphan-check|missing-special-condition):[0-9]+",
            r"(?:unmatched-check|literal-match):[0-9]+",
            rf"(?:invalid-variant|stale-check|wrong-method):{_KEY}:[0-9]+",
        )
    )
)
_IDENTITY = {
    "source": "source|payload",
    "version": r"unknown|[0-9]+(?:\.[0-9]+){2,3}",
    "build": "Local",
    "payload_sha256": "[a-f0-9]{64}",
}
_BUDGET = 300.0
_FLOW_BUDGET = 60.0


def _safe_issue(issue: str) -> str:
    if issue in _MESSAGES or issue in _STAGE_MESSAGES or _PLAN_ISSUES.fullmatch(issue):
        return issue
    return "invalid_issue"


def issue_text(issue: str) -> str:
    code = _safe_issue(issue)
    message = _MESSAGES.get(code.partition(":")[0]) or _STAGE_MESSAGES.get(code)
    return f"{message}（{code}）" if message else code


def _location(source: Source) -> str:
    return f"openspec/specs/{source.domain}/spec.md:{source.line}"


def _checks(condition: Condition) -> tuple[str, ...]:
    return tuple(condition.key if v == "default" else f"{condition.key}#{v}" for v in condition.variants)


@dataclass(frozen=True)
class _Coverage:
    total: int
    missing: list[str]

    @property
    def covered(self) -> int:
        return self.total - len({check.partition("#")[0] for check in self.missing})


def _coverage(plan: Plan, method: str) -> _Coverage:
    mapped = {check for flow in plan.all_flows if _METHODS[flow.special] == method for check in flow.checks}
    reviewed = [condition for condition in plan.catalog.conditions.values() if method in condition.methods]
    missing = [check for condition in reviewed for check in _checks(condition) if check not in mapped]
    return _Coverage(len(reviewed), missing)


class Report:
    def __init__(self, plan: Plan) -> None:
        self.plan: Plan = plan
        self.findings: list[Finding] = []
        self.issues: list[str] = []
        self.identity: dict[str, str] = {}
        self.timings: dict[str, float] = {}
        self.locations: dict[str, list[str]] = {}
        self._run_id: str = uuid4().hex
        self._coverage: dict[str, _Coverage] = {method: _coverage(plan, method) for method in _METHODS.values()}
        self._planned: set[tuple[str, str]] = {(flow.nodeid, check) for flow in plan.flows for check in flow.checks}

    def _identity(self) -> dict[str, str]:
        return {k: v for k, v in self.identity.items() if k in _IDENTITY and re.fullmatch(_IDENTITY[k], v)}

    def _issues(self) -> list[str]:
        diagnostics = (_safe_issue(issue) for issue in chain(self.plan.catalog.issues, self.plan.issues))
        codes = (code if code in _MESSAGES or code in _STAGE_MESSAGES else "invalid_issue" for code in self.issues)
        return list(dict.fromkeys(chain(diagnostics, codes)))

    def _valid(self, item: Finding) -> bool:
        return (item.nodeid, item.check) in self._planned and item.stage in _STAGES

    @property
    def success(self) -> bool:
        plan = self.plan
        if not plan.selected or not self._planned or self._issues():
            return False
        if self._identity().keys() != _IDENTITY.keys() or "total" not in self.timings:
            return False
        if any(flow.nodeid not in self.timings for flow in plan.flows):
            return False
        if any(not self._valid(item) or item.status != Status.PASS for item in self.findings):
            return False
        evidence = {(item.nodeid, item.check) for item in self.findings}
        checked = {check for _, check in evidence}
        return self._planned == evidence and all(
            check in checked for key in plan.selected for check in _checks(plan.catalog.conditions[key])
        )

    def _outcomes(self) -> dict[str, list[Status]]:
        # 缺少任一计划检查都要可见，另一个流程的通过不能填补它。
        pending = self._planned.copy()
        observed: dict[str, set[Status]] = {}
        for item in self.findings:
            if self._valid(item):
                pending.discard((item.nodeid, item.check))
                observed.setdefault(item.check, set()).add(item.status)
        for _, check in pending:
            observed.setdefault(check, set()).add(Status.NOT_RUN)
        for check in self._coverage[_METHODS[self.plan.special]].missing:
            if check.partition("#")[0] in self.plan.selected:
                observed[check] = {Status.UNCOVERED}
        return {check: [s for s in _LABELS if s in states] for check, states in observed.items()}

    def _results(self) -> tuple[dict[str, list[Status]], dict[str, int]]:
        plan = self.plan
        outcomes = self._outcomes()
        completed = passed = failed = 0
        for key in plan.selected:
            states: set[Status] = set()
            for check in _checks(plan.catalog.conditions[key]):
                states.update(outcomes.setdefault(check, [Status.NOT_RUN]))
            completed += states <= {Status.PASS, Status.FAIL}
            passed += states == {Status.PASS}
            failed += Status.FAIL in states
        return outcomes, {
            "selected": len(plan.selected),
            "completed": completed,
            "passed": passed,
            "failed": failed,
            "incomplete": len(plan.selected) - completed,
        }

    def _slow(self) -> list[str]:
        if self.plan.special:
            return []
        slow = [flow.nodeid for flow in self.plan.flows if self.timings.get(flow.nodeid, 0) > _FLOW_BUDGET]
        if self.timings.get("acceptance", 0) > _BUDGET:
            slow.append("acceptance")
        return slow

    def as_dict(self) -> dict[str, object]:
        plan = self.plan
        catalog = plan.catalog
        outcomes, counts = self._results()
        return {
            "run_id": self._run_id,
            "mode": "local",
            "revision": catalog.revision,
            "identity": self._identity(),
            "domain_count": catalog.domain_count,
            "requirement_count": catalog.requirement_count,
            "scenario_count": catalog.scenario_count,
            "unclassified": [_location(source) for source in catalog.unclassified],
            "conditions": {
                key: {
                    "source": _location(condition.source),
                    "requirement": condition.source.requirement,
                    "scenario": condition.source.scenario,
                    "digest": condition.digest,
                    "methods": sorted(condition.methods),
                    "variants": condition.variants,
                }
                for key, condition in catalog.conditions.items()
            },
            "coverage_scope": "reviewed",
            "coverage": {
                method: {"covered": scope.covered, "total": scope.total, "missing": scope.missing}
                for method, scope in self._coverage.items()
            },
            "method": _METHODS[plan.special],
            "selected": sorted(plan.selected),
            "flows": {flow.nodeid: sorted(flow.checks) for flow in plan.flows},
            "findings": [
                {
                    "nodeid": item.nodeid,
                    "check": item.check,
                    "stage": item.stage,
                    "status": item.status,
                    "seconds": item.seconds,
                }
                for item in self.findings
                if self._valid(item)
            ],
            "outcomes": outcomes,
            "counts": counts,
            "issues": self._issues(),
            "locations": self.locations,
            "timings": {
                key: self.timings[key]
                for key in chain(("total", *_SHARED_STAGES), (flow.nodeid for flow in plan.flows))
                if key in self.timings
            },
            "slow": self._slow(),
            "success": self.success,
        }

    def _conclusion(self) -> str:
        if self.success:
            return "验收通过"
        if any(item.status == Status.FAIL and self._valid(item) for item in self.findings):
            return "存在产品不符合"
        if not any(flow.nodeid in self.timings for flow in self.plan.flows) and not any(
            self._valid(item) and item.stage == "call" for item in self.findings
        ):
            return "未执行"
        return "验收未完成"

    def summary(self) -> str:
        outcomes, counts = self._results()
        lines = [
            f"本机验收：{self._conclusion()}。通过 {counts['passed']}/{counts['selected']} 个条件。",
            f"不符合 {counts['failed']}，未完成 {counts['incomplete']}。",
        ]
        for check, statuses in sorted(outcomes.items()):
            if statuses != [Status.PASS]:
                lines.append(f"{check}：{'、'.join(_LABELS[s] for s in statuses)}")
        lines.extend(f"问题：{issue_text(issue)}" for issue in self._issues())
        lines.extend(f"{stage}：" + " → ".join(stack) for stage, stack in self.locations.items() if stack)
        identity = self._identity()
        if source := identity.get("source"):
            label = "当前工作区源码" if source == "source" else "指定目录，跳过编译"
            lines.append(f"构建来源：{label}（{source}）")
        if version := identity.get("version"):
            lines.append(f"主程序版本：{version}")
        for key, label in (("build", "编译"), ("acceptance", "验收"), ("total", "总")):
            if key in self.timings:
                lines.append(f"{label}耗时 {self.timings[key]:.2f} 秒")
        return "\n".join(lines)

    def write(self, directory: Path) -> Path:
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / "report.json"
        temporary = directory / "report.json.tmp"
        payload = json.dumps(self.as_dict(), ensure_ascii=False, indent=2, allow_nan=False)
        _ = temporary.write_text(payload, encoding="utf-8")
        return temporary.replace(path)
