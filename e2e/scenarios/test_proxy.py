from __future__ import annotations

import re
import subprocess
from typing import TYPE_CHECKING

import pytest

from e2e.isolation import local, system_git
from e2e.model import BlockedError, DriverError, UnknownResultError

if TYPE_CHECKING:
    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence
    from e2e.windows.driver import Window

_PROXY = "http://repository.invalid:8181"
_REMOTE = "code.invalid:team/sample.git"
_REPOSITORY = r"仓库文件夹路径，例如 D:\code\my-project（留空只看全局）"


@pytest.mark.acceptance(
    {
        "proxy-management/repository-proxy-source": "fc4d99d1d2790e73303204cfae65d63acf16c75ce6f67daffcfa273ad5f1a4ba",
        "proxy-management/repository-files-preserved": (
            "b96cbb39c1dc5baf0341b2e7c142cc1ccdd4483c3b9c2303267eb2ccbd5bb0a5"
        ),
        "proxy-management/ssh-proxy-diagnosis": "8fb611675168227e44f0e8daa83bf2b6e87ea90b4748fcbfa6377e28136e5897",
    },
)
def test_repository_proxy(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    git = system_git()
    root = session.work / "proxy-repository"
    # 用系统 Git 真正建仓，无须代理服务、认证或连接远端。
    root.mkdir()
    for args in (
        ("init", "--template=", "-b", "main"),
        ("remote", "add", "origin", f"git@{_REMOTE}"),
        ("config", "--local", "remote.origin.proxy", _PROXY),
    ):
        _ = subprocess.run([git, *args], cwd=local(root), capture_output=True, check=True)
    config = local(root / ".git/config")
    original = config.read_bytes()
    modified = config.stat().st_mtime_ns
    window = toolbox.open("代理管理")
    window.scroll_down(anchor="刷新")
    window.set_text(str(root), placeholder=_REPOSITORY)
    result = window.submit("查看仓库", ("远程 ", "未读取到远程 ", "Git config_get 未完成"))
    evidence.check(
        "proxy-management/ssh-proxy-diagnosis",
        matched=result.startswith(f"远程 origin：{_REMOTE}（SSH）\n")
        and result.endswith("\nHTTP 代理配置对 SSH 不生效。"),
    )
    evidence.check(
        "proxy-management/repository-proxy-source",
        matched=f"该远程的 Git 代理配置：{_PROXY}（仓库本地 file:.git/config）；" in result,
    )
    evidence.check(
        "proxy-management/repository-files-preserved",
        matched=local(config).read_bytes() == original and config.stat().st_mtime_ns == modified,
    )


_HEADER = ["站点", "系统代理路径", "命令行路径"]
_SITES = ["Google", "GitHub", "Baidu"]
_RESULT = re.compile(
    r"""[0-9]+\ ms（HTTP\ [1-5][0-9]{2}）|失败：(?:
        请求超时|超时|证书校验失败|证书错误|代理连接失败|连接失败|
        代理隧道建立失败|代理名称解析失败|目标名称解析失败|代理连接建立失败|目标连接建立失败|
        连接建立失败，无法确认连接对象|代理握手失败|TLS\ 握手失败|系统\ curl\ 请求失败，阶段未知|其他错误
    )（[0-9]+\ ms）""",
    re.VERBOSE,
)


def _rows(window: Window) -> list[str]:
    texts = window.texts()
    if texts.count("站点") != 1:
        return []
    index = texts.index("站点")
    start = index + len(_HEADER)
    if texts[index:start] != _HEADER:
        return []
    return texts[start : start + len(_SITES) * len(_HEADER)]


@pytest.mark.acceptance(
    {"proxy-management/dual-path-latency": "1e77b39b27a89e4cae91cc4886a7e83cdb2d03d9df448a15f2586f76bc5e57aa"},
    special=True,
)
def test_proxy_latency(toolbox: Toolbox, evidence: Evidence) -> None:
    window = toolbox.open("代理管理")
    window.scroll_down(anchor="刷新")
    initial = [cell for site in _SITES for cell in (site, "未测试", "未测试")]
    window.wait_for(lambda: _rows(window) == initial)
    window.invoke("Button", name="开始测试")
    rows: list[str] = []

    def finished() -> bool:
        nonlocal rows
        current = _rows(window)
        if not current or current == initial or "测试中…" in current:
            return False
        if not window.enabled("Button", name="开始测试"):
            return False
        previous, rows = rows, current
        return previous == current

    try:
        window.wait_for(finished, timeout=30.0)
    except DriverError:
        message = "未能确认本次双路径测试的最终结果"
        raise UnknownResultError(message) from None
    unavailable = ("失败：无法定位系统 curl", "失败：找不到系统 curl", "失败：无法确认新终端")
    # 命令行的「其他错误」也可能是系统拒绝创建进程，不能据此声称实际测过。
    if any(text.startswith(unavailable) for text in rows) or any(
        text.startswith("失败：其他错误") for text in rows[2::3]
    ):
        message = "本机无法使用系统 curl 或读取持久代理环境"
        raise BlockedError(message)
    evidence.check(
        "proxy-management/dual-path-latency",
        matched=len(rows) == len(initial)
        and rows[::3] == _SITES
        and all(_RESULT.fullmatch(text) for offset in (1, 2) for text in rows[offset::3]),
    )
