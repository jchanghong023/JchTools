"""正式发布原件、身份与状态记录的公共合同."""

from __future__ import annotations

import hashlib
import json
import os
import re
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, TypeIs

if TYPE_CHECKING:
    from collections.abc import Callable


ROOT = Path(__file__).resolve().parents[1]
REPOSITORY = "jchanghong023/JchTools"
XBERG_SOURCE = "https://api.github.com/repos/jchanghong023/xberg/releases/latest"
RECORD_NAME = "release-record.json"
INSTALLER_PREFIX = "秒启工具箱-安装版-x64-"
VERIFY_GROUP = re.compile(r"verify[0-9a-f]{8,32}")
VERSION_PATTERN = re.compile(r"(0|[1-9][0-9]{0,9})\.(0|[1-9][0-9]{0,9})\.(0|[1-9][0-9]{0,9})")
SUFFIX = re.compile(r"([0-9]+\.[0-9]+(?:\.[0-9]+)?)-([0-9]{8}-[0-9]{6})")
SHA256_PATTERN = re.compile(r"[0-9a-f]{64}")
COMMIT = re.compile(r"[0-9a-f]{40}")
RELEASE_ID = re.compile(r"[0-9a-f]{32}")
CNB_LOCAL_ORIGIN = "cnb-local"
GITHUB_LOCAL_ORIGIN = "github-local"
GITHUB_IDENTITY_FIELDS = ("repository", "github_release_id", "github_previous", "supersede")
CNB_IDENTITY_FIELDS = ("release_id", "cnb_previous_index")
LEGACY_FIELDS = frozenset(("workflow_ref", "run_id", "run_attempt", "workflow_run", "workflow_attempt"))
TARGET = "x86_64-pc-windows-msvc"
MAX_VERSION_PART = 0xFFFFFFFF
parse_json: Callable[[str | bytes], object] = json.loads


def object_map(value: object) -> TypeIs[dict[str, object]]:
    return isinstance(value, dict)


def object_list(value: object) -> TypeIs[list[object]]:
    return isinstance(value, list)


