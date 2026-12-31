"""static_check 界面规则检查：Slint 块解析、布局宽度绑定、配色、产品命名（自 static_check.py 原样搬移）.

说明：slint_modal_gating 留在入口 static_check.py。
"""

from __future__ import annotations

import hashlib
import re
from typing import TYPE_CHECKING

from scripts.static_check_impl.common import ROOT, is_str_obj_map, parse_json, product_sources, read_text

if TYPE_CHECKING:
    from collections.abc import Callable
    from pathlib import Path

# 清单来源函数定义在入口 static_check.py（AST 回归按入口命名空间覆盖 ROOT），
# 由入口在导入后注入本属性。
project_manifests: Callable[[], list[Path]]


def slint_blocks(ui: str) -> list[tuple[int, int, str]]:
    # 列表元素为 (open_pos, close_pos, 块头标识符)：块头是紧贴 { 前的最后一个标识符（如 Rectangle）。
    pairs: list[tuple[int, int, str]] = []
    stack: list[tuple[int, str]] = []
    for i, ch in enumerate(ui):
        if ch == "{":
            head = re.search(r"([A-Za-z_][\w-]*)\s*$", ui[max(0, i - 80) : i])
            stack.append((i, head.group(1) if head else ""))
        elif ch == "}":
            open_pos, head = stack.pop()
            pairs.append((open_pos, i, head))
    return pairs


def enclosing(pairs: list[tuple[int, int, str]], pos: int) -> tuple[int, int, str] | None:
    best: tuple[int, int, str] | None = None
    for open_pos, close_pos, head in pairs:
        if open_pos < pos < close_pos and (best is None or close_pos - open_pos < best[1] - best[0]):
            best = (open_pos, close_pos, head)
    return best


def modal_source(ui: str) -> str:
    # 保留源位置；字符串用非空占位符，不能让表达式两侧意外拼接成门禁。
    return re.sub(
        r'//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"',
        lambda m: re.sub(r"[^\n]", "#" if m.group().startswith('"') else " ", m.group()),
        ui,
        flags=re.DOTALL,
    )


def _modal_guard(expr: str, guards: set[str]) -> bool:
    # 只承认顶层合取中的独立必要条件。括号内的或、三元式不能绕过外层门禁。
    def guarded_terms(text: str) -> bool:
        if "||" in text or "?" in text:
            return False
        return any(
            term.strip() in guards or re.fullmatch(r"\s*root\.(?:effective-)?confirm-kind\s*==\s*0\s*", term)
            for term in text.split("&&")
        )

    while "(" in expr:
        expr, count = re.subn(r"\(([^()]*)\)", lambda m: "false" if guarded_terms(m[1]) else "#", expr)
        if not count:
            return False
    return guarded_terms(expr)


def modal_page_guards(background: str) -> dict[str, set[str]]:
    # 只沿只读布尔绑定和实际页面传参传播门禁。多处挂载时每处都必须成立。
    guards = {"false"}
    properties = re.finditer(r"(?<![\w-])(?:private|out)\s+property\s*<bool>\s*([\w-]+)\s*:\s*([^;]+);", background)
    for binding in properties:
        if _modal_guard(binding[2], guards):
            guards.add(f"root.{binding[1]}")
    pages: dict[str, set[str]] = {}
    for start, end, component in slint_blocks(background):
        if not component.endswith("Page"):
            continue
        inputs = {
            f"root.{binding[1]}"
            for binding in re.finditer(r"([\w-]+)\s*:\s*(root\.[\w-]+)\s*;", background[start:end])
            if binding[2] in guards
        }
        if component in pages:
            pages[component] &= inputs
        else:
            pages[component] = inputs
    return pages


def modal_violations(ui: str, source: str, offset: int, pages: dict[str, set[str]]) -> list[tuple[int, str]]:
    # 等长遮盖声明，换行和后续绑定的偏移量都保持不变。
    masked = re.sub(
        r"\bproperty\s*<[^>]*>\s*[\w-]+\s*:[^;]*;",
        lambda m: re.sub(r"[^\n]", " ", m.group()),
        source,
    )
    bad: list[tuple[int, str]] = []
    # 页面文件可含局部组件，实参仅对被挂载组件自身的只读输入有效。
    inputs: set[str] = set()
    guards = {"false"}
    pattern = r"\bcomponent\s+([\w-]+)|\bin\s+property\s*<bool>\s*([\w-]+)\s*;|(?<![\w-])enabled\s*:([^;]*);"
    for binding in re.finditer(pattern, masked):
        if binding[1]:
            inputs = pages.get(binding[1], set())
            guards = {"false"}
        elif binding[2]:
            name = f"root.{binding[2]}"
            if name in inputs:
                guards.add(name)
        elif not _modal_guard(binding[3], guards):
            line = ui.count("\n", 0, offset + binding.start()) + 1
            expr = ui[offset + binding.start(3) : offset + binding.end(3)]
            bad.append((line, "enabled: " + " ".join(expr.split())))
    return bad


