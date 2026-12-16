"""以最快速度上传 CNB 最新 Windows 安装包.

以服务器上传响应为准，不下载验证。
"""

import argparse
import base64
import json
import os
import shutil
import subprocess
import sys
import uuid
from collections.abc import Callable
from datetime import UTC, datetime
from pathlib import Path
from typing import TypeIs

# json.loads 的返回含 Any；经固定签名别名收口为 object，再做类型收窄。
_parse_json: Callable[[str], object] = json.loads


def object_map(value: object) -> TypeIs[dict[str, object]]:
    return isinstance(value, dict)


def object_list(value: object) -> TypeIs[list[object]]:
    return isinstance(value, list)


ROOT = Path(__file__).resolve().parents[1]
BASE = "https://maven.cnb.cool/jchanghong/maven/-/packages/com/jchtools/latest"
VERSION = "1.0.0-SNAPSHOT"
# 固定快照坐标保证覆盖后链接不变。实际构建时间写入安装包和 lastUpdated。
STAMP = "20260101.000000"
VALUE = f"1.0.0-{STAMP}-1"
PREFIX = f"{BASE}/{VERSION}/latest-{VALUE}"
DOWNLOAD = f"{PREFIX}.exe"
CURL = (
    "-q",
    "--silent",
    "--show-error",
    "--fail",
    "--proto",
    "=https",
    "--connect-timeout",
    "30",
    "--speed-limit",
    "1",
    "--speed-time",
    "120",
)


def executable(name: str) -> str:
    path = shutil.which(name)
    if not path:
        message = f"找不到 {name}，请安装后加入 PATH。"
        raise RuntimeError(message)
    return path


def login_password() -> bytes:
    result = subprocess.run(
        [executable("cnb"), "git-credential", "get"],
        input=b"protocol=https\nhost=cnb.cool\npath=jchanghong/maven.git\n\n",
        capture_output=True,
        timeout=30,
        check=False,
    )
    password = next((line[9:] for line in result.stdout.splitlines() if line.startswith(b"password=")), b"")
    if result.returncode or not password:
        message = "无法获取 CNB 登录凭据，请先执行 cnb login 并检查 cnb status。"
        raise RuntimeError(message)
    return password


def credentials() -> bytes:
    password = os.environ.get("CNB_TOKEN", "").strip().encode() or login_password()
    # 仅通过标准输入传递，避免进入命令行、日志和磁盘。
    return b'header = "Authorization: Basic ' + base64.b64encode(b"cnb:" + password) + b'"\n'


def _seven_zip_ready(engine: Path) -> bool:
    manifest = _parse_json((engine / "manifest.json").read_text(encoding="utf-8"))
    if not object_map(manifest):
        return False
    source = manifest.get("source")
    if not object_map(source):
        return False
    source_name = source.get("name")
    return isinstance(source_name, str) and all((engine / name).is_file() for name in ("7z.exe", "7z.dll", source_name))


def _locked_assets(cache: Path) -> dict[str, str] | None:
    release = _parse_json((cache / "locked-release.json").read_text(encoding="utf-8"))
    if not object_map(release):
        return None
    assets_value = release.get("assets")
    if not object_list(assets_value):
        return None
    assets: dict[str, str] = {}
    for item in assets_value:
        if not object_map(item):
            continue
        item_name = item.get("name")
        item_digest = item.get("digest")
        if isinstance(item_name, str):
            assets[item_name] = item_digest if isinstance(item_digest, str) else ""
    return assets


def assets_cached() -> bool:
    # 只判断缓存是否齐备，摘要和来源仍由打包脚本校验。
    engine = ROOT / "resources/7zip"
    cache = ROOT / ".tmp/xberg-release-cache"
    try:
        if not _seven_zip_ready(engine):
            return False
        assets = _locked_assets(cache)
        if assets is None:
            return False
        required = (
            "xberg-components-x86_64-pc-windows-msvc.json",
            "xberg-document-x86_64-pc-windows-msvc.zip",
            "xberg-snapshot-x86_64-pc-windows-msvc.zip",
        )
        return all((cache / f"{assets.get(name, '').removeprefix('sha256:')}-{name}").is_file() for name in required)
    except (FileNotFoundError, json.JSONDecodeError):
        return False


