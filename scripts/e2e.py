"""只读列出验收范围，显式授权后才导入执行依赖和选定流程."""

from __future__ import annotations

import argparse
import ast
import io
import json
import sys
from dataclasses import replace
from pathlib import Path
from tempfile import mkdtemp
from time import perf_counter
from typing import TYPE_CHECKING

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    sys.dont_write_bytecode = True

from e2e.model import Catalog, Finding, Flow, Status
from e2e.reporting import Report, issue_text
from e2e.requirements import build_plan, load_catalog

if TYPE_CHECKING:
    from collections.abc import Iterator

    from e2e.model import Plan

ROOT = Path(__file__).resolve().parents[1]


class Arguments(argparse.Namespace):
    domain: str | None = None
    condition: str | None = None
    special: bool = False
    run: bool = False
    payload: Path | None = None
    json: bool = False


def parse_arguments() -> Arguments:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    scope = parser.add_mutually_exclusive_group()
    _ = scope.add_argument("--domain", metavar="ID", help="只选此功能域")
    _ = scope.add_argument("--condition", metavar="KEY", help="反查此条件所需的完整流程")
    _ = parser.add_argument(
        "--special", action="store_true", help="选择专项；运行时须用 --condition 明确指定获准的操作"
    )
    _ = parser.add_argument("--json", action="store_true", help="输出机器可读的计划或报告")
    _ = parser.add_argument("--run", action="store_true", help="默认编译当前工作区主程序并在本机验收；省略时只列计划")
    _ = parser.add_argument("--payload", type=Path, metavar="DIR", help="使用指定目录中的 JchTools.exe，跳过编译")
    args = parser.parse_args(namespace=Arguments())
    if not args.run and args.payload is not None:
        parser.error("--payload 仅用于 --run。")
    if args.run and args.special and not args.condition:
        parser.error("专项会操作真实服务或写入数据。须另获授权，并用 --condition 指定一个专项流程。")
    if args.domain == "" or args.condition == "":
        parser.error("筛选范围不能为空。")
    return args


def _literal(node: ast.expr | None) -> str:
    match node:
        case ast.Constant(value=str() as value):
            return value
        case _:
            message = "验收键和指纹必须为字符串字面量。"
            raise ValueError(message)


def _flow(nodeid: str, function: ast.FunctionDef) -> Flow:
    match function.decorator_list:
        case [ast.Call(func=target, args=[ast.Dict() as mapping], keywords=options)] if (
            ast.unparse(target) == "pytest.mark.acceptance"
        ):
            checks = {_literal(key): _literal(value) for key, value in zip(mapping.keys, mapping.values, strict=True)}
            if len(checks) == len(mapping.keys):
                match options:
                    case []:
                        return Flow(nodeid, checks)
                    case [ast.keyword(arg="special", value=ast.Constant(value=bool() as special))]:
                        return Flow(nodeid, checks, special=special)
                    case _:
                        pass
        case _:
            pass
    message = "每个流程须以唯一的字面量验收标记声明完整范围。"
    raise ValueError(message)


def _checks(node: ast.AST) -> Iterator[tuple[str, ast.expr]]:
    match node:
        case ast.FunctionDef() | ast.AsyncFunctionDef() | ast.ClassDef() | ast.Lambda():
            return
        case ast.Call(func=ast.Attribute(value=ast.Name(id="evidence"), attr="check")):
            yield _check_arguments(node)
        case _:
            pass
    for child in ast.iter_child_nodes(node):
        yield from _checks(child)


def _check_arguments(call: ast.Call) -> tuple[str, ast.expr]:
    match call.args, call.keywords:
        case [key], [ast.keyword(arg="matched", value=matched)]:
            return _literal(key), matched
        case [], [ast.keyword(arg="check", value=key), ast.keyword(arg="matched", value=matched)] | [
            ast.keyword(arg="matched", value=matched),
            ast.keyword(arg="check", value=key),
        ]:
            return _literal(key), matched
        case _:
            message = "检查须指定字面量验收键和匹配结果。"
            raise ValueError(message)


def _flow_issue(function: ast.FunctionDef, flow: Flow) -> str | None:
    fixtures = (*function.args.args, *function.args.kwonlyargs)
    checked: set[str] = set()
    for statement in function.body:
        for key, matched in _checks(statement):
            # 固定字面量不能证明本轮观察与预期相符；不求值或改写场景表达式。
            if isinstance(matched, (ast.Constant, ast.List, ast.Tuple, ast.Set, ast.Dict)):
                return "literal-match"
            checked.add(key)
    if not checked or checked != flow.checks.keys() or not any(arg.arg == "evidence" for arg in fixtures):
        return "unmatched-check"
    return None