LAYOUTS = {"HorizontalLayout", "VerticalLayout", "GridLayout"}


def ui_slint_files() -> list[Path]:
    # UI 源按主题/控件/页面拆分为 ui/ 下多个 .slint 文件；界面规则覆盖全部文件。
    files = sorted((ROOT / "ui").rglob("*.slint"))
    if not files:
        detail = "ui/ 下没有任何 .slint 文件"
        raise AssertionError(detail)
    return files


def slint_layout_width() -> str:
    # AGENTS.md 第 4 节：布局容器直接子项不得用 root/parent.width 绑定自身宽度（绑定环）。
    # 匹配位置在元素 E 自身块内，E 的父块（再上溯一层）是布局时才违规；绝对定位下的填充用法不受影响。
    bad: list[tuple[str, int, str]] = []
    for path in ui_slint_files():
        ui = read_text(path)
        pairs = slint_blocks(ui)
        for match in re.finditer(r"(?:preferred-|min-|max-)?width\s*:\s*(root|parent)\.width\b", ui):
            inner = enclosing(pairs, match.start())
            outer = enclosing(pairs, inner[0]) if inner else None
            if outer and outer[2] in LAYOUTS:
                bad.append((path.name, ui.count("\n", 0, match.start()) + 1, match.group(0).strip()))
    if bad:
        detail = f"布局直接子项的宽度绑定了 root/parent.width（文件, 行, 表达式）：{bad}"
        raise AssertionError(detail)
    return "布局容器内没有用 root/parent.width 绑定子项自身宽度。"


def slint_colors() -> str:
    # AGENTS.md 第 4 节：十六进制颜色只允许出现在 Design 全局内（浅深主题由 Design.dark 切换）。
    # Design 全局可定义在 ui/ 下任一 .slint 文件（如 theme.slint）；颜色检查逐文件执行。
    bad: list[tuple[str, int, str]] = []
    design_found = False
    for path in ui_slint_files():
        ui = read_text(path)
        pairs = slint_blocks(ui)
        match = re.search(r"global\s+Design\s*\{", ui)
        open_pos = close_pos = -1
        if match is not None:
            design_found = True
            design = [pair for pair in pairs if pair[0] == match.end() - 1]
            if not design:
                detail = f"{path.name}：Design 块花括号配对异常"
                raise AssertionError(detail)
            open_pos, close_pos, _ = design[0]
        for hex_match in re.finditer(r"#[0-9a-fA-F]{3,8}\b", ui):
            if open_pos < hex_match.start() < close_pos:
                continue
            bad.append((path.name, ui.count("\n", 0, hex_match.start()) + 1, hex_match.group(0)))
    if not design_found:
        detail = "ui/ 下找不到 Design 全局定义"
        raise AssertionError(detail)
    if bad:
        detail = f"Design 全局之外出现硬编码十六进制颜色（文件, 行, 颜色）：{bad}"
        raise AssertionError(detail)
    return "十六进制颜色只出现在 Design 全局内。"


