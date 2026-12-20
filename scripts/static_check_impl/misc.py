"""static_check 杂项检查：rc 优先级、范围交付、需求登记与管道命令同步（自 static_check.py 原样搬移）."""

from __future__ import annotations

import re
from pathlib import Path

from scripts.static_check_impl.common import ROOT, active_layout, mask_rust_comments, product_sources, read_text


def build_rc_prefers_windows_kits() -> str:
    # 防 PATH 劫持口径：build.rs 解析 rc.exe 必须优先 Windows SDK 目录；PATH 只能
    # 作为回退（且回退时构建日志应有告警）。
    text = read_text(ROOT / "build_support/windows_brand.rs")
    for script in ("build.rs", f"{active_layout(ROOT).background}/build.rs"):
        if "windows_brand::embed(" not in read_text(ROOT / script):
            detail = f"{script} 未接入共享 Windows 图标与版本资源"
            raise AssertionError(detail)
    kits = text.find("Windows Kits")
    from_path = text.find('var_os("PATH")')
    if kits == -1 or (from_path != -1 and kits >= from_path):
        detail = "共享构建模块中 rc.exe 的 Windows SDK 查找必须先于 PATH 查找（或不搜 PATH）"
        raise AssertionError(detail)
    return "rc.exe 优先从 Windows SDK 解析，PATH 仅作回退。"


def scope_and_delivery() -> str:
    required = [
        "README.md",
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
        "openspec/config.yaml",
        "scripts/package-windows.ps1",
        "scripts/fetch-7zip.ps1",
        ".github/workflows/check.yml",
    ]
    if not all((ROOT / p).is_file() for p in required):
        raise AssertionError
    for path in sorted(product_sources(ROOT)):
        text = read_text(path)
        if "todo!(" in text or "unimplemented!(" in text:
            raise AssertionError(str(path))
    for workflow in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
        source = "\n".join(line for line in read_text(workflow).splitlines() if not line.lstrip().startswith("#"))
        if re.search(r"\bscripts[/\\](?:ut|static_check)\.py\b|\bcargo\s+test\b", source):
            detail = f"{workflow.relative_to(ROOT)} 不得将 UT 或静态检查接入交付流水线"
            raise AssertionError(detail)
    return "产品源码没有 todo!/unimplemented!；交付流水线未调用 UT 或静态入口。"


_REQUIREMENT_DOCS = [
    "openspec/specs/application-contract/spec.md",
    "openspec/specs/recursive-extraction/spec.md",
    "openspec/specs/directory-organization/spec.md",
    "openspec/specs/markdown-organization/spec.md",
    "openspec/specs/git-file-publishing/spec.md",
    "openspec/specs/cross-clipboard/spec.md",
    "openspec/specs/markdown-conversion/spec.md",
    "openspec/specs/screenshot-ocr/spec.md",
    "openspec/specs/shared-inference/spec.md",
    "openspec/specs/codeagent-token-maintenance/spec.md",
    "openspec/specs/codeagent-model-sharing/spec.md",
    "openspec/specs/scheduled-tasks/spec.md",
    "openspec/specs/meeting-booking/spec.md",
    "openspec/specs/system-pressure-logging/spec.md",
    "openspec/specs/welink-forwarding/spec.md",
    "openspec/specs/red-zone-clipboard/spec.md",
    "openspec/specs/proxy-management/spec.md",
]


_MIN_REQUIREMENT_DOC_LINES = 10


def requirements_registry() -> str:
    """已批准原生规格的登记执法：在场、非空壳且无未登记项.

    新能力须同步 AGENTS.md 的权威分工与本清单；待批准变更不属于基线。
    原生语法及场景有效性由 omp openspec validate --specs --strict 验证。
    """
    for path in _REQUIREMENT_DOCS:
        if not (ROOT / path).is_file():
            detail = f"权威需求文档缺失：{path}"
            raise AssertionError(detail)
        lines = [line for line in read_text(ROOT / path).splitlines() if line.strip()]
        if len(lines) < _MIN_REQUIREMENT_DOC_LINES:
            detail = f"需求文档内容异常单薄（有效行 <{_MIN_REQUIREMENT_DOC_LINES}）：{path}"
            raise AssertionError(detail)
    directory = ROOT / "openspec" / "specs"
    expected = {str(Path(path).relative_to("openspec/specs").as_posix()) for path in _REQUIREMENT_DOCS}
    names = {path.relative_to(directory).as_posix() for path in directory.glob("**/*.md")}
    extra = sorted(names - expected)
    if extra:
        detail = f"openspec/specs/ 存在未登记的需求文档（先更新 AGENTS.md 权威分工与本检查清单）：{extra}"
        raise AssertionError(detail)
    return f"已批准原生规格 {len(expected)} 份在场，无未登记文档：{sorted(expected)}"


def snap_pipe_command_sync() -> str:
    """前台控制管道的命令字面量须有后台处理分支；推理代理是独立协议."""
    layout = active_layout(ROOT)
    front = [ROOT / layout.desktop, *sorted(ROOT.glob("crates/gui/src/**/*.rs"))]
    service = ROOT / layout.background / "src/service"
    server = [service.with_suffix(".rs"), *sorted(service.rglob("*.rs"))]
    sent = {
        cmd
        for path in front
        for cmd in re.findall(r'"command"\s*:\s*"([a-z][a-z0-9_-]*)"', mask_rust_comments(read_text(path)))
    }
    if not sent:
        detail = "前台源码未发现任何控制管道命令字面量（检查本身失效）"
        raise AssertionError(detail)
    arms = re.compile(r'((?:"[a-z][a-z0-9_-]*"\s*\|\s*)*"[a-z][a-z0-9_-]*")\s*=>')
    handled = {
        cmd
        for path in server
        if "tests" not in path.parts and not path.stem.startswith("tests")
        for arm in arms.findall(mask_rust_comments(read_text(path)))
        for cmd in re.findall(r'"([^"]+)"', arm)
    }
    if unhandled := sorted(sent - handled):
        detail = f"前台控制管道命令在后台分发表无处理：{unhandled}"
        raise AssertionError(detail)
    return f"前台发出的 {len(sent)} 个控制管道命令在后台均有处理：{sorted(sent)}"
