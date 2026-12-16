#!/usr/bin/env python3
"""nextest 独占 JUnit 报告辅助：生成 tool config、按门规则过滤失败用例.

三级门依据 P-12 只保留失败 / 错误用例明细：nextest 先写完整 JUnit 到原始路径，
filter_failures 只把含 failure / error 的 testcase 写入最终报告，原始文件随后删除。
独立验收入口不调用过滤，保留完整 JUnit。
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import xml.etree.ElementTree as ET  # nosec B405 - 仅构造本机报告 XML，不解析外部输入
from pathlib import Path

import defusedxml.ElementTree as safe_ET

ROOT = Path(__file__).resolve().parent.parent
_UNSAFE = re.compile(r"[^\w.-]")


class _Arguments(argparse.Namespace):
    destination: str = ""
    name: str = ""


def report_paths(destination: Path, name: str) -> tuple[Path, Path]:
    """返回（nextest 原始写入路径，最终报告路径）."""
    safe = _UNSAFE.sub("_", name)
    directory = destination.resolve() / "junit"
    return directory / f".{safe}.raw.xml", directory / f"{safe}.xml"


def write_tool_config(destination: Path, name: str, *, junit: Path | None = None) -> Path:
    """写只含 junit 段的 tool config，返回绝对路径；不改动仓库既有配置."""
    raw, _ = report_paths(destination, name)
    target = (junit or raw).resolve()
    target.parent.mkdir(parents=True, exist_ok=True)
    config_dir = destination.resolve() / "nextest-configs"
    config_dir.mkdir(parents=True, exist_ok=True)
    config = config_dir / f"{_UNSAFE.sub('_', name)}.toml"
    lines = (
        "[profile.default.junit]",
        f"path = {json.dumps(str(target))}",
        f"report-name = {json.dumps(name)}",
    )
    _ = config.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return config


def filter_failures(raw: Path, output: Path, *, report_name: str) -> dict[str, int]:
    """只保留失败 / 错误用例；原始完整报告由调用方删除."""
    try:
        root = safe_ET.parse(raw).getroot()
    except safe_ET.ParseError as error:
        message = f"JUnit XML 解析失败：{error}"
        raise ValueError(message) from error
    if root is None:
        message = "JUnit XML 没有根元素"
        raise ValueError(message)
    result = ET.Element("testsuites", {"name": report_name, "tests": "0", "failures": "0", "errors": "0"})
    total = 0
    total_failures = 0
    total_errors = 0
    for suite in root.findall("testsuite"):
        attributes = dict(suite.attrib)
        out_suite = ET.SubElement(result, "testsuite", attributes)
        suite_count = 0
        suite_failures = 0
        suite_errors = 0
        for case in suite.findall("testcase"):
            problems = [child for child in case if child.tag in {"failure", "error"}]
            if not problems:
                continue
            out_case = ET.SubElement(out_suite, "testcase", dict(case.attrib))
            for problem in problems:
                out_case.append(problem)
            suite_count += 1
            suite_failures += sum(1 for problem in problems if problem.tag == "failure")
            suite_errors += sum(1 for problem in problems if problem.tag == "error")
        out_suite.set("tests", str(suite_count))
        out_suite.set("failures", str(suite_failures))
        out_suite.set("errors", str(suite_errors))
        total += suite_count
        total_failures += suite_failures
        total_errors += suite_errors
    result.set("tests", str(total))
    result.set("failures", str(total_failures))
    result.set("errors", str(total_errors))
    output.parent.mkdir(parents=True, exist_ok=True)
    ET.ElementTree(result).write(output, encoding="utf-8", xml_declaration=True)
    return {"tests": total, "failures": total_failures, "errors": total_errors}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="为 nextest 生成独占 JUnit tool config")
    _ = parser.add_argument("--destination", required=True, help="本轮独占 .tmp/ 目录")
    _ = parser.add_argument("--name", required=True, help="阶段名，决定报告文件名")
    args = parser.parse_args(argv, namespace=_Arguments())
    destination = Path(args.destination).resolve()
    if not destination.is_relative_to((ROOT / ".tmp").resolve()):
        parser.error("报告目录必须位于仓库 .tmp/ 下")
    print(write_tool_config(destination, args.name))
    return 0


if __name__ == "__main__":
    sys.exit(main())