def _check_brand_assets(ui: str) -> None:
    # P-23：清单只接受生成脚本和产品实际使用的这四个资产，不依赖 Pillow。
    source = "scripts/make-icon.py"
    paths = (
        source,
        "resources/app-icon.png",
        "resources/app.ico",
        "installer/wizard-small.bmp",
        "installer/wizard-side.bmp",
    )
    manifest_path = "resources/brand-assets.json"
    regenerate = f"请运行 python {source} 统一重新生成"
    try:
        manifest = parse_json(read_text(ROOT / manifest_path))
    except (OSError, ValueError) as exc:
        detail = f"无法读取品牌资源清单 {manifest_path}；{regenerate}"
        raise AssertionError(detail) from exc
    if not is_str_obj_map(manifest) or manifest.keys() != set(paths):
        detail = f"{manifest_path} 必须登记生成脚本和全部 PNG、ICO、BMP 资产；{regenerate}"
        raise AssertionError(detail)
    for rel in paths:
        try:
            data = (ROOT / rel).read_bytes()
        except OSError as exc:
            detail = f"无法读取品牌资源或其来源：{rel}；{regenerate}"
            raise AssertionError(detail) from exc
        if rel == source:
            data = data.replace(b"\r\n", b"\n")
        if hashlib.sha256(data).hexdigest() != manifest[rel]:
            detail = f"品牌资源或其来源与生成清单不一致：{rel}；{regenerate}"
            raise AssertionError(detail)

    window_icon = r'\bicon:\s*@image-url\("\.\./resources/app-icon\.png"\)'
    tray = read_text(ROOT / "apps/background/src/service/tray/icon.rs")
    tray_icon = (
        r"\bstatic\s+ICON_PNG:\s*IconPng\s*=\s*IconPng\(\*include_bytes!\("
        r'"\.\./\.\./\.\./\.\./\.\./resources/app-icon\.png"\)\)'
    )
    executable_brand = read_text(ROOT / "build_support/windows_brand.rs")
    if not (
        re.search(window_icon, ui)
        and re.search(tray_icon, tray)
        and 'let icon = repo.join("resources/app.ico");' in executable_brand
    ):
        detail = "主窗口、托盘和 Windows 程序图标必须引用统一生成的品牌资源"
        raise AssertionError(detail)


def _check_installer_brand(installer: str) -> None:
    for line in (
        "AppName=秒启工具箱",
        "OutputBaseFilename=秒启工具箱-安装版-x64-{#PackageSuffix}",
        r"SetupIconFile=..\resources\app.ico",
        "WizardImageFile=wizard-side.bmp",
        "WizardSmallImageFile=wizard-small.bmp",
    ):
        if line not in installer.splitlines():
            detail = f"安装器品牌设置缺失 {line}"
            raise AssertionError(detail)


def _check_installer_delivery(worker: str) -> None:
    host = ROOT / "installer/host"
    pin = parse_json(read_text(host / "inno-setup.json"))
    if not is_str_obj_map(pin):
        detail = "Inno Setup 固定版本清单必须是 JSON 对象"
        raise AssertionError(detail)
    version = pin.get("version")
    if not isinstance(version, str) or not re.fullmatch(r"6\.\d+\.\d+", version):
        detail = "Inno Setup 固定版本必须是 6.x.y"
        raise AssertionError(detail)
    tag = "is-" + version.replace(".", "_")
    release = f"https://github.com/jrsoftware/issrc/releases/download/{tag}/innosetup-{version}.exe"
    digest = re.compile(r"[0-9a-f]{64}").fullmatch
    commit = pin.get("source_commit")
    archive = pin.get("sha256")
    files = pin.get("files")
    components = {"ISCC.exe", "ISCmplr.dll", "ISPP.dll", "Setup.e32", "SetupLdr.e32", "license.txt"}
    if not (
        pin.get("url") == release
        and isinstance(commit, str)
        and re.fullmatch(r"[0-9a-f]{40}", commit)
        and isinstance(archive, str)
        and digest(archive)
        and is_str_obj_map(files)
        and components <= files.keys()
        and all(
            isinstance(sha, str) and digest(sha) and re.fullmatch(r"[A-Za-z0-9.]+", name) for name, sha in files.items()
        )
    ):
        detail = "Inno Setup 来源、固定版本或加载器/引擎摘要缺失"
        raise AssertionError(detail)
    package = read_text(ROOT / "scripts/package-windows.ps1")
    tools = read_text(ROOT / "scripts/windows-build-tools.ps1")
    ci = read_text(ROOT / "scripts/prepare-windows-build.ps1")
    native = read_text(host / "worker.cpp")
    resources = read_text(host / "host.rc")
    manifest = read_text(host / "host.manifest")
    if (
        "New-PinnedInnoCompiler" not in package
        or not re.search(r"Invoke-InstallerCompiler\s+-CompilerPath \$inno\.path\b", package)
        or not re.search(
            r"Invoke-InstallerHostBuild\b[^\n]+-Worker \$worker\b[^\n]+-OutputPath \$pendingSetup\b", package
        )
        or "Get-PinnedInnoArchive" not in ci
        or "choco install innosetup" in ci.lower()
        or "Assert-PinnedInnoFile $archive $pin.sha256" not in tools
        or "Assert-PinnedInnoFile (Join-Path $compilerDirectory $entry.Name) $entry.Value" not in tools
    ):
        detail = "打包必须校验固定 Inno 构件，并仅交付封入工作进程的外层 EXE"
        raise AssertionError(detail)
    if (
        re.search(r"(?im)^\s*\[Run\]\s*$", worker)
        or 'level="asInvoker"' not in manifest
        or 'ID_APP_ICON ICON "app.ico"' not in resources
        or r"(Join-Path $RepositoryRoot 'resources\app.ico') -Destination (Join-Path $build 'app.ico')" not in tools
        or 'ID_WORKER RCDATA "worker.exe"' not in resources
        or 'ID_LICENSE RCDATA "LICENSE-Inno-Setup.txt"' not in resources
        or not all(
            token in native
            for token in (
                "CreateDesktopW(",
                "startup.lpDesktop",
                "CREATE_SUSPENDED",
                "AssignProcessToJobObject(",
                "EnumDesktopWindows(",
                "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-",
            )
        )
        or re.search(r"\b(?:SwitchDesktop|SetWindowsHookEx[AW]?)\s*\(", native)
    ):
        detail = "安装向导必须自带品牌与许可，无法隔离时不能启动工作进程，也不得由工作进程托管运行选项"
        raise AssertionError(detail)


