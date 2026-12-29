"""发布 CNB 调试快照，或确认同版原件后推进正式索引."""

from __future__ import annotations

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
import tomllib
import uuid
from concurrent.futures import ThreadPoolExecutor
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
from scripts.release_evidence import SummaryError, confirm_delivery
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
SENDER_ARTIFACT = "jchsend-centos7-x86_64"
SENDER_NAME = "jchsend"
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


def sender_file(version: str) -> str:
    return f"{SENDER_ARTIFACT}/{version}/{SENDER_ARTIFACT}-{version}.bin"


def verify_sender_elf(elf: str) -> None:
    require(re.search(r"^  Class:\s+ELF64$", elf, re.MULTILINE)
            and re.search(r"^  Machine:\s+Advanced Micro Devices X86-64$", elf, re.MULTILINE),
            "jchsend 不是 Linux x86_64 ELF。")
    libraries = set(re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", elf))
    require(libraries == {"libc.so.6", "libX11.so.6"}, f"jchsend 存在未预期的直接依赖：{sorted(libraries)}。")
    versions = set(re.findall(r"\bGLIBC_[\w.]+", elf))
    require(versions and all(re.fullmatch(r"GLIBC_2\.[0-9]+(?:\.[0-9]+)?", tag)
                             and tuple(map(int, tag[6:].split("."))) <= (2, 17, 0) for tag in versions)
            and "(RELR)" not in elf,
            f"jchsend 不兼容 CentOS 7 的 glibc 2.17：{sorted(versions)}。")


def build_sender(work: Path, commit: str, journal: Journal) -> Digest:
    environment = child_environment()
    git, wsl = executable("git"), executable("wsl.exe")
    journal.event("CentOS 7 构建", "开始", commit=commit, cwd=str(work), git=git, wsl=wsl)
    _ = subprocess.run(
        [git, "archive", "--format=tar", f"--output={work / 'jchsend-source.tar'}", commit, "tools/jchsend"],
        cwd=ROOT, env=environment, check=True, timeout=30,
    )
    result = subprocess.run(
        [wsl, "--cd", str(work), "--exec", "sh", "-c",
         'set -eu; export LC_ALL=C; unset CC; tar -xf jchsend-source.tar; '
         'sh tools/jchsend/build.sh jchsend; readelf -W -h -d -V jchsend'],
        env=environment, stdout=subprocess.PIPE, encoding="utf-8", errors="replace", check=True, timeout=120,
    )
    verify_sender_elf(result.stdout)
    expected = digest(work / SENDER_NAME)
    journal.event("CentOS 7 构建", "已核对 ELF 与 glibc", commit=commit, exit_code=result.returncode,
                  size=expected.size, sha256=expected.sha256)
    return expected


def retained_sender(record_path: Path) -> Digest | None:
    data = mapping(parse_json(record_path.read_text(encoding="utf-8-sig")))
    if "jchsend" not in data:
        return None
    sender = mapping(data["jchsend"])
    expected = Digest.parse(sender.get("size_bytes"), sender.get("sha256"))
    require(digest(record_path.with_name(SENDER_NAME)) == expected, "jchsend 原件的长度或 SHA-256 与发布记录不符。")
    return expected


def build_official(
    original: Path, version: str, before: str, journal: Journal, *, include_linux: bool,
) -> tuple[Record, Path, Digest | None]:
    work = original.parent / "scratch"
    staging = work / original.name
    commit = subprocess.check_output(
        [executable("git"), "rev-parse", "--verify", "HEAD^{commit}"],
        cwd=ROOT, env=child_environment(), encoding="ascii", timeout=30,
    ).strip()
    sender = build_sender(work, commit, journal) if include_linux else None
    if sender is None:
        journal.event("CentOS 7 构建", "NOT RUN", reason="未指定 --include-linux")
    invoke_package(staging, ["-CnbOfficial", "-ExpectedVersion", version, "-CnbPreviousIndex", before])
    path = staging / RECORD_NAME
    data = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
    suffix = text(data.get("suffix"))
    require(suffix_version(suffix) == version and data.get("commit") == commit
            and data.get("cnb_previous_index") == before, "本轮正式记录与版本、源码提交或前序不一致。")
    installer = staging / f"{INSTALLER_PREFIX}{suffix}.exe"
    require({file.name for file in staging.iterdir()} == {RECORD_NAME, installer.name},
            "本轮 Windows 输出不是唯一 EXE 和记录。")
    if sender is not None:
        _ = (work / SENDER_NAME).rename(staging / SENDER_NAME)
        data["jchsend"] = {"size_bytes": sender.size, "sha256": sender.sha256}
        _ = path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    record = load_record(path, installer, local_cnb=True)
    # 原件和记录一次移入留存目录，避免中断留下缺件的目录。
    _ = staging.rename(original)
    return record, original / installer.name, sender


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


def write_pom(
    work: Path, repo: Maven, artifact: str, version: str, *, extension: str = "exe", seal: str | None = None,
) -> Path:
    pom = work / f"{artifact}.pom"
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
    print(f"CNB 调试快照已上传：{repo.base}/{DEBUG_FILE}，本地 {expected.size} B，SHA-256 {expected.sha256}")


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
            self.journal.event("CNB 上传", "未确认，保留原件供续办", coordinate=coordinate, error=str(error))
            raise
        self.journal.event("CNB 上传", "服务器已确认", coordinate=coordinate)

    def matches_metadata(self, coordinate: str, source: Path) -> bool:
        # 续办只读小型元数据。POM 中的发布记录摘要绑定本地原件，不下载 EXE。
        path = self.work / "remote-metadata"
        if not self.repo.get(coordinate, path, source.stat().st_size):
            return False
        require(path.read_bytes() == source.read_bytes(), f"{coordinate} 与本次原件记录不符。")
        return True

    def ensure_file(self, coordinate: str, source: Path) -> None:
        if not self.matches_metadata(coordinate, source):
            self.send(coordinate, source, immutable=True)

    def preflight(self, version: str, *, include_linux: bool) -> str:
        key = version_key(version)
        before = read_index(self.repo, self.work)
        require(before is None or key > version_key(before.version), "CNB 正式版本已登记或回退，取消构建。")
        artifacts = (release_file(version), sender_file(version)) if include_linux else (release_file(version),)
        locations = tuple(path for coordinate in artifacts for path in (coordinate.rsplit(".", 1)[0] + ".pom", coordinate))
        with ThreadPoolExecutor(max_workers=len(locations)) as pool:
            for location, present in zip(locations, pool.map(self.repo.exists, locations), strict=True):
                require(not present, f"CNB 正式坐标已占用，取消构建：{location}。")
        identity = previous_identity(before)
        self.journal.event("CNB 正式预检", "已核对", version=version, previous_index=identity,
                           previous_version=before.version if before else None)
        return identity

    def artifact(
        self, record: Record, coordinate: str, source: Path, expected: Digest, *, retry: bool, allow_upload: bool,
    ) -> None:
        artifact = coordinate.split("/", 1)[0]
        stem, extension = coordinate.rsplit(".", 1)
        pom_coordinate = stem + ".pom"
        pom = write_pom(self.work, self.repo, artifact, record.version, extension=extension, seal=record.seal)
        # 新正式发布已在持锁预检中确认坐标为空；不可覆盖上传防止其后被抢占。
        inspect = retry or self.repo.verify_group is not None
        present = inspect and self.repo.exists(coordinate)
        require(not present or retry, f"{coordinate} 已存在；使用同一记录与原件显式续办或修复。")
        require(present or allow_upload, f"找不到 {coordinate}，索引修复禁止重传。")
        pom_present = inspect and self.matches_metadata(pom_coordinate, pom)
        require(not present or pom_present, f"{coordinate} 缺少所属记录的 POM。")
        require(not pom_present or retry, f"{pom_coordinate} 已存在；须显式续办同一原件。")
        if not present:
            if not pom_present:
                self.send(pom_coordinate, pom, immutable=True)
            self.send(coordinate, source, immutable=True)
        if artifact == SENDER_ARTIFACT:
            path = self.work / "sender-readback"
            require(self.repo.get(coordinate, path, expected.size) and digest(path) == expected,
                    f"{coordinate} 匿名回读的长度或 SHA-256 与本次原件不符。")
            state = "已匿名回读并核对"
        else:
            state = "已确认存在，记录匹配" if present else "上传成功"
        self.journal.event("CNB 原件", state, coordinate=coordinate, local_size=expected.size,
                           local_sha256=expected.sha256)

    def advance(self, before: Index | None, candidate: Index) -> None:
        if before is None:
            # 注册固定 Maven 快照，JSON 内容最后写；失败恢复不回写旧索引。
            self.ensure_file(INDEX_FILE.removesuffix(".json") + ".pom",
                             write_pom(self.work, self.repo, "stable-index", SNAPSHOT, extension="json"))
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

    def publish(
        self, record: Record, installer: Path, record_path: Path, sender: Digest | None, *, retry: bool, repair: bool,
    ) -> None:
        before = read_index(self.repo, self.work)
        candidate = Index.candidate(record.version, record.expected)
        indexed = check_current(before, candidate, retry=retry)
        if self.repo.verify_group is None and not indexed:
            require(previous_identity(before) == record.cnb_previous_index,
                    "CNB 前序索引与本轮原记录不同；停止发布，不覆盖当前指向。")
        self.journal.event("CNB 前序索引", "已匿名核对", observed_version=before.version if before else None,
                           candidate=record.version, repair=repair, resume=retry)
        allow_upload = not (repair or indexed)
        self.artifact(record, release_file(record.version), installer, record.expected, retry=retry, allow_upload=allow_upload)
        if sender is not None:
            self.artifact(record, sender_file(record.version), record_path.with_name(SENDER_NAME), sender,
                          retry=retry, allow_upload=allow_upload)
        if not indexed:
            self.advance(before, candidate)
        index_url = f"{self.repo.base}/{INDEX_FILE}"
        self.journal.event("CNB 正式索引", "已匿名核对", version=record.version, url=index_url)
        if self.repo.verify_group is None:
            downloads = {"installer": f"{self.repo.base}/{release_file(record.version)}"}
            if sender is not None:
                downloads["jchsend"] = f"{self.repo.base}/{sender_file(record.version)}"
            result = "上传及索引已确认，未回下载 EXE"
            self.journal.event("CNB 正式发布", result, version=record.version, size=record.expected.size,
                               sha256=record.expected.sha256, index=index_url, downloads=downloads)
            confirm_delivery(self.journal, record, "cnb", result, index_url)
        else:
            self.journal.event("隔离联调", "CNB 上传与索引已确认；未操作正式指向", group=self.repo.verify_group)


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
    include_linux: bool = False
    prepare_verification: bool = False
    verify_group: str | None = None
    installer: Path | None = None
    record: Path | None = None
    repair_index: Path | None = None
    resume: bool = False


def parse_arguments() -> Arguments:
    parser = argparse.ArgumentParser(description="发布 CNB Windows 安装包；默认不编译 Linux 发送端。", allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group()
    _ = mode.add_argument("--release", action="store_true", help="本机正式构建并发布；原件参数用于续办或仅修复索引")
    _ = mode.add_argument("--prepare-verification", action="store_true", help="仅生成隔离组使用的原件和记录")
    _ = parser.add_argument("--include-linux", action="store_true", help="仅用于新正式发布，同时编译并发布 CentOS 7 发送端")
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
    if args.include_linux and (not args.release or supplied or args.verify_group is not None):
        parser.error("--include-linux 仅用于新的 CNB 正式发布：--release --include-linux")
    if not args.release and supplied:
        parser.error("--record、--installer、--resume 和 --repair-index 仅用于 --release")
    if args.release and (supplied or args.verify_group is not None):
        if args.record is None or source is None:
            parser.error("续办、索引修复或发布隔离原件须指定 --record，以及 --installer 或 --repair-index")
        if args.verify_group is None and args.installer is not None and not args.resume:
            parser.error("正式续办须用 --resume；新建正式发布不指定原件")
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
            sender = retained_sender(record_path) if args.verify_group is None else None
        else:
            record = None
            record_path = work / "original" / RECORD_NAME
            sender = None
        repo = Maven(args.verify_group, credentials(), journal)
        release = CnbRelease(repo, work / "scratch", journal)
        if record is None:
            version = app_version()
            before = release.preflight(version, include_linux=args.include_linux)
            reject_retained_original(work.parent, version)
            journal.event("正式构建", "开始", version=version, record=str(record_path), include_linux=args.include_linux)
            record, installer, sender = build_official(
                record_path.parent, version, before, journal, include_linux=args.include_linux,
            )
        if installer is None:
            message = "没有提供原安装包。"
            raise RuntimeError(message)
        journal.identify(record)
        journal.event("原件留存", "已核对", installer=str(installer.resolve()), record=str(record_path.resolve()))
        repair = args.repair_index is not None
        release.publish(record, installer, record_path, sender, retry=args.resume or repair, repair=repair)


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
    except SummaryError as error:
        sys.exit(str(error))
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"CNB 发布未完成：{error}")
