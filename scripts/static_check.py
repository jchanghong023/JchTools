#!/usr/bin/env python3
"""Lightweight source-structure checks, NOT rustc, cargo check, or application tests.

Uses Python stdlib; Pygments, if present, adds Rust lexical delimiter checking.
All writes are confined to .tmp/static-check.json under this source tree.

实现拆分：检查实现位于 scripts/static_check_impl/ 包（common/structure/ui_rules/misc）；
本模块保留模块级流程与检查注册表；manifests/product_naming 依赖入口函数，
由导入后的注入赋值衔接。
"""

from __future__ import annotations

import contextlib
import io
import json
import re
import shutil
import sys
from pathlib import Path

try:
    import pygments.lexers
    from pygments import lex
    from pygments.lexer import Lexer
    from pygments.token import Comment, Literal
except ImportError:
    lex = None
    Lexer = None
    Comment = None
    Literal = None
    pygments = None

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
    if not (Path(__file__).resolve().parent / "static_check_impl" / "__init__.py").is_file():
        # 本文件被单独复制到合成 scripts/ 目录运行（可信基回归）时，向上定位最近的实现包。
        for _parent in Path(__file__).resolve().parents:
            if (_parent / "scripts" / "static_check_impl" / "__init__.py").is_file():
                sys.path.insert(0, str(_parent))
                break

from scripts.static_check_impl import common, misc, structure, ui_rules
from scripts.static_check_impl.common import (
    OPTIONAL_CRATES,
    PRODUCTION_CRATES,
    SkippedError,
    check,
    checks,
    mask_rust_comments,
    module_attr,
    read_text,
)
from scripts.static_check_impl.misc import (
    build_rc_prefers_windows_kits,
    requirements_registry,
    scope_and_delivery,
    snap_pipe_command_sync,
)
from scripts.static_check_impl.structure import (
    check_delimiters,
    config_schema,
    manifests,
    ps1_utf8_bom,
    shell_syntax,
    sql_syntax,
    ui_callbacks,
)
from scripts.static_check_impl.ui_rules import product_naming, slint_colors, slint_layout_width

ROOT = Path(__file__).resolve().parent.parent
# 检查明细含中文；Windows CI 默认 cp1252，会把 print/写文件变成 UnicodeEncodeError。
# 明确按 UTF-8 输出（stdout 不可重配时退化为替换字符，不让编码问题变成检查失败）。
with contextlib.suppress(AttributeError):
    stream = sys.stdout
    if isinstance(stream, io.TextIOWrapper):
        stream.reconfigure(encoding="utf-8", errors="replace")


def project_manifests() -> list[Path]:
    """仅扫描本项目，不扫描 vendor 或 Cargo 输出；已登记 package 缺失即失败."""
    required = {
        ROOT / "Cargo.toml",
        *(ROOT / "crates" / name / "Cargo.toml" for name in PRODUCTION_CRATES),
        *(ROOT / "optional" / name / "Cargo.toml" for name in OPTIONAL_CRATES),
    }
    missing = sorted(path.relative_to(ROOT).as_posix() for path in required if not path.is_file())
    if missing:
        detail = f"本项目 Cargo 清单缺失：{missing}"
        raise AssertionError(detail)
    required_sources = {
        *(ROOT / "crates" / name / "src/lib.rs" for name in PRODUCTION_CRATES),
        *(ROOT / "optional" / name / "src/lib.rs" for name in OPTIONAL_CRATES),
        ROOT / "build.rs",
        ROOT / "crates/file-core/build.rs",
        ROOT / "crates/assets/build.rs",
        ROOT / "crates/ui/build.rs",
        ROOT / "optional/snap-ocr-worker/build.rs",
    }
    missing_sources = sorted(path.relative_to(ROOT).as_posix() for path in required_sources if not path.is_file())
    if missing_sources:
        detail = f"本项目库入口或真实 build producer 缺失：{missing_sources}"
        raise AssertionError(detail)
    return sorted(required | set(ROOT.glob("crates/*/Cargo.toml")) | set(ROOT.glob("optional/*/Cargo.toml")))


