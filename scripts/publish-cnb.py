"""构建并发布 CNB Windows 安装包，成功前匿名回读验证."""

import argparse
import base64
import hashlib
import json
import msvcrt
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import uuid
from collections.abc import Callable, Generator
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from typing import TypeIs

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from scripts.windows_network import https_environment, system_curl

# json.loads 的返回含 Any；经固定签名别名收口为 object，再做类型收窄。
_parse_json: Callable[[str], object] = json.loads
_parse_toml: Callable[[str], object] = tomllib.loads


def object_map(value: object) -> TypeIs[dict[str, object]]:
    return isinstance(value, dict)


def object_list(value: object) -> TypeIs[list[object]]:
    return isinstance(value, list)


ROOT = Path(__file__).resolve().parents[1]
BASE = "https://maven.cnb.cool/jchanghong/maven/-/packages/com/jchtools"
SNAPSHOT = "1.0.0-SNAPSHOT"
# 固定快照坐标保证覆盖后链接不变。实际构建时间写入安装包和 lastUpdated。
STAMP = "20260101.000000"
SNAPSHOT_VALUE = f"1.0.0-{STAMP}-1"
INDEX_FILE = f"stable-index/{SNAPSHOT}/stable-index-{SNAPSHOT_VALUE}.json"
DEBUG_FILE = f"latest/{SNAPSHOT}/latest-{SNAPSHOT_VALUE}.exe"
VERIFY_GROUP = re.compile(r"verify[0-9a-f]{8,32}")
VERSION_PATTERN = re.compile(r"(0|[1-9][0-9]{0,9})\.(0|[1-9][0-9]{0,9})\.(0|[1-9][0-9]{0,9})")
SHA256_PATTERN = re.compile(r"[0-9a-f]{64}")
MAX_INDEX_BYTES = 16 * 1024
MAX_VERSION_PART = 0xFFFFFFFF
HTTP_OK = 200
HTTP_NOT_FOUND = 404
CURL = (
    "-q",
    "--ssl-revoke-best-effort",
    "--silent",
    "--show-error",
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
        env=https_environment("https://cnb.cool", build_environment(debug=False)),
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


def build(work: Path, version: str | None, verify_group: str | None) -> Path:
    options = ["-Debug"] if version is None else ["-ExpectedVersion", version]
    if verify_group is not None:
        options.extend(("-VerifyCnbGroup", verify_group))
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
            *options,
            "-DestinationRoot",
            str(work),
        ],
        cwd=ROOT,
        env=build_environment(debug=version is None),
        check=True,
    )
    files = list(work.glob("秒启工具箱-安装版-x64-*.exe"))
    if len(files) != 1 or not files[0].stat().st_size:
        message = "本次未生成唯一有效的安装包，已停止上传。"
        raise RuntimeError(message)
    dist = ROOT / "dist" if verify_group is None else ROOT / "dist" / verify_group
    dist.mkdir(parents=True, exist_ok=True)
    return files[0].rename(dist / files[0].name)


def build_environment(*, debug: bool) -> dict[str, str]:
    environment = {
        key: value for key, value in os.environ.items() if key not in {"CNB_TOKEN", "JCHTOOLS_CNB_VERIFY_GROUP"}
    }
    if debug:
        # 默认快速包不生成调试符号，保留增量缓存、断言和性能日志。
        environment["CARGO_PROFILE_DEV_DEBUG"] = "0"
    return environment


