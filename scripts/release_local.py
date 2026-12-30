"""本机发布共用的版本、子进程环境、Windows 组装和机器锁."""

from __future__ import annotations

import msvcrt
import os
import shutil
import subprocess
import tomllib
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING

from scripts.release_record import ROOT, mapping, text, version_key

if TYPE_CHECKING:
    from collections.abc import Callable, Generator


SECRETS = {"CNB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"}
DEPENDENCY_AUTH = frozenset({"GITHUB_TOKEN"})
NO_SECRETS: frozenset[str] = frozenset()
_parse_toml: Callable[[str], object] = tomllib.loads


def app_version() -> str:
    manifest = mapping(_parse_toml((ROOT / "Cargo.toml").read_text(encoding="utf-8")))
    version = text(mapping(mapping(manifest.get("workspace")).get("package")).get("version"))
    _ = version_key(version)
    return version


def executable(name: str) -> str:
    path = shutil.which(name)
    if not path:
        message = f"找不到 {name}，请安装后加入 PATH。"
        raise RuntimeError(message)
    return path


def child_environment(*, keep: frozenset[str] = NO_SECRETS) -> dict[str, str]:
    excluded = SECRETS - keep
    return {key: os.environ[key] for key in os.environ if key.upper() not in excluded}


def invoke_package(destination: Path, options: list[str], *, debug: bool = False,
                   gh_metadata: bytes | None = None) -> None:
    # 只有未通过 gh 选版的在线 CNB 构建才需要在 PowerShell 中查询依赖。
    use_https = gh_metadata is None and "-Offline" not in options and "-GithubOfficial" not in options
    environment = child_environment(keep=DEPENDENCY_AUTH if use_https else NO_SECRETS)
    if gh_metadata is not None:
        options = [*options, "-GhMetadata"]
    for key in ("JCHTOOLS_CNB_VERIFY_GROUP", "GITHUB_OUTPUT"):
        _ = environment.pop(key, None)
    if debug:
        # 默认快速包不生成调试符号，保留增量缓存、断言和性能日志。
        environment["CARGO_PROFILE_DEV_DEBUG"] = "0"
    _ = subprocess.run(
        [shutil.which("pwsh.exe") or executable("powershell.exe"), "-NoProfile", "-NonInteractive",
         "-ExecutionPolicy", "RemoteSigned", "-File", str(ROOT / "scripts/package-windows.ps1"),
         *options, "-DestinationRoot", str(destination)],
        cwd=ROOT,
        env=environment,
        input=gh_metadata,
        check=True,
    )


def publisher_directory() -> Path:
    # 不同工作树共用同一个机器级发布目录。
    directory = Path(os.environ["PROGRAMDATA"]) / "JchTools" / "publisher"
    directory.mkdir(parents=True, exist_ok=True)
    return directory


@contextmanager
def publish_lock(name: str) -> Generator[None]:
    with (publisher_directory() / f"{name}.lock").open("a+b") as stream:
        _ = stream.seek(0)
        try:
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError as error:
            message = f"{name} 已有发布任务或独占不可确认，请串行操作。"
            raise RuntimeError(message) from error
        yield