def rust_sources() -> list[Path]:
    """工作区手写 Rust 源码与构建脚本."""
    paths: set[Path] = set()
    for manifest in project_manifests():
        package_root = manifest.parent
        if not (package_root / "src").is_dir():
            detail = f"本项目源码目录缺失：{package_root.relative_to(ROOT) / 'src'}"
            raise AssertionError(detail)
        build_script = package_root / "build.rs"
        if build_script.is_file():
            paths.add(build_script)
        for directory in ("src", "tests", "examples", "benches"):
            paths.update((package_root / directory).glob("**/*.rs"))
    return sorted(paths)


def _script_network_violations(unsafe_tls: re.Pattern[str]) -> list[str]:
    violations: list[str] = []
    script_clients = re.compile(
        r"""\b(?:Invoke-WebRequest|Invoke-RestMethod|Net\.WebClient|Net\.Http\.HttpClient|urlopen)\b
        |^\s*(?:from|import)\s+(?:requests|httpx|aiohttp|urllib\.request|http\.client)\b
        |['"]curl(?:\.exe)?['"]""",
        re.IGNORECASE | re.VERBOSE | re.MULTILINE,
    )
    for path in (ROOT / "scripts").rglob("*"):
        if path.suffix not in {".ps1", ".py"} or path == Path(__file__).resolve():
            continue
        source = read_text(path)
        name = path.relative_to(ROOT).as_posix()
        if unsafe_tls.search(source):
            violations.append(f"{name} 存在关闭证书检查的配置")
        if name not in {"scripts/windows_network.py", "scripts/windows-download.ps1"} and script_clients.search(source):
            violations.append(f"{name} 存在独立下载入口，请使用共享网络脚本并核对目标")
    return violations


def network_policy() -> str:
    """P-03、P-09：核对已审查的客户端构造位置，拦截常见不安全配置."""
    shared = "crates/foundation/src/download_http.rs"
    downloads = {
        "crates/assets/src/app_update/transfer/network.rs",
        "crates/assets/src/snap_ocr_assets/download.rs",
        "crates/assets/src/snap_ocr_assets/metadata.rs",
        "crates/jchocr/src/jchocr/download.rs",
    }
    internal = {
        "crates/meeting-booking/src/windows.rs",
        "crates/codeagent/src/sharing/settings.rs",  # UDP bind 检查本地接口是否可用
        "crates/codeagent/src/sharing/transport.rs",
        "crates/codeagent/src/sharing/transport/certificates.rs",
        "crates/codeagent/src/sharing/http.rs",
        "crates/codeagent/src/sharing/service.rs",
        "crates/codeagent/src/sharing/wire.rs",
        "crates/codeagent/src/sharing/wire/websocket.rs",
    }
    clients = re.compile(
        r"""\b(?:reqwest|isahc|attohttpc|hyper|ureq|rustls|native_tls|tungstenite)\s*::
        |\b(?:TcpStream|UdpSocket|TcpListener|WinHttpOpen|InternetOpenW|URLDownloadToFileW)\b""",
        re.VERBOSE,
    )
    unsafe_tls = re.compile(
        r"""(?:disable_verification|danger_accept_invalid_(?:certs|hostnames))\s*\(\s*true
        |ServerCertVerified\s*::\s*assertion|WINHTTP_OPTION_SECURITY_FLAGS
        |(?<!var_os\(")GIT_SSL_NO_VERIFY|sslVerify\s*=\s*false|--(?:insecure|ssl-no-revoke)\b
        |SkipCertificateCheck|DangerousAcceptAnyServerCertificateValidator
        |verify\s*=\s*False|_create_unverified_context|CERT_NONE\b|NODE_TLS_REJECT_UNAUTHORIZED\s*=\s*['"]?0""",
        re.IGNORECASE | re.VERBOSE,
    )
    violations: list[str] = []
    for path in rust_sources():
        name = path.relative_to(ROOT).as_posix()
        if "tests" in path.relative_to(ROOT).parts or path.stem.startswith("tests"):
            continue
        source = mask_rust_comments(read_text(path))
        if unsafe_tls.search(source):
            violations.append(f"{name} 存在关闭证书检查的代码")
        if name in downloads and "Download::new(" not in source:
            violations.append(f"{name} 未使用统一下载客户端")
        if name == shared and not all(
            token in source for token in ("RootCerts::PlatformVerifier", ".proxy(proxy)", ".max_redirects(0)")
        ):
            violations.append(f"{name} 缺少系统信任链、显式代理或逐跳选路")
        if name not in internal | downloads | {
            shared,
            "crates/assets/src/app_update/transfer.rs",
            "crates/assets/src/download_tls.rs",
        } and clients.search(source):
            violations.append(f"{name} 新增网络入口，需核对 P-03 与 P-09")
        if name != shared and re.search(
            r"\bAgent::(?:new|with_parts)|\bureq::(?:Proxy::new|get|post|put|run)\s*\(", source
        ):
            violations.append(f"{name} 绕过统一下载客户端")
    violations.extend(_script_network_violations(unsafe_tls))
    if violations:
        raise AssertionError(violations)
    return "已检查 Rust 联网入口、下载代理与证书策略及脚本中的常见校验绕过写法。"