@dataclass(frozen=True)
class Maven:
    curl: str
    verify_group: str | None
    auth: bytes = field(repr=False)

    @property
    def base(self) -> str:
        return BASE if self.verify_group is None else f"{BASE}/{self.verify_group}"

    @property
    def group(self) -> str:
        return "com.jchtools" if self.verify_group is None else f"com.jchtools.{self.verify_group}"

    def request(self, coordinate: str, output: str, *options: str, auth: bytes | None = None) -> int:
        # 不允许 curl 读取用户配置或跟随跳转。GET/HEAD 不传上传授权。
        url = f"{self.base}/{coordinate}"
        result = subprocess.run(
            [self.curl, *CURL, *options, "--output", output, "--write-out", "%{http_code}", url],
            input=auth,
            stdout=subprocess.PIPE,
            env=https_environment(url, build_environment(debug=False)),
            check=False,
        )
        if result.returncode or not result.stdout.isdigit():
            http = result.stdout.decode("ascii", "replace")
            message = f"{coordinate} 请求失败（curl {result.returncode}，HTTP {http}）。"
            raise RuntimeError(message)
        return int(result.stdout)

    def put(self, coordinate: str, source: Path, *, immutable: bool = False) -> None:
        print("上传", coordinate, flush=True)
        options = ["--header", "If-None-Match: *"] if immutable else []
        status = self.request(
            coordinate, os.devnull, "--config", "-", *options, "--upload-file", str(source), auth=self.auth
        )
        if status not in {200, 201, 204}:
            message = f"{coordinate} 上传失败，HTTP {status}。"
            raise RuntimeError(message)

    def exists(self, coordinate: str) -> bool:
        status = self.request(coordinate, os.devnull, "--head", "--header", "Cache-Control: no-cache")
        return advertised(coordinate, status)

    def get(self, coordinate: str, output: Path, limit: int) -> bool:
        status = self.request(
            coordinate, str(output), "--header", "Cache-Control: no-cache", "--max-filesize", str(limit)
        )
        return advertised(coordinate, status)


def advertised(coordinate: str, status: int) -> bool:
    if status == HTTP_OK:
        return True
    if status == HTTP_NOT_FOUND:
        return False
    message = f"{coordinate} 匿名回读失败，HTTP {status}。"
    raise RuntimeError(message)


@dataclass(frozen=True)
class Digest:
    size: int
    sha256: str


def digest(path: Path) -> Digest:
    with path.open("rb") as stream:
        size = os.fstat(stream.fileno()).st_size
        return Digest(size, hashlib.file_digest(stream, "sha256").hexdigest())


def verify_download(repo: Maven, work: Path, coordinate: str, expected: Digest) -> None:
    downloaded = work / "readback"
    if not repo.get(coordinate, downloaded, expected.size) or digest(downloaded) != expected:
        message = f"{coordinate} 匿名回读失败：长度或 SHA-256 与本地文件不一致。"
        raise RuntimeError(message)
    if coordinate.endswith(".exe"):
        print(f"匿名回读已核对：{coordinate}，{expected.size} B，SHA-256 {expected.sha256}", flush=True)


def version_key(version: str) -> tuple[int, int, int]:
    match = VERSION_PATTERN.fullmatch(version)
    if match is not None:
        major, minor, patch = (int(part) for part in match.groups())
        if max(major, minor, patch) <= MAX_VERSION_PART:
            return major, minor, patch
    message = f"必须使用完整三段数字正式版本号：{version!r}。"
    raise RuntimeError(message)