def require(condition: object, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def mapping(value: object) -> dict[str, object]:
    if not object_map(value):
        message = "发布记录或服务器返回数据不是 JSON 对象。"
        raise TypeError(message)
    return value


def sequence(value: object) -> list[object]:
    if not object_list(value):
        message = "服务器返回的数据不是 JSON 数组。"
        raise TypeError(message)
    return value


def text(value: object) -> str:
    if not isinstance(value, str) or not value.strip():
        message = "发布记录或服务器返回数据缺少字符串字段。"
        raise TypeError(message)
    return value


def number(value: object) -> int:
    if not isinstance(value, int) or isinstance(value, bool):
        message = "发布记录或服务器返回数据缺少整数字段。"
        raise TypeError(message)
    return value


def version_key(version: str) -> tuple[int, int, int]:
    match = VERSION_PATTERN.fullmatch(version)
    if match is not None:
        major, minor, patch = (int(part) for part in match.groups())
        if max(major, minor, patch) <= MAX_VERSION_PART:
            return major, minor, patch
    message = f"必须使用完整三段数字正式版本号：{version!r}。"
    raise RuntimeError(message)


def suffix_version(suffix: str) -> str:
    match = SUFFIX.fullmatch(suffix)
    if match is None:
        message = "安装包后缀缺少显示版本或 UTC 时间戳。"
        raise RuntimeError(message)
    display, stamp = match.groups()
    _ = datetime.strptime(stamp, "%Y%m%d-%H%M%S").replace(tzinfo=UTC)
    version = f"{display}.0" if display.count(".") == 1 else display
    _ = version_key(version)
    require(display == version.removesuffix(".0"), "显示版本只允许省略为零的末位补丁号。")
    return version


@dataclass(frozen=True)
class Digest:
    size: int
    sha256: str

    @classmethod
    def parse(cls, size: object, sha256: object) -> Digest:
        result = cls(number(size), text(sha256))
        require(result.size > 0 and SHA256_PATTERN.fullmatch(result.sha256), "记录中的大小或 SHA-256 无效。")
        return result


def digest(path: Path) -> Digest:
    with path.open("rb") as stream:
        return Digest(os.fstat(stream.fileno()).st_size, hashlib.file_digest(stream, "sha256").hexdigest())


@dataclass(frozen=True)
class Record:
    seal: str
    version: str
    suffix: str
    installer: str
    expected: Digest
    commit: str
    github_release_id: str = ""
    github_previous: str = ""
    supersede: str = ""
    release_id: str = ""
    cnb_previous_index: str = ""

    @property
    def tag(self) -> str:
        return f"v{self.suffix}"

    @property
    def title(self) -> str:
        return f"秒启工具箱 {self.suffix}"

    def identity(self) -> dict[str, object]:
        source = {"release_id": self.release_id} if self.release_id else {"github_release_id": self.github_release_id}
        return {
            "version": self.version,
            "commit": self.commit,
            "installer": self.installer,
            "record_sha256": self.seal,
            "size": self.expected.size,
            "sha256": self.expected.sha256,
            **source,
        }

    def verify_installer(self, installer: Path) -> None:
        require(installer.name == self.installer, f"原件文件名不符，预期 {self.installer}。")
        require(digest(installer) == self.expected, "原安装包的长度或 SHA-256 与发布记录不符。")


def fresh_windows_output(directory: Path, version: str) -> tuple[Path, Path, dict[str, object]]:
    """核对本轮 Windows 输出；渠道补齐记录后仍须用 load_record 核验原件并封存摘要."""
    path = directory / RECORD_NAME
    data = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
    suffix = text(data.get("suffix"))
    require(suffix_version(suffix) == version, "产物与预检版本不一致。")
    installer = directory / f"{INSTALLER_PREFIX}{suffix}.exe"
    require(
        {file.name for file in directory.iterdir()} == {RECORD_NAME, installer.name},
        "本轮 Windows 输出不是唯一 EXE 和记录。",
    )
    return path, installer, data


def load_record(path: Path, installer: Path, group: str | None = None, *, local_cnb: bool = False) -> Record:
    raw = path.read_bytes()
    data = mapping(parse_json(raw.decode("utf-8-sig")))
    package = mapping(data.get("installer"))
    suffix = text(data.get("suffix"))
    version = text(data.get("version"))
    name = text(package.get("name"))
    require(number(data.get("schema_version")) == 1, "不支持的发布记录格式。")
    require(suffix_version(suffix) == version, "完整版本与显示后缀不一致。")
    require(name == f"{INSTALLER_PREFIX}{suffix}.exe", "记录中的原件文件名不符。")
    require(data.get("configuration") == "Release" and data.get("perf_tracing") is False, "不是 Release 原件。")
    require(data.get("target") == TARGET, "原件并非 Windows x64 MSVC 目标。")
    require(LEGACY_FIELDS.isdisjoint(data), "不接受旧工作流运行记录。")
    commit = github_id = previous = supersede = release_id = previous_index = ""
    if local_cnb:
        require(group is None, "CNB 本机正式记录不能用于隔离发布。")
        commit, release_id, previous_index = validate_cnb_official(data)
    elif group is None:
        commit, github_id, previous, supersede = validate_official(data, version)
    else:
        require(
            data.get("verify_group") == group
            and not any(key in data for key in ("origin", *CNB_IDENTITY_FIELDS, *GITHUB_IDENTITY_FIELDS)),
            "隔离组不符；禁止混用正式和隔离记录。",
        )
    record = Record(
        hashlib.sha256(raw).hexdigest(),
        version,
        suffix,
        name,
        Digest.parse(package.get("size_bytes"), package.get("sha256")),
        commit,
        github_release_id=github_id,
        github_previous=previous,
        supersede=supersede,
        release_id=release_id,
        cnb_previous_index=previous_index,
    )
    record.verify_installer(installer)
    return record


def validate_official(data: dict[str, object], version: str) -> tuple[str, str, str, str]:
    require(
        data.get("origin") == GITHUB_LOCAL_ORIGIN
        and data.get("repository") == REPOSITORY
        and "verify_group" not in data
        and not any(key in data for key in CNB_IDENTITY_FIELDS),
        "不是本仓 GitHub 本机正式发布记录。",
    )
    github_id = text(data.get("github_release_id"))
    require(RELEASE_ID.fullmatch(github_id), "GitHub 本机发布身份无效。")
    previous = text(data.get("github_previous"))
    require(SHA256_PATTERN.fullmatch(previous), "GitHub 前序快照摘要无效。")
    supersede = "" if data.get("supersede") == "" else text(data.get("supersede"))
    if supersede.startswith("v"):
        require(version_key(suffix_version(supersede[1:])) < version_key(version), "只能替代较低版本的草稿。")
    elif supersede:
        require(RELEASE_ID.fullmatch(supersede) and supersede != github_id, "被替代的 GitHub 本机身份无效。")
    return validate_formal_build(data), github_id, previous, supersede


def validate_cnb_official(data: dict[str, object]) -> tuple[str, str, str]:
    require(
        data.get("origin") == CNB_LOCAL_ORIGIN
        and "verify_group" not in data
        and not any(key in data for key in GITHUB_IDENTITY_FIELDS),
        "不是 CNB 本机正式发布记录。",
    )
    release_id = text(data.get("release_id"))
    require(RELEASE_ID.fullmatch(release_id), "CNB 本机发布身份无效。")
    previous_index = text(data.get("cnb_previous_index"))
    require(previous_index == "absent" or SHA256_PATTERN.fullmatch(previous_index), "CNB 前序索引身份无效。")
    commit = validate_formal_build(data)
    return commit, release_id, previous_index


def validate_formal_build(data: dict[str, object]) -> str:
    commit = text(data.get("commit"))
    require(COMMIT.fullmatch(commit), "记录中的提交不是完整提交 SHA。")
    toolchain = mapping(data.get("toolchain"))
    for key in ("rustc", "cargo", "slint", "vs", "windows_sdk", "powershell", "python", "iscc"):
        _ = text(toolchain.get(key))
    xberg = mapping(data.get("xberg"))
    require(xberg.get("source") == XBERG_SOURCE and xberg.get("selection") == "online-latest", "Xberg 来源未在线确认。")
    _ = text(xberg.get("tag"))
    for key in ("manifest_sha256", "lock_sha256"):
        require(SHA256_PATTERN.fullmatch(text(xberg.get(key))), f"Xberg {key} 记录不完整。")
    verification = mapping(data.get("verification"))
    require(verification.get("build") == "PASS", "发布记录未确认正式构建完成。")
    for key in ("ut", "static_check", "delivery"):
        require(verification.get(key) == "NOT VERIFIED", f"正式构建不认领 {key} 证据。")
    return commit


@dataclass(frozen=True)
class Journal:
    path: Path

    def event(self, stage: str, state: str, **evidence: object) -> None:
        entry = {"utc": datetime.now(UTC).isoformat(), "stage": stage, "state": state, **evidence}
        line = json.dumps(entry, ensure_ascii=False)
        with self.path.open("a", encoding="utf-8") as stream:
            _ = stream.write(f"{line}\n")
        print(line, flush=True)

    def entries(self) -> list[dict[str, object]]:
        with self.path.open(encoding="utf-8-sig") as stream:
            return [mapping(parse_json(line)) for line in stream if line.strip()]

    def identify(self, record: Record) -> None:
        self.event("原件", "已核对", **record.identity())