def build(work: Path, *, release: bool) -> Path:
    options = [] if release else ["-Debug"]
    if assets_cached():
        options.append("-Offline")
    _ = subprocess.run(
        [
            shutil.which("pwsh.exe") or executable("powershell.exe"),
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "RemoteSigned",
            "-File",
            str(ROOT / "scripts/package-windows.ps1"),
            "-SkipTests",
            "-InstallerOnly",
            *options,
            "-DestinationRoot",
            str(work),
        ],
        cwd=ROOT,
        # 默认快速包不生成调试符号，保留增量缓存、断言和性能日志。仅影响打包子进程。
        env=None if release else {**os.environ, "CARGO_PROFILE_DEV_DEBUG": "0"},
        check=True,
    )
    files = list(work.glob("秒启工具箱-安装版-x64-*.exe"))
    if len(files) != 1 or not files[0].stat().st_size:
        message = "本次未生成唯一有效的安装包，已停止上传。"
        raise RuntimeError(message)
    dist = ROOT / "dist"
    dist.mkdir(exist_ok=True)
    return files[0].replace(dist / files[0].name)


def publish(curl: str, work: Path, installer: Path, auth: bytes) -> None:
    def put(path: Path, url: str) -> None:
        print("上传", path.name, flush=True)
        result = subprocess.run(
            [
                curl,
                *CURL,
                "--config",
                "-",
                "--upload-file",
                str(path),
                "--output",
                os.devnull,
                "--write-out",
                "%{http_code}",
                url,
            ],
            input=auth,
            stdout=subprocess.PIPE,
            check=False,
        )
        if result.returncode or result.stdout not in {b"200", b"201", b"204"}:
            message = (
                f"{path.name} 上传失败，HTTP {result.stdout.decode('ascii', 'replace')}。请检查网络和制品写入权限。"
            )
            raise RuntimeError(message)

    pom = work / "latest.pom"
    _ = pom.write_text(
        f"""<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.jchtools</groupId><artifactId>latest</artifactId>
  <version>{VERSION}</version><packaging>exe</packaging>
</project>
""",
        encoding="utf-8",
    )
    put(pom, f"{PREFIX}.pom")
    put(installer, DOWNLOAD)
    updated = datetime.now(UTC).strftime("%Y%m%d%H%M%S")
    entries = "".join(
        f"""<snapshotVersion>
      <extension>{ext}</extension><value>{VALUE}</value><updated>{updated}</updated>
    </snapshotVersion>"""
        for ext in ("pom", "exe")
    )
    metadata = work / "maven-metadata.xml"
    _ = metadata.write_text(
        f"""<metadata modelVersion="1.1.0">
  <groupId>com.jchtools</groupId><artifactId>latest</artifactId><version>{VERSION}</version>
  <versioning>
    <snapshot><timestamp>{STAMP}</timestamp><buildNumber>1</buildNumber></snapshot>
    <lastUpdated>{updated}</lastUpdated>
    <snapshotVersions>{entries}</snapshotVersions>
  </versioning>
</metadata>
""",
        encoding="utf-8",
    )
    put(metadata, f"{BASE}/{VERSION}/maven-metadata.xml")


class Arguments(argparse.Namespace):
    release: bool = False


def main() -> None:
    parser = argparse.ArgumentParser(description="构建并发布 CNB 最新 Windows 安装包。", allow_abbrev=False)
    _ = parser.add_argument("--release", action="store_true", help="发布 Release 版，默认发布 Debug 版")
    args = parser.parse_args(namespace=Arguments())
    curl = executable("curl.exe")
    auth = credentials()
    work = ROOT / ".tmp" / f"cnb-{uuid.uuid4().hex}"
    _ = subprocess.run(
        [sys.executable, str(ROOT / "scripts/make_tmp.py"), "workspace", "--destination", str(work)],
        cwd=ROOT,
        check=True,
    )
    try:
        installer = build(work, release=args.release)
        print("安装包", installer, flush=True)
        publish(curl, work, installer, auth)
    finally:
        # 模型文件的完整路径可能超过 Windows 默认的 260 字符限制。
        shutil.rmtree("\\\\?\\" + str(work))
    print("CNB 上传成功：", DOWNLOAD)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"CNB 发布未完成：{error}")
