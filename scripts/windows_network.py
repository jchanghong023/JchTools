"""仅给当前联网子进程提供手动代理，不写注册表或父进程环境."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path
from typing import TYPE_CHECKING, cast
from urllib.parse import urlsplit

if sys.platform == "win32":
    import winreg

if TYPE_CHECKING:
    from collections.abc import Mapping

_SETTINGS = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"


def _setting(name: str) -> str:
    if sys.platform == "win32":
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _SETTINGS) as key:
                value = cast("object", winreg.QueryValueEx(key, name)[0])
                return str(value).strip()
        except FileNotFoundError:
            pass
    return ""


def _bypass(host: str, port: int, rules: str) -> bool:
    for rule in re.split(r"[;\s]+", rules.lower()):
        pattern = rule
        if rule.count(":") == 1 or "]:" in rule:
            pattern, _, required = rule.rpartition(":")
            if not re.fullmatch(r"[0-9]+", required) or (required.lstrip("0") or "0") != str(port):
                continue
        if pattern.startswith("[") and pattern.endswith("]"):
            pattern = pattern[1:-1]
        if pattern == "<local>" and "." not in host and ":" not in host:
            return True
        if pattern.startswith("*.") and host == pattern[2:]:
            return True
        if re.fullmatch(re.escape(pattern).replace(r"\*", ".*"), host):
            return True
    return False


def https_environment(url: str, source: Mapping[str, str]) -> dict[str, str]:
    """固定外部 HTTPS 地址按当前用户设置选路，未开启手动代理时保留工具原先环境."""
    parsed = urlsplit(url)
    if parsed.scheme != "https" or not parsed.hostname:
        message = "构建下载仅接受 HTTPS"
        raise ValueError(message)
    if _setting("ProxyEnable") != "1":
        return dict(source)
    env = {k: v for k, v in source.items() if k.upper() not in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"}}
    port = parsed.port
    if _bypass(parsed.hostname, 443 if port is None else port, _setting("ProxyOverride")):
        env["NO_PROXY"] = parsed.hostname
        return env
    server = _setting("ProxyServer")
    endpoints = {"https": server}
    if "=" in server:
        endpoints = {}
        for entry in re.split(r"[;\s]+", server):
            protocol, _, address = entry.partition("=")
            endpoints[protocol.lower()] = address
    for name in ("https", "socks", "http"):
        if endpoint := endpoints.get(name):
            scheme = "socks5" if name == "socks" else "http"
            endpoint = endpoint.removeprefix(f"{scheme}://").removesuffix("/")
            if not re.fullmatch(r"(?:[a-zA-Z0-9._-]+|\[[0-9a-fA-F:]+\])(?::\d+)?", endpoint):
                message = "Windows 手动代理地址无效"
                raise ValueError(message)
            env["HTTPS_PROXY"] = f"{scheme}://{endpoint}"
            break
    return env


def system_curl() -> str:
    """Windows 11 自带 curl 使用 Schannel，避免 PATH 中其他版本自带的公共根库."""
    return str(Path(os.environ["SYSTEMROOT"]) / "System32" / "curl.exe")
