"""static_check 杂项检查：rc 优先级、范围交付、需求登记与管道命令同步（自 static_check.py 原样搬移）."""

from __future__ import annotations

import re
from pathlib import Path

from scripts.static_check_impl.common import ROOT, mask_rust_comments, product_sources, read_text
from scripts.ut_impl.workspace import BACKGROUND, DESKTOP_MAIN


def build_rc_prefers_windows_kits() -> str:
    # 防 PATH 劫持口径：build.rs 解析 rc.exe 必须优先 Windows SDK 目录；PATH 只能
    # 作为回退（且回退时构建日志应有告警）。
    text = read_text(ROOT / "build_support/windows_brand.rs")
    for script in (Path("build.rs"), BACKGROUND / "build.rs"):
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
        "scripts/prepare-dev.ps1",
        "scripts/windows-payload.ps1",
        "scripts/fetch-7zip.ps1",
        "installer/JchTools.iss",
        "resources/markdown-assets.json",
        "resources/snap-ocr-assets.json",
        ".github/workflows/check.yml",
        "scripts/publish-github.py",
        "scripts/publish-cnb.py",
        "scripts/release_local.py",
        "scripts/release_github.py",
        "scripts/release_record.py",
        "scripts/release_evidence.py",
    ]
    if missing := [path for path in required if not (ROOT / path).is_file()]:
        detail = f"交付输入、入口或工作流缺失：{missing}"
        raise AssertionError(detail)
    if (ROOT / ".github/workflows/release.yml").exists():
        detail = "GitHub 正式发布仅允许本机直传，不保留旧的正式发布工作流"
        raise AssertionError(detail)
    for path in sorted(product_sources(ROOT)):
        text = read_text(path)
        if "todo!(" in text or "unimplemented!(" in text:
            raise AssertionError(str(path))
    for workflow in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
        source = "\n".join(line for line in read_text(workflow).splitlines() if not line.lstrip().startswith("#"))
        if re.search(
            r"\bscripts[/\\](?:ut|static_check)\.py\b|\bcargo\s+test\b|\be2e\.py\b|\bscripts\.e2e\b|\bpy\.?test\b",
            source,
            re.IGNORECASE,
        ):
            detail = f"{workflow.relative_to(ROOT)} 不得将 UT、E2E、pytest 或静态检查接入交付流水线"
            raise AssertionError(detail)
    return "产品源码没有 todo!/unimplemented!；交付流水线未调用 UT、E2E、pytest 或静态入口。"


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
    "openspec/specs/file-server/spec.md",
    "openspec/specs/visual-file-transfer/spec.md",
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


def _pipe_handlers(source: str) -> set[str]:
    # 只取管道处理函数中产生 outcome 的 match，排除诊断标签和分支内部的其他 match。
    source = mask_rust_comments(source)
    function = re.search(r"\bfn\s+pipe_with_autostart\s*\([^{}]*\)\s*->\s*Value\s*\{", source)
    if not function:
        raise AssertionError("找不到后台管道处理函数 pipe_with_autostart")
    command = r'"[a-z][a-z0-9_-]*"'
    token = re.compile(
        rf"(?P<arm>{command}(?:\s*\|\s*{command})*)\s*=>|"
        r'r(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"|'
        r"(?P<dispatch>\blet\s+outcome\s*=\s*match\s+action\s*\{)|[{}()\[\]]",
        re.DOTALL,
    )
    depth = 1
    dispatch = False
    handled: set[str] = set()
    for part in token.finditer(source, function.end()):
        if part.lastgroup == "dispatch" and depth == 1:
            dispatch = True
        if part.lastgroup == "dispatch" or part.group() in ("{", "(", "["):
            depth += 1
        elif part.group() in ("}", ")", "]"):
            depth -= 1
            if dispatch and depth == 1:
                return handled
            if not depth:
                break
        elif dispatch and depth == 2 and part.lastgroup == "arm":
            handled.update(re.findall(r'"([^"]+)"', part.group("arm")))
    raise AssertionError("找不到完整的后台管道命令分发表 let outcome = match action")


def snap_pipe_command_sync() -> str:
    """前台控制管道的命令字面量须有后台处理分支；推理代理是独立协议."""
    front = [ROOT / DESKTOP_MAIN, *sorted(ROOT.glob("crates/gui/src/**/*.rs"))]
    service = ROOT / BACKGROUND / "src/service"
    sent = {
        cmd
        for path in front
        for cmd in re.findall(r'"command"\s*:\s*"([a-z][a-z0-9_-]*)"', mask_rust_comments(read_text(path)))
    }
    if not sent:
        detail = "前台源码未发现任何控制管道命令字面量（检查本身失效）"
        raise AssertionError(detail)
    handled = _pipe_handlers(read_text(service / "host_control.rs"))
    if unhandled := sorted(sent - handled):
        detail = f"前台控制管道命令在后台分发表无处理：{unhandled}"
        raise AssertionError(detail)
    return f"前台发出的 {len(sent)} 个控制管道命令在后台均有处理：{sorted(sent)}"