def _read_flows(path: Path, issues: list[str]) -> list[Flow]:
    relative = path.relative_to(ROOT).as_posix()
    if path.resolve() != path or not all(part.isidentifier() for part in Path(relative).with_suffix("").parts):
        message = "验收模块路径须由标识符组成。"
        raise ValueError(message)
    flows: list[Flow] = []
    for node in ast.parse(path.read_bytes()).body:
        if isinstance(node, ast.FunctionDef) and node.name.startswith("test_"):
            flow = _flow(f"{relative}::{node.name}", node)
            if issue := _flow_issue(node, flow):
                issues.append(issue)
            else:
                flows.append(flow)
        elif (isinstance(node, ast.AsyncFunctionDef) and node.name.startswith("test_")) or (
            isinstance(node, ast.ClassDef) and node.name.startswith("Test")
        ):
            message = "验收流程只支持模块级同步函数。"
            raise ValueError(message)
    return flows


def plan_for(args: Arguments) -> Plan:
    try:
        catalog = load_catalog(ROOT)
    except OSError:
        catalog = Catalog({}, (), ("missing-specs",), "")
    except ValueError:
        catalog = Catalog({}, (), ("invalid-specs",), "")
    flows: list[Flow] = []
    issues: list[str] = []
    if not catalog.issues:
        for path in sorted((ROOT / "e2e" / "scenarios").rglob("test_*.py")):
            try:
                flows.extend(_read_flows(path, issues))
            except (OSError, SyntaxError, ValueError):
                issues.append("invalid_declaration")
    plan = build_plan(catalog, tuple(flows), domain=args.domain, key=args.condition, special=args.special)
    return replace(plan, issues=(*plan.issues, *issues)) if issues else plan


def show_plan(plan: Plan) -> None:
    scope = "专项" if plan.special else "常规"
    print(f"只读计划：{scope}，{len(plan.selected)} 个条件，{len(plan.flows)} 个流程。")
    for flow in plan.flows:
        print(flow.nodeid, *flow.checks)
    for issue in dict.fromkeys((*plan.catalog.issues, *plan.issues)):
        print("问题：", issue_text(issue))


def report_directory() -> Path:
    parent = ROOT / ".tmp"
    parent.mkdir(exist_ok=True)
    if parent.resolve() != parent:
        message = "运行报告目录不能重定向到其他位置。"
        raise OSError(message)
    return Path(mkdtemp(prefix="e2e-", dir=parent))


def save(report: Report, directory: Path, started: float) -> None:
    report.timings["total"] = perf_counter() - started
    print(report.write(directory), file=sys.stderr)


if __name__ == "__main__":
    for stream in (sys.stdout, sys.stderr):
        if isinstance(stream, io.TextIOWrapper):
            stream.reconfigure(encoding="utf-8", errors="replace")
    arguments = parse_arguments()
    selected = plan_for(arguments)
    result = Report(selected)
    if arguments.run and selected.special and len(selected.flows) != 1:
        result.issues.append("special_selection")
    runnable = bool(selected.flows) and not selected.catalog.issues and not selected.issues and not result.issues
    if arguments.run:
        start = perf_counter()
        try:
            destination = report_directory()
        except OSError:
            result.issues.append("report_directory_failed")
        else:
            if runnable:
                print(
                    "本机验收使用已有配置，工具箱可能照常启动后台、刷新凭据、执行已有任务和检查更新。",
                    "结束时只关闭本轮打开的主窗口，后台按原有规则运行。",
                    sep="",
                    file=sys.stderr,
                    flush=True,
                )
                try:
                    from e2e.runner import execute
                except (ImportError, OSError):
                    result.issues.append("dependency_missing")
                    result.findings.extend(
                        Finding(flow.nodeid, check, Status.BLOCKED, "preflight")
                        for flow in selected.flows
                        for check in flow.checks
                    )
                else:
                    execute(ROOT, selected, result, arguments.payload)
            try:
                save(result, destination, start)
            except (OSError, ValueError, TypeError):
                result.issues.append("report_write_failed")
        if not arguments.json:
            print(result.summary())
        success = result.success
    else:
        if not arguments.json:
            show_plan(selected)
        success = runnable
    if arguments.json:
        print(json.dumps(result.as_dict(), ensure_ascii=False))
    sys.exit(0 if success else 1)