# rust_lexical 使用 pygments；RustLexer 无类型标注，经 getattr 别名取回并运行期校验。
def rust_lexical() -> str:
    lex_fn = lex
    lexer_base = Lexer
    comment_token = Comment
    literal_token = Literal
    package = pygments
    if lex_fn is None or lexer_base is None or comment_token is None or literal_token is None or package is None:
        message = "Pygments unavailable; Rust lexical delimiter check was not run."
        raise SkippedError(message) from None
    lexer_factory: object = module_attr(package.lexers, "RustLexer")
    if not callable(lexer_factory):
        detail = "pygments 的 RustLexer 不可调用"
        raise TypeError(detail)
    count = 0
    for path in rust_sources():
        stack: list[str] = []
        lexer: object = lexer_factory()
        if not isinstance(lexer, lexer_base):
            detail = "pygments 的 RustLexer 实例类型异常"
            raise TypeError(detail)
        for token, text in lex_fn(read_text(path), lexer):
            # RustLexer 把宏重复分组的 `$(` 归为预处理指令，闭括号却归为标点。
            if (token in comment_token and token not in comment_token.Preproc) or token in literal_token.String:
                continue
            check_delimiters(path, text, stack)
        if stack:
            raise AssertionError((str(path.relative_to(ROOT)), stack))
        count += 1
    return (
        f"{count} Rust files have balanced lexical delimiters; "
        "this does NOT validate Rust types, APIs, macros or borrow checking."
    )


