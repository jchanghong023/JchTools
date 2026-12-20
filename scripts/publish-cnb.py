"""发布 CNB 调试快照，或使用已核对的同一原件推进正式索引."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import msvcrt
import os
import shutil
import subprocess
import sys
import tomllib
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from scripts.release_cnb import (
    DEBUG_FILE,
    INDEX_FILE,
    SNAPSHOT,
    SNAPSHOT_VALUE,
    STAMP,
    Index,
    Maven,
    child_environment,
    group_id,
    read_index,
    release_file,
)
from scripts.release_record import (
    CNB_LOCAL_ORIGIN,
    INSTALLER_PREFIX,
    RECORD_NAME,
    ROOT,
    TARGET,
    VERIFY_GROUP,
    Digest,
    Journal,
    digest,
    load_record,
    mapping,
    object_map,
    parse_json,
    require,
    sequence,
    suffix_version,
    text,
    version_key,
)
from scripts.windows_network import https_environment

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

    from scripts.release_record import Record


OPERATIONS = (OSError, RuntimeError, subprocess.SubprocessError)
_parse_toml: Callable[[str], object] = tomllib.loads


def executable(name: str) -> str:
    path = shutil.which(name)
    if not path:
        message = f"找不到 {name}，请安装后加入 PATH。"
        raise RuntimeError(message)
    return path


def login_password() -> bytes:
    result = subprocess.run(
        [executable("cnb"), "git-credential", "get"],
        env=https_environment("https://cnb.cool", child_environment()),
        input=b"protocol=https\nhost=cnb.cool\npath=jchanghong/maven.git\n\n",
        capture_output=True,
        timeout=30,
        check=False,
    )
    password = next((line[9:] for line in result.stdout.splitlines() if line.startswith(b"password=")), b"")
    require(result.returncode == 0 and password, "无法获取 CNB 登录凭据，请先执行 cnb login 并检查 cnb status。")
    return password


def credentials() -> bytes:
    password = os.environ.get("CNB_TOKEN", "").strip().encode() or login_password()
    # 仅通过标准输入传递，避免进入命令行、日志和磁盘。
    return b'header = "Authorization: Basic ' + base64.b64encode(b"cnb:" + password) + b'"\n'


def assets_cached() -> bool:
    # 只判断调试缓存是否齐备，摘要和来源仍由打包脚本校验。
    engine = ROOT / "resources/7zip"
    cache = ROOT / ".tmp/xberg-release-cache"
    try:
        manifest = mapping(parse_json((engine / "manifest.json").read_bytes()))
        source = text(mapping(manifest.get("source")).get("name"))
        if not all((engine / name).is_file() for name in ("7z.exe", "7z.dll", source)):
            return False
        release = mapping(parse_json((cache / "locked-release.json").read_bytes()))
        assets = {entry.get("name"): entry.get("digest") for item in sequence(release.get("assets"))
                  if object_map(entry := item) and isinstance(entry.get("name"), str)}
        required = (
            "xberg-components-x86_64-pc-windows-msvc.json",
            "xberg-document-x86_64-pc-windows-msvc.zip",
            "xberg-snapshot-x86_64-pc-windows-msvc.zip",
        )
        return all((cache / f"{text(assets.get(name)).removeprefix('sha256:')}-{name}").is_file() for name in required)
    except (FileNotFoundError, TypeError, json.JSONDecodeError, UnicodeError):
        return False


def app_version() -> str:
    manifest = mapping(_parse_toml((ROOT / "Cargo.toml").read_text(encoding="utf-8")))
    version = text(mapping(mapping(manifest.get("workspace")).get("package")).get("version"))
    _ = version_key(version)
    return version


def invoke_package(destination: Path, options: list[str], *, debug: bool = False) -> None:
    # 仅供构建脚本查询上游依赖的发布元数据；匿名配额充足时无需提供。
    environment = child_environment(keep=frozenset({"GITHUB_TOKEN"}))
    for key in ("JCHTOOLS_CNB_VERIFY_GROUP", "GITHUB_OUTPUT"):
        _ = environment.pop(key, None)
    if debug:
        # 默认快速包不生成调试符号，保留增量缓存、断言和性能日志。
        environment["CARGO_PROFILE_DEV_DEBUG"] = "0"
        if assets_cached():
            options.append("-Offline")
    _ = subprocess.run(
        [shutil.which("pwsh.exe") or executable("powershell.exe"), "-NoProfile", "-NonInteractive",
         "-ExecutionPolicy", "RemoteSigned", "-File", str(ROOT / "scripts/package-windows.ps1"),
         *options, "-DestinationRoot", str(destination)],
        cwd=ROOT,
        env=environment,
        check=True,
    )


def build(work: Path, group: str | None, *, debug: bool) -> Path:
    options = ["-Debug"] if debug else ["-ExpectedVersion", app_version()]
    if group is not None:
        options.extend(("-VerifyCnbGroup", group))
    invoke_package(work, options, debug=debug)
    files = list(work.glob(f"{INSTALLER_PREFIX}*.exe"))
    require(len(files) == 1 and files[0].stat().st_size > 0, "本次未生成唯一有效的安装包，已停止上传。")
    return files[0]


def reject_retained_original(deliveries: Path, version: str) -> None:
    # 仅拦截重编，不自动选择原件；可能上轮已构建成功但首次上传前中断。
    for path in deliveries.glob(f"cnb-delivery-*/original/{RECORD_NAME}"):
        data = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
        require(data.get("origin") != CNB_LOCAL_ORIGIN or data.get("version") != version,
                f"该版本已保留正式原件，须显式续办，不重编：{path}。")


def build_official(original: Path, version: str, before: str) -> tuple[Record, Path]:
    invoke_package(original, ["-CnbOfficial", "-ExpectedVersion", version, "-CnbPreviousIndex", before])
    path = original / RECORD_NAME
    data = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
    suffix = text(data.get("suffix"))
    require(suffix_version(suffix) == version, "本轮正式记录中的安装包版本与预检不一致。")
    installer = original / f"{INSTALLER_PREFIX}{suffix}.exe"
    require({file.name for file in original.iterdir()} == {RECORD_NAME, installer.name},
            "本轮输出不是唯一 EXE 和记录。")
    record = load_record(path, installer, local_cnb=True)
    require(record.version == version and record.cnb_previous_index == before, "本轮记录与预检的版本或前序不一致。")
    return record, installer


def prepare_verification(group: str) -> None:
    work = ROOT / ".tmp" / f"cnb-verification-{uuid.uuid4().hex}"
    work.mkdir(parents=True)
    installer = build(work, group, debug=False)
    actual = digest(installer)
    suffix = installer.stem.removeprefix(INSTALLER_PREFIX)
    record = {
        "schema_version": 1, "verify_group": group, "version": suffix_version(suffix), "suffix": suffix,
        "configuration": "Release", "perf_tracing": False, "target": TARGET,
        "installer": {"name": installer.name, "size_bytes": actual.size, "sha256": actual.sha256},
    }
    path = work / RECORD_NAME
    _ = path.write_text(json.dumps(record, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"隔离原件未上传：{installer}\n隔离记录：{path}")


def verify_download(repo: Maven, work: Path, coordinate: str, expected: Digest) -> bool:
    downloaded = work / "readback"
    try:
        if not repo.get(coordinate, downloaded, expected.size):
            return False
        require(digest(downloaded) == expected, f"{coordinate} 匿名回读长度或 SHA-256 不符。")
        return True
    finally:
        downloaded.unlink(missing_ok=True)


def write_pom(work: Path, repo: Maven, artifact: str, version: str, *, seal: str | None = None) -> Path:
    pom = work / f"{artifact}.pom"
    extension = "json" if artifact == "stable-index" else "exe"
    properties = "" if seal is None else (
        f"  <properties><jchtools.release.record-sha256>{seal}</jchtools.release.record-sha256></properties>\n"
    )
    _ = pom.write_text(
        f"""<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{repo.group}</groupId><artifactId>{artifact}</artifactId>
  <version>{version}</version><packaging>{extension}</packaging>
{properties}</project>
""",
        encoding="utf-8",
        newline="\n",
    )
    return pom


def snapshot_metadata(repo: Maven, work: Path, artifact: str, extension: str, updated: str) -> Path:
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
        newline="\n",
    )
    return metadata


def publish_debug(repo: Maven, work: Path) -> None:
    installer = build(work, repo.verify_group, debug=True)
    expected = digest(installer)
    dist = ROOT / "dist" if repo.verify_group is None else ROOT / "dist" / repo.verify_group
    dist.mkdir(parents=True, exist_ok=True)
    installer = installer.rename(dist / installer.name)
    metadata = snapshot_metadata(repo, work, "latest", "exe", datetime.now(UTC).strftime("%Y%m%d%H%M%S"))
    repo.put(DEBUG_FILE.removesuffix(".exe") + ".pom", write_pom(work, repo, "latest", SNAPSHOT))
    repo.put(DEBUG_FILE, installer)
    repo.put(f"latest/{SNAPSHOT}/maven-metadata.xml", metadata)
    require(verify_download(repo, work, DEBUG_FILE, expected), "调试包在匿名地址不可读。")
    print(f"CNB 调试快照已发布并验证：{repo.base}/{DEBUG_FILE}，{expected.size} B，SHA-256 {expected.sha256}")


def previous_identity(index: Index | None) -> str:
    return hashlib.sha256(index.raw).hexdigest() if index is not None else "absent"


def check_current(before: Index | None, candidate: Index, *, retry: bool) -> bool:
    if before is None:
        return False
    require(version_key(before.version) <= version_key(candidate.version), "拒绝回退 CNB 正式索引。")
    if before.version == candidate.version:
        require(before.identifies(candidate), "CNB 同版本的索引指向不同原件，拒绝覆盖。")
        require(retry, "该版本已登记；复核已完成状态须显式续办，不能重复发布。")
        return True
    return False


@dataclass(frozen=True)
class CnbRelease:
    repo: Maven
    work: Path
    journal: Journal

    def send(self, coordinate: str, source: Path, *, immutable: bool, etag: str | None = None) -> None:
        self.journal.event("CNB 上传", "写入前", coordinate=coordinate)
        try:
            self.repo.put(coordinate, source, immutable=immutable, etag=etag)
        except OPERATIONS as error:
            self.journal.event("CNB 上传", "未知：先回读", coordinate=coordinate, error=str(error))
        else:
            self.journal.event("CNB 上传", "请求返回：先回读", coordinate=coordinate)

    def verify(self, coordinate: str, expected: Digest) -> bool:
        return verify_download(self.repo, self.work, coordinate, expected)

    def ensure_file(self, coordinate: str, source: Path) -> None:
        expected = digest(source)
        if not self.verify(coordinate, expected):
            self.send(coordinate, source, immutable=True)
            require(self.verify(coordinate, expected), f"{coordinate} 尚不可读；用同一原件续办。")
        self.journal.event("CNB 文件", "已匿名核对", coordinate=coordinate, sha256=expected.sha256, size=expected.size)

    def preflight(self, version: str) -> str:
        key = version_key(version)
        before = read_index(self.repo, self.work)
        require(before is None or key > version_key(before.version), "CNB 正式版本已登记或回退，取消构建。")
        coordinate = release_file(version)
        for location in (coordinate.removesuffix(".exe") + ".pom", coordinate):
            require(not self.repo.exists(location), f"CNB 正式坐标已占用，取消构建：{location}。")
        identity = previous_identity(before)
        self.journal.event("CNB 正式预检", "已核对", version=version, previous_index=identity,
                           previous_version=before.version if before else None)
        return identity

    def installer(self, record: Record, installer: Path, *, retry: bool, allow_upload: bool) -> None:
        coordinate = release_file(record.version)
        present = self.verify(coordinate, record.expected)
        require(not present or retry, "该正式安装包已存在；使用同一记录与原件显式续办或修复。")
        require(present or allow_upload, "找不到已登记的 CNB 原件；索引修复禁止重传安装包。")
        pom_coordinate = coordinate.removesuffix(".exe") + ".pom"
        pom = write_pom(self.work, self.repo, "installer", record.version, seal=record.seal)
        expected_pom = digest(pom)
        pom_present = self.verify(pom_coordinate, expected_pom)
        require(not present or pom_present, "远端 CNB 原件缺少所属记录的 POM。")
        require(not pom_present or retry, "该正式版本已写入 POM；须显式续办同一原件。")
        if not present:
            if not pom_present:
                self.send(pom_coordinate, pom, immutable=True)
                require(self.verify(pom_coordinate, expected_pom), "CNB 原件的 POM 上传未确认；使用同一记录续办。")
            record.verify_installer(installer)
            self.send(coordinate, installer, immutable=True)
            require(self.verify(coordinate, record.expected), "CNB 原件上传未确认；用同一原件续办。")
        self.journal.event("CNB POM", "已匿名核对", coordinate=pom_coordinate, size=expected_pom.size,
                           sha256=expected_pom.sha256)
        self.journal.event("CNB 原件", "已匿名核对", coordinate=coordinate, size=record.expected.size,
                           sha256=record.expected.sha256)

    def advance(self, before: Index | None, candidate: Index) -> None:
        if before is None:
            # 注册固定 Maven 快照，JSON 内容最后写；失败恢复不回写旧索引。
            self.ensure_file(INDEX_FILE.removesuffix(".json") + ".pom",
                             write_pom(self.work, self.repo, "stable-index", SNAPSHOT))
            self.ensure_file(f"stable-index/{SNAPSHOT}/maven-metadata.xml",
                             snapshot_metadata(self.repo, self.work, "stable-index", "json", STAMP.replace(".", "")))
        require(read_index(self.repo, self.work) == before, "CNB 前序索引在发布期间发生变化，已停止写入。")
        path = self.work / "stable-index.json"
        _ = path.write_bytes(candidate.raw)
        self.send(INDEX_FILE, path, immutable=before is None, etag=before.etag if before else None)
        current = read_index(self.repo, self.work)
        if current is None or not current.identifies(candidate):
            self.journal.event("CNB 正式索引", "未确认；保留当前远端指向",
                               observed_version=current.version if current else None)
            message = "CNB 索引未指向本原件；用同一记录先回读再续办，绝不回滚远端。"
            raise RuntimeError(message)
        require(current.raw == candidate.raw, "CNB 索引回读字节与本次提交不同。")

    def publish(self, record: Record, installer: Path, *, retry: bool, repair: bool) -> None:
        before = read_index(self.repo, self.work)
        candidate = Index.candidate(record.version, record.expected)
        indexed = check_current(before, candidate, retry=retry)
        if self.repo.verify_group is None and not indexed:
            require(previous_identity(before) == record.cnb_previous_index,
                    "CNB 前序索引与本轮原记录不同；停止发布，不覆盖当前指向。")
        self.journal.event("CNB 前序索引", "已匿名核对", observed_version=before.version if before else None,
                           candidate=record.version, repair=repair, resume=retry)
        self.installer(record, installer, retry=retry, allow_upload=not (repair or indexed))
        if not indexed:
            self.advance(before, candidate)
        final_index = read_index(self.repo, self.work)
        require(final_index is not None and final_index.identifies(candidate), "CNB 索引已变化，不能报告发布完成。")
        index_url = f"{self.repo.base}/{INDEX_FILE}"
        self.journal.event("CNB 正式索引", "已匿名核对", version=record.version, url=index_url)
        if self.repo.verify_group is None:
            self.journal.event("CNB 正式发布", "已完成并匿名核对", version=record.version,
                               size=record.expected.size, sha256=record.expected.sha256, index=index_url)
        else:
            self.journal.event("隔离联调", "CNB 索引及原件已核对；未操作正式指向", group=self.repo.verify_group)


@contextmanager
def publish_lock(group: str) -> Generator[None]:
    # 放在机器级目录：不同工作树也不能同时写同一个发布组。
    directory = Path(os.environ["PROGRAMDATA"]) / "JchTools" / "publisher"
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / f"cnb-{group}.lock").open("a+b") as stream:
        _ = stream.seek(0)
        try:
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError as error:
            message = f"{group} 已有发布任务或独占不可确认，请串行操作。"
            raise RuntimeError(message) from error
        yield


class Arguments(argparse.Namespace):
    release: bool = False
    prepare_verification: bool = False
    verify_group: str | None = None
    installer: Path | None = None
    record: Path | None = None
    repair_index: Path | None = None
    resume: bool = False


def parse_arguments() -> Arguments:
    parser = argparse.ArgumentParser(description="发布并匿名验证 CNB Windows 安装包。", allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group()
    _ = mode.add_argument("--release", action="store_true", help="本机正式构建并发布；原件参数用于续办或仅修复索引")
    _ = mode.add_argument("--prepare-verification", action="store_true", help="仅生成隔离组使用的原件和记录")
    _ = parser.add_argument("--verify-group", help="隔离验证组 verify<8 到 32 位小写十六进制>；不写生产组")
    installer = parser.add_mutually_exclusive_group()
    _ = installer.add_argument("--installer", type=Path, help="指定续办或隔离联调的原安装包")
    _ = installer.add_argument("--repair-index", type=Path, help="指定已上传原件，只推进索引，不重传")
    _ = parser.add_argument("--record", type=Path, help="指定原件所在运行的 release-record.json")
    _ = parser.add_argument("--resume", action="store_true", help="用同一原件续办缺失阶段")
    args = parser.parse_args(namespace=Arguments())
    if args.verify_group is not None and not VERIFY_GROUP.fullmatch(args.verify_group):
        parser.error("--verify-group 必须是 verify<8 到 32 位小写十六进制>")
    if args.prepare_verification and args.verify_group is None:
        parser.error("--prepare-verification 必须指定 --verify-group")
    source = args.installer or args.repair_index
    supplied = args.record is not None or source is not None or args.resume
    if not args.release and supplied:
        parser.error("--record、--installer、--resume 和 --repair-index 仅用于 --release")
    if args.release and (supplied or args.verify_group is not None):
        if args.record is None or source is None:
            parser.error("续办、索引修复或发布隔离原件须指定 --record，以及 --installer 或 --repair-index")
        if args.verify_group is None and args.installer is not None and not args.resume:
            parser.error("正式续办须用 --resume；新建正式发布只用 --release")
    return args


def run_release(args: Arguments, work: Path, journal: Journal) -> None:
    with publish_lock(group_id(args.verify_group)):
        installer = args.installer or args.repair_index
        if args.record is not None:
            if installer is None:
                message = "没有提供原安装包。"
                raise RuntimeError(message)
            record = load_record(args.record, installer, args.verify_group, local_cnb=args.verify_group is None)
            record_path = args.record
        else:
            record = None
            record_path = work / "original" / RECORD_NAME
        repo = Maven(args.verify_group, credentials(), journal)
        release = CnbRelease(repo, work / "scratch", journal)
        if record is None:
            version = app_version()
            before = release.preflight(version)
            reject_retained_original(work.parent, version)
            journal.event("正式构建", "开始", version=version, record=str(record_path))
            record, installer = build_official(record_path.parent, version, before)
        if installer is None:
            message = "没有提供原安装包。"
            raise RuntimeError(message)
        journal.identify(record)
        journal.event("原件留存", "已核对", installer=str(installer.resolve()), record=str(record_path.resolve()))
        repair = args.repair_index is not None
        release.publish(record, installer, retry=args.resume or repair, repair=repair)


def main() -> None:
    args = parse_arguments()
    if args.prepare_verification and args.verify_group is not None:
        prepare_verification(args.verify_group)
        return
    work = ROOT / ".tmp" / f"cnb-delivery-{uuid.uuid4().hex}"
    work.mkdir(parents=True)
    journal = Journal(work / "delivery.jsonl")
    journal.event("发布尝试", "开始", group=args.verify_group or "正式仓库", journal=str(journal.path))
    if args.release:
        journal.event("CNB 正式索引", "未确认")
        journal.event("CNB 原件", "未确认")
    scratch = work / "scratch"
    scratch.mkdir()
    try:
        if args.release:
            run_release(args, work, journal)
        else:
            repo = Maven(args.verify_group, credentials(), journal)
            with publish_lock(repo.group):
                publish_debug(repo, scratch)
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        journal.event("发布尝试", "未完成；已写入状态以远端回读为准", error=str(error))
        raise
    finally:
        # 模型文件的完整路径可能超过 Windows 默认的 260 字符限制。
        shutil.rmtree("\\\\?\\" + str(scratch))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"CNB 发布未完成：{error}")