def app_version() -> str:
    manifest = _parse_toml((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    workspace = manifest.get("workspace") if object_map(manifest) else None
    package = workspace.get("package") if object_map(workspace) else None
    version = package.get("version") if object_map(package) else None
    if not isinstance(version, str):
        message = "无法读取 Cargo.toml 中的 workspace.package.version。"
        raise TypeError(message)
    _ = version_key(version)
    return version


def release_file(version: str) -> str:
    return f"installer/{version}/installer-{version}.exe"


def read_index(repo: Maven, work: Path) -> bytes | None:
    path = work / "index-readback.json"
    return path.read_bytes() if repo.get(INDEX_FILE, path, MAX_INDEX_BYTES) else None


def index_version(data: bytes) -> str:
    value = _parse_json(data.decode("utf-8"))
    if object_map(value):
        version = value.get("version")
        size = value.get("size")
        sha256 = value.get("sha256")
        if (
            type(value.get("schema")) is int
            and value.get("schema") == 1
            and value.get("channel") == "release"
            and value.get("platform") == "windows-x64"
            and isinstance(version, str)
            and value.get("artifact") == release_file(version)
            and type(size) is int
            and size > 0
            and isinstance(sha256, str)
            and SHA256_PATTERN.fullmatch(sha256)
        ):
            _ = version_key(version)
            return version
    message = "CNB 现有正式索引无效，停止发布，不覆盖索引。"
    raise RuntimeError(message)


def write_pom(work: Path, repo: Maven, artifact: str, version: str, extension: str) -> Path:
    pom = work / f"{artifact}.pom"
    _ = pom.write_text(
        f"""<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{repo.group}</groupId><artifactId>{artifact}</artifactId>
  <version>{version}</version><packaging>{extension}</packaging>
</project>
""",
        encoding="utf-8",
    )
    return pom


def publish_snapshot_metadata(repo: Maven, work: Path, artifact: str, extension: str) -> None:
    updated = datetime.now(UTC).strftime("%Y%m%d%H%M%S")
    entries = "".join(
        f"""<snapshotVersion>
      <extension>{ext}</extension><value>{SNAPSHOT_VALUE}</value><updated>{updated}</updated>
    </snapshotVersion>"""
        for ext in ("pom", extension)
    )
    metadata = work / "maven-metadata.xml"
    _ = metadata.write_text(
        f"""<metadata modelVersion="1.1.0">
  <groupId>{repo.group}</groupId><artifactId>{artifact}</artifactId><version>{SNAPSHOT}</version>
  <versioning>
    <snapshot><timestamp>{STAMP}</timestamp><buildNumber>1</buildNumber></snapshot>
    <lastUpdated>{updated}</lastUpdated>
    <snapshotVersions>{entries}</snapshotVersions>
  </versioning>
</metadata>
""",
        encoding="utf-8",
    )
    repo.put(f"{artifact}/{SNAPSHOT}/maven-metadata.xml", metadata)


def publish_debug(repo: Maven, work: Path, installer: Path) -> None:
    expected = digest(installer)
    repo.put(DEBUG_FILE.removesuffix(".exe") + ".pom", write_pom(work, repo, "latest", SNAPSHOT, "exe"))
    repo.put(DEBUG_FILE, installer)
    publish_snapshot_metadata(repo, work, "latest", "exe")
    verify_download(repo, work, DEBUG_FILE, expected)


@dataclass(frozen=True)
class Release:
    version: str
    before: bytes | None
    repair: bool


def prepare_release(repo: Maven, work: Path, version: str, *, repair: bool) -> Release:
    before = read_index(repo, work)
    if before is not None and version_key(version) <= version_key(index_version(before)):
        message = "该版本已登记或低于当前正式版；不覆盖正式索引。"
        raise RuntimeError(message)
    if repo.exists(release_file(version)) != repair:
        message = (
            "远端正式安装包不存在，不能修复索引。"
            if repair
            else "该正式安装包已存在；不覆盖。若索引发布中断，请使用同一安装包执行 --repair-index。"
        )
        raise RuntimeError(message)
    return Release(version, before, repair)


def verify_index(repo: Maven, work: Path, expected: bytes) -> None:
    if read_index(repo, work) != expected:
        message = "正式索引匿名回读不一致。"
        raise RuntimeError(message)


def restore_index(repo: Maven, work: Path, before: bytes) -> None:
    try:
        current = read_index(repo, work)
    except (OSError, RuntimeError):
        # 回读失败不能证明写入没发生；仍尝试恢复已保存的索引。
        current = None
    if current == before:
        return
    backup = work / "previous-index.json"
    _ = backup.write_bytes(before)
    repo.put(INDEX_FILE, backup)
    verify_index(repo, work, before)


def advance_index(repo: Maven, work: Path, before: bytes | None, candidate: bytes) -> None:
    if read_index(repo, work) != before:
        message = "正式索引在发布期间发生变化，已停止覆盖。"
        raise RuntimeError(message)
    if before is None:
        # CNB 快照必须先登记 Maven 元数据才可匿名读取；先登记空坐标，JSON 仍最后写。
        repo.put(INDEX_FILE.removesuffix(".json") + ".pom", write_pom(work, repo, "stable-index", SNAPSHOT, "json"))
        publish_snapshot_metadata(repo, work, "stable-index", "json")

    index = work / "stable-index.json"
    _ = index.write_bytes(candidate)
    try:
        repo.put(INDEX_FILE, index)
        verify_index(repo, work, candidate)
    except (OSError, RuntimeError) as error:
        if before is not None:
            try:
                restore_index(repo, work, before)
            except (OSError, RuntimeError) as recovery_error:
                message = f"正式索引发布失败：{error}；未能确认恢复上一份索引：{recovery_error}"
                raise RuntimeError(message) from recovery_error
        message = f"正式索引发布未能确认：{error}"
        raise RuntimeError(message) from error


def publish_release(repo: Maven, work: Path, installer: Path, plan: Release) -> None:
    coordinate = release_file(plan.version)
    expected = digest(installer)
    if expected.size <= 0:
        message = "安装包为空，已停止发布。"
        raise RuntimeError(message)
    pom_coordinate = coordinate.removesuffix(".exe") + ".pom"
    pom = write_pom(work, repo, "installer", plan.version, "exe")
    # 前次可能只完成 POM 上传。绝不覆盖正式坐标，但可以复用内容相同的 POM。
    if not plan.repair and not repo.exists(pom_coordinate):
        repo.put(pom_coordinate, pom, immutable=True)
    verify_download(repo, work, pom_coordinate, digest(pom))
    if not plan.repair:
        repo.put(coordinate, installer, immutable=True)
    verify_download(repo, work, coordinate, expected)
    manifest = {
        "schema": 1,
        "channel": "release",
        "platform": "windows-x64",
        "version": plan.version,
        "artifact": coordinate,
        "size": expected.size,
        "sha256": expected.sha256,
    }
    advance_index(repo, work, plan.before, (json.dumps(manifest, separators=(",", ":")) + "\n").encode("utf-8"))


@contextmanager
def publish_lock(repo: Maven) -> Generator[None]:
    lock_path = Path(tempfile.gettempdir()) / f"jchtools-cnb-{repo.group}.lock"
    with lock_path.open("a+b") as stream:
        _ = stream.seek(0)
        try:
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError as error:
            message = f"{repo.group} 已有发布任务，请串行操作。"
            raise RuntimeError(message) from error
        yield


class Arguments(argparse.Namespace):
    release: bool = False
    verify_group: str | None = None
    repair_index: Path | None = None


def main() -> None:
    parser = argparse.ArgumentParser(description="构建、发布并匿名验证 CNB Windows 安装包。", allow_abbrev=False)
    _ = parser.add_argument("--release", action="store_true", help="发布不可覆盖的正式版；默认覆盖 Debug 快照")
    _ = parser.add_argument("--verify-group", help="隔离验证组 verify<8 到 32 位小写十六进制>；不发布至正式组")
    _ = parser.add_argument("--repair-index", type=Path, help="与 --release 同用；仅用原安装包核对并修复索引")
    args = parser.parse_args(namespace=Arguments())
    if args.verify_group is not None and not VERIFY_GROUP.fullmatch(args.verify_group):
        parser.error("--verify-group 必须是 verify<8 到 32 位小写十六进制>")
    if args.repair_index is not None and not args.release:
        parser.error("--repair-index 需要 --release")
    repo = Maven(system_curl(), args.verify_group, credentials())
    with publish_lock(repo):
        publish_current(repo, release=args.release, repair_index=args.repair_index)


def publish_current(repo: Maven, *, release: bool, repair_index: Path | None) -> None:
    work = ROOT / ".tmp" / f"cnb-{uuid.uuid4().hex}"
    _ = subprocess.run(
        [sys.executable, str(ROOT / "scripts/make_tmp.py"), "workspace", "--destination", str(work)],
        cwd=ROOT,
        env=build_environment(debug=False),
        check=True,
    )
    try:
        version = app_version() if release else None
        if version is None:
            installer = build(work, None, repo.verify_group)
            print("安装包", installer, flush=True)
            publish_debug(repo, work, installer)
            print("CNB 调试快照已发布并验证：", f"{repo.base}/{DEBUG_FILE}")
        else:
            plan = prepare_release(repo, work, version, repair=repair_index is not None)
            installer = repair_index if repair_index is not None else build(work, version, repo.verify_group)
            print("安装包", installer, flush=True)
            publish_release(repo, work, installer, plan)
            print("CNB 正式版已发布并验证：", f"{repo.base}/{INDEX_FILE}")
    finally:
        # 模型文件的完整路径可能超过 Windows 默认的 260 字符限制。
        shutil.rmtree("\\\\?\\" + str(work))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"CNB 发布未完成：{error}")