def slint_modal_gating() -> str:
    # AGENTS.md 第 4 节与仓库既有先例（app.slint 内「键盘可穿透确认框」修复注释）：
    # 确认模态（confirm-kind != 0）的 scrim 只挡鼠标，Tab 焦点仍可到达被遮挡控件；
    # AppWindow 内（确认层之前）所有可交互控件的 enabled 绑定都必须门禁 confirm-kind。
    # 页面拆分后，ui/pages/ 下的页面组件同样受此约束：其 enabled 绑定（属性声明除外）
    # 必须引用转发进来的 confirm-kind 属性；控件库文件不重复接线，规则不扫描。
    bad: list[tuple[str, int, str]] = []
    app = read_text(ROOT / "ui" / "app.slint")
    start = app.index("export component AppWindow inherits Window")
    overlay = app.index("if root.confirm-kind != 0:", start)
    background = app[start:overlay]
    # enabled 绑定到分号才结束；换行不能截断后续的确认门禁。
    for enabled_match in re.finditer(r"(?<![\w-])enabled\s*:([^;]*);", background):
        expr = enabled_match.group(1)
        # 常量 false 不可能交互；含其他运算的表达式仍须显式确认门禁。
        if expr.strip() != "false" and "confirm-kind" not in expr:
            line_number = app.count("\n", 0, start + enabled_match.start()) + 1
            bad.append(("app.slint", line_number, "enabled: " + " ".join(expr.split())))
    pages_dir = ROOT / "ui" / "pages"
    for path in sorted(pages_dir.glob("*.slint")) if pages_dir.is_dir() else []:
        ui = read_text(path)
        # 属性声明（含默认值）不是交互接线，剔除后再找 enabled 绑定。
        masked = re.sub(r"(?:private\s+|in-out\s+|in\s+|out\s+)?property\s*<[^>]*>\s*[\w-]+\s*:[^;]*;", "", ui)
        for enabled_match in re.finditer(r"(?<![\w-])enabled\s*:([^;]*);", masked):
            expr = enabled_match.group(1)
            if expr.strip() != "false" and "confirm-kind" not in expr:
                line_number = ui.count("\n", 0, enabled_match.start()) + 1
                bad.append((path.name, line_number, "enabled: " + " ".join(expr.split())))
    if bad:
        detail = f"AppWindow/页面组件内存在未按 confirm-kind 门禁的 enabled 绑定（文件, 行, 表达式）：{bad}"
        raise AssertionError(detail)
    return "AppWindow 内（确认层之前）所有可交互控件的 enabled 绑定都门禁 confirm-kind。"


# 实现包检查与入口共用同一 ROOT 和入口定义的清单函数：单文件复制运行
# （可信基回归把本文件复制到合成 scripts/ 目录）与真实入口采用完全相同的判据。
# 依赖注入用 setattr：实现包把这些名字当作模块级可变绑定使用，
# 显式赋值形式会被类型检查误判为跨模块私有改写。
for _module in (common, structure, ui_rules, misc):
    setattr(_module, "ROOT", ROOT)  # noqa: B010 - 依赖注入需绕开跨模块改写检查
setattr(structure, "project_manifests", project_manifests)  # noqa: B010 - 同上
setattr(ui_rules, "project_manifests", project_manifests)  # noqa: B010 - 同上

# 检查注册表：条目名即函数名（fn.__name__），新增检查只需把函数加进列表，
# 避免名称字符串与函数名两处同步漂移。
for fn in [
    manifests,
    config_schema,
    ui_callbacks,
    rust_lexical,
    sql_syntax,
    shell_syntax,
    ps1_utf8_bom,
    network_policy,
    requirements_registry,
    snap_pipe_command_sync,
    slint_layout_width,
    slint_colors,
    product_naming,
    slint_modal_gating,
    build_rc_prefers_windows_kits,
    scope_and_delivery,
]:
    check(fn.__name__, fn)
    # 仅调度失败即停；检查定义、判据与独立报告保持不变（2026-10-11 用户批准）。
    if checks[-1]["status"] == "FAIL":
        break

report = {
    "kind": "lightweight static source checks only",
    "platform": sys.platform,
    "python": sys.version.split()[0],
    "rustc": shutil.which("rustc"),
    "cargo": shutil.which("cargo"),
    "powershell": shutil.which("pwsh"),
    "cargo_check": "NOT RUN",
    "cargo_test": "NOT RUN",
    "windows_runtime": "NOT RUN",
    "multi_tb_benchmark": "NOT RUN",
    "checks": checks,
}
report_dir = ROOT / ".tmp"
report_dir.mkdir(parents=True, exist_ok=True)
_ = (report_dir / "static-check.json").write_text(
    json.dumps(report, ensure_ascii=False, indent=2) + "\n",
    newline="\n",
    encoding="utf-8",
)
for row in checks:
    print(row["status"], row["name"], row["details"])
if any(entry["status"] == "FAIL" for entry in checks):
    sys.exit(1)
sys.exit(2 if any(entry["status"] == "SKIP" for entry in checks) else 0)