def _check_delivery_names() -> None:
    names: dict[str, tuple[str, ...]] = {
        "scripts/package-windows.ps1": ("秒启工具箱-安装版-x64-$suffix.exe",),
        ".github/workflows/check.yml": ("秒启工具箱-安装版-x64-${{ steps.package.outputs.suffix }}.exe",),
        "scripts/release_record.py": ('INSTALLER_PREFIX = "秒启工具箱-安装版-x64-"', "{INSTALLER_PREFIX}{suffix}.exe"),
        "scripts/publish-github.py": ("fresh_windows_output(",),
        "scripts/publish-cnb.py": ("fresh_windows_output(",),
    }
    for rel, required in names.items():
        source = read_text(ROOT / rel)
        for name in required:
            if name not in source:
                detail = f"{rel} 缺少安装包命名或原件核对要求：{name}"
                raise AssertionError(detail)
        if "秒启工具箱-便携版-" in source:
            detail = f"{rel} 只能交付安装版"
            raise AssertionError(detail)


def _check_legacy_product_names(ui_files: list[Path]) -> str:
    for path in [*ui_files, *sorted(product_sources(ROOT)), *project_manifests()]:  # noqa: F821  # 入口注入。
        if "MyTools" in read_text(path):
            detail = f"{path.relative_to(ROOT)} 残留旧产品名 MyTools"
            raise AssertionError(detail)
    return "窗口与安装包使用秒启工具箱，保留 JchTools 用户数据目录。"


def product_naming() -> str:
    # P-01 显示名与持久化标识分开校验，升级时继续读取原有用户数据。
    ui_files = ui_slint_files()
    ui = "\n".join(read_text(path) for path in ui_files)
    config = read_text(ROOT / "crates/file-core/src/config.rs")
    if not re.search(r'title:\s*"秒启工具箱"', ui):
        detail = "窗口标题必须是秒启工具箱"
        raise AssertionError(detail)
    if re.search(r"(?i)jchtools|本地工具箱", ui):
        detail = "Slint 界面仍含旧的产品名或副标题"
        raise AssertionError(detail)
    installer = read_text(ROOT / "installer/JchTools.iss")
    _check_brand_assets(ui)
    _check_installer_brand(installer)
    _check_installer_delivery(installer)
    _check_delivery_names()
    background = "JchTools.Background.exe"
    payload = read_text(ROOT / "scripts/windows-payload.ps1")
    if f"'{background}'" not in payload or f'"\\{background}"' not in installer:
        detail = f"共用载荷与安装器必须使用统一后台交付文件名 {background}"
        raise AssertionError(detail)
    if "jchtools_foundation::app_paths::state_dir()" not in config:
        detail = "文件功能必须使用应用共享用户目录定位"
        raise AssertionError(detail)
    locator = read_text(ROOT / "crates/foundation/src/app_paths.rs")
    if not re.search(r'ProjectDirs::from\(\s*""\s*,\s*""\s*,\s*"JchTools"\s*\)', locator):
        detail = '实际状态定位方的用户数据目录名必须是 "JchTools"'
        raise AssertionError(detail)
    return _check_legacy_product_names(ui_files)
