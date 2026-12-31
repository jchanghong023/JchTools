"""由本机正式原件创建、核对或续办 GitHub 发布."""

from __future__ import annotations

import hashlib
import json
import re
import subprocess
import time
from contextlib import contextmanager
from typing import TYPE_CHECKING
from urllib.parse import quote

from scripts.release_evidence import confirm_delivery
from scripts.release_local import child_environment, executable
from scripts.release_record import (
    RELEASE_ID,
    REPOSITORY,
    ROOT,
    SUFFIX,
    VERSION_PATTERN,
    XBERG_SOURCE,
    mapping,
    number,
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
    from pathlib import Path

    from scripts.release_record import Journal, Record


API = f"repos/{REPOSITORY}"
SUMS = "SHA256SUMS.txt"
SEAL_PREFIX = "<!-- jchtools-release-record-sha256:"
MANAGED_MARKER = re.compile(rf"{SEAL_PREFIX}[0-9a-f]{{64}};github_release_id=({RELEASE_ID.pattern}) -->")
ASSET_NAME = re.compile(r"[0-9A-Za-z_\u4e00-\u9fff.-]+\.exe")
GITHUB_AUTH = frozenset({"GH_TOKEN", "GITHUB_TOKEN"})
OPERATIONS = (OSError, RuntimeError, subprocess.SubprocessError)
HTTP_RESPONSE_PARTS = 2
READBACK_DELAYS = (0, 1, 2, 3)
READBACK_TIMEOUT = 8


def tag_version(name: str) -> str | None:
    tag = name.removeprefix("v")
    if SUFFIX.fullmatch(tag):
        return suffix_version(tag)
    return tag if VERSION_PATTERN.fullmatch(tag) else None


def marker(record: Record) -> str:
    return f"{SEAL_PREFIX}{record.seal};github_release_id={record.github_release_id} -->"


def draft_marker(release: dict[str, object]) -> re.Match[str]:
    lines = [line for line in text(release.get("body")).splitlines() if line.startswith(SEAL_PREFIX)]
    match = MANAGED_MARKER.fullmatch(lines[0]) if len(lines) == 1 else None
    if match is None or release.get("draft") is not True or release.get("prerelease") is not False:
        message = "GitHub 草稿没有唯一的本机正式发布身份，拒绝替代。"
        raise RuntimeError(message)
    return match


def draft_identity(gh: GitHub, tag: str) -> str:
    matches = [item for item in gh.releases() if item.get("tag_name") == tag]
    require(len(matches) == 1, "未找到唯一对应的 GitHub 草稿。")
    return draft_marker(matches[0])[1]


@contextmanager
def timed(journal: Journal, stage: str) -> Generator[None]:
    start = time.monotonic()
    try:
        yield
    finally:
        journal.event(stage, "耗时", seconds=round(time.monotonic() - start, 3))


class GitHubLoginRequired(RuntimeError):
    """gh 未登录或登录已失效，不等同于 GitHub 服务或校验失败。"""


class GitHub:
    def __init__(self, journal: Journal) -> None:
        self.gh: str = executable("gh")
        self.journal: Journal = journal
        self._base_env: dict[str, str] = child_environment(keep=GITHUB_AUTH)
        for key in ("GH_DEBUG", "DEBUG"):
            _ = self._base_env.pop(key, None)
        self._base_env.update(GH_HOST="github.com", GH_PROMPT_DISABLED="1", GH_NO_UPDATE_NOTIFIER="1")

    def run(self, *args: str, timeout: int | None = None) -> subprocess.CompletedProcess[bytes]:
        env = https_environment("https://api.github.com", self._base_env)
        if timeout is None:
            timeout = 1800 if args[:2] == ("release", "upload") else 120
        return subprocess.run([self.gh, *args], capture_output=True, env=env, check=False, timeout=timeout)

    def check_repository(self, commit: str) -> None:
        repository = mapping(self.api(API))
        require(repository.get("full_name") == REPOSITORY and mapping(repository.get("permissions")).get("push") is True
                and not repository.get("archived") and not repository.get("disabled"),
                "GitHub 目标仓库或写权限不符，请检查 gh 登录身份。")
        if commit:
            branch = quote(text(repository.get("default_branch")), safe="")
            head = mapping(self.api(f"{API}/commits/{branch}"))
            require(head.get("sha") == commit, "本机 HEAD 与 GitHub 默认分支最新提交不一致。")

    def api(self, endpoint: str, *, optional: bool = False,
            timeout: int | None = None) -> dict[str, object] | None:
        result = self.run("api", "--include", endpoint, "-H", "Cache-Control: no-cache", timeout=timeout)
        split = re.split(rb"\r?\n\r?\n", result.stdout, maxsplit=1)
        status = re.match(rb"HTTP/\S+ ([0-9]{3})", split[0])
        self.journal.event("GitHub API", "返回", endpoint=endpoint, exit_code=result.returncode,
                           http=status[1].decode() if status else "未知")
        if result.returncode == 4 or (status and status[1] == b"401"):
            raise GitHubLoginRequired("gh 未登录或授权已失效，请检查 gh auth status。")
        if optional and status and status[1] == b"404":
            return None
        require(result.returncode == 0 and len(split) == HTTP_RESPONSE_PARTS, f"GitHub 无法读取 {endpoint}。")
        return mapping(parse_json(split[1]))

    def dependency_metadata_with_git_login(self) -> bytes | None:
        """仅为读取公开依赖临时使用本仓库的 Git 登录，不切换发布账号。"""
        if any(self._base_env.get(key) for key in GITHUB_AUTH):
            # 显式配置的账号失效时不擅自换用另一身份。
            return None
        env = child_environment()
        env.update(GIT_TERMINAL_PROMPT="0", GCM_INTERACTIVE="never", GIT_ASKPASS="")
        try:
            result = subprocess.run(
                [executable("git"), "credential", "fill"], cwd=ROOT, env=env,
                input=f"url=https://github.com/{REPOSITORY}.git\n\n".encode("ascii"),
                capture_output=True, check=False, timeout=30,
            )
        except subprocess.TimeoutExpired:
            self.journal.event("构建依赖", "读取 Git 登录超时")
            return None
        if result.returncode:
            self.journal.event("构建依赖", "未取得本仓库 Git 登录", exit_code=result.returncode)
            return None
        password = next((line[9:] for line in result.stdout.splitlines() if line.startswith(b"password=")), b"")
        if not password or not password.isascii():
            return None
        self.journal.event("构建依赖", "使用本仓库 Git 登录通过 gh 查询公开版本")
        self._base_env["GH_TOKEN"] = password.decode("ascii")
        try:
            return self.dependency_metadata()
        except GitHubLoginRequired:
            return None
        finally:
            del self._base_env["GH_TOKEN"]

    def dependency_metadata(self) -> bytes:
        """只将本次在线查询的两个正式发布响应交给组装器，不传递 gh 凭据。"""
        pin = (ROOT / "scripts/7zip.version").read_text(encoding="ascii").strip()
        require(re.fullmatch(r"[0-9]{2}\.[0-9]{2}", pin) is not None, "7-Zip 版本无效。")
        releases = {
            "sevenZip": self.api(f"repos/ip7z/7zip/releases/tags/{pin}"),
            "xberg": self.api(XBERG_SOURCE.removeprefix("https://api.github.com/")),
        }
        return json.dumps(releases).encode("ascii")

    def pages(self, endpoint: str, *, timeout: int | None = None) -> list[object]:
        result = self.run("api", "--paginate", "--slurp", endpoint, "-H", "Cache-Control: no-cache", timeout=timeout)
        self.journal.event("GitHub API", "返回", endpoint=endpoint, exit_code=result.returncode)
        require(result.returncode == 0, f"GitHub 无法读取 {endpoint}。")
        return sequence(parse_json(result.stdout))

    def releases(self, *, timeout: int | None = None) -> list[dict[str, object]]:
        return [mapping(item) for page in self.pages(f"{API}/releases?per_page=100", timeout=timeout)
                for item in sequence(page)]

    def latest(self, *, timeout: int | None = None) -> dict[str, object] | None:
        return self.api(f"{API}/releases/latest", optional=True, timeout=timeout)

    def release(self, record: Record, *, timeout: int | None = None) -> dict[str, object] | None:
        # 通过清单读取草稿；普通 tag API 不保证返回未公开草稿。
        return candidate(self.releases(timeout=timeout), record)

    def check_identity(self, release: dict[str, object], record: Record) -> None:
        body = release.get("body")
        require(
            release.get("tag_name") == record.tag and release.get("name") == record.title
            and release.get("prerelease") is False and release.get("target_commitish") == record.commit
            and isinstance(body, str) and [line for line in body.splitlines() if line.startswith(SEAL_PREFIX)]
            == [marker(record)],
            "GitHub 标签、显示名、发布类型或原记录摘要冲突；不覆盖。",
        )
        tag_object = self.api(f"{API}/git/ref/tags/{record.tag}", optional=True)
        if release.get("draft") is True:
            require(tag_object is None, "GitHub 草稿标签已被占用，拒绝覆盖。")
        else:
            require(release.get("draft") is False and tag_object is not None, "GitHub 正式标签尚未确认。")
            target = mapping(mapping(tag_object).get("object"))
            require(target.get("type") == "commit" and target.get("sha") == record.commit,
                    "GitHub 标签不是同一提交的正式标签。")

    def write_and_read(self, record: Record, stage: str, *args: str,
                       ready: Callable[[dict[str, object]], bool]) -> dict[str, object]:
        self.journal.event(stage, "写入前", tag=record.tag)
        try:
            result = self.run("release", *args, "--repo", REPOSITORY)
        except OPERATIONS:
            self.journal.event(stage, "未知：先回读", tag=record.tag)
        else:
            self.journal.event(stage, "请求返回：先回读", tag=record.tag, exit_code=result.returncode)
        return self.wait_for_release(record, stage, ready)

    def wait_for_release(self, record: Record, stage: str,
                         ready: Callable[[dict[str, object]], bool]) -> dict[str, object]:
        # 远端写入仅发送一次。等列表反映写入结果，不把暂时不可见当作未执行。
        for delay in READBACK_DELAYS:
            if delay:
                time.sleep(delay)
            release = self.release(record, timeout=READBACK_TIMEOUT)
            if release is not None and ready(release):
                self.check_identity(release, record)
                return release
        message = f"{stage} 尚未确认完成；用本机原件续办，不要重编。"
        raise RuntimeError(message)

    def remove_empty_asset(self, record: Record, asset: dict[str, object]) -> dict[str, object]:
        asset_id = number(asset.get("id"))
        endpoint = f"{API}/releases/assets/{asset_id}"
        self.journal.event("GitHub 清理中断的空附件", "写入前", asset_id=asset_id)
        try:
            result = self.run("api", "--method", "DELETE", endpoint)
        except OPERATIONS:
            self.journal.event("GitHub 清理中断的空附件", "未知：先回读", asset_id=asset_id)
        else:
            self.journal.event("GitHub 清理中断的空附件", "请求返回：先回读",
                               asset_id=asset_id, exit_code=result.returncode)
        return self.wait_for_release(
            record, "清理中断的空附件",
            lambda release: release.get("draft") is True and all(
                number(mapping(item).get("id")) != asset_id for item in sequence(release.get("assets"))
            ),
        )

    def verify_pointer(self, record: Record, verified: dict[str, object]) -> None:
        expected = release_bytes(verified)
        for delay in READBACK_DELAYS:
            if delay:
                time.sleep(delay)
            latest = self.latest(timeout=READBACK_TIMEOUT)
            if latest is None or latest.get("tag_name") != record.tag:
                observed = tag_version(text(latest.get("tag_name"))) if latest is not None else None
                require(observed is None or version_key(observed) < version_key(record.version),
                        "GitHub 最新正式指向已变为同版或更新版本。")
                continue
            require(latest.get("draft") is False and release_bytes(latest) == expected,
                    "已核对的 GitHub 发布或附件在操作期间发生变化。")
            self.check_identity(latest, record)
            return
        message = "GitHub 最新正式指向尚未确认；用本机原件续办，不要重编。"
        raise RuntimeError(message)

    def verify_installer(self, release: dict[str, object], record: Record) -> dict[str, object]:
        # 只允许同一附件由缺摘要变为有摘要，不以等待为由接受替换。
        initial = release_bytes(release)
        for delay in READBACK_DELAYS:
            if delay:
                time.sleep(delay)
                current = mapping(self.release(record, timeout=READBACK_TIMEOUT))
                self.check_identity(current, record)
                require(current.get("draft") is release.get("draft"), "GitHub 发布状态已变化。")
                release = current
            asset = mapping(assets(release, record)[0])
            require(asset.get("state") == "uploaded" and number(asset.get("size")) == record.expected.size,
                    "GitHub 安装包尚未完成上传或长度不一致。")
            asset_id = number(asset.get("id"))
            snapshot = release_bytes(release)
            reported = asset.get("digest")
            if delay:
                snapshot[1][asset_id] = (*snapshot[1][asset_id][:-1], None)
                require(snapshot == initial, "等待摘要期间 GitHub 发布或附件已变化。")
            if reported is not None:
                require(reported == f"sha256:{record.expected.sha256}", "GitHub 安装包附件摘要不一致。")
                self.journal.event("GitHub 安装包", "服务端长度和摘要已核对", asset_id=asset_id,
                                   download_name=text(asset.get("name")), display_name=record.installer,
                                   size=record.expected.size, sha256=record.expected.sha256)
                return release
        message = "GitHub 尚未提供安装包 SHA-256，停止发布。"
        raise RuntimeError(message)

    def verify_checksum(self, checksum: dict[str, object], installer: dict[str, object], record: Record) -> None:
        expected = checksum_bytes(installer, record)
        require(checksum.get("state") == "uploaded" and number(checksum.get("size")) == len(expected),
                "GitHub 校验附件尚未完成上传或长度不一致。")
        asset_id = number(checksum.get("id"))
        result = self.run("api", f"{API}/releases/assets/{asset_id}", "-H", "Accept: application/octet-stream")
        self.journal.event("GitHub 校验清单回读", "请求返回", asset_id=asset_id, exit_code=result.returncode)
        require(result.returncode == 0 and result.stdout == expected, "GitHub 清单与实际安装包下载名或摘要不符。")
        reported = checksum.get("digest")
        if reported is not None:
            require(reported == f"sha256:{hashlib.sha256(expected).hexdigest()}",
                    "GitHub 校验附件摘要不一致。")


def release_bytes(release: dict[str, object]) -> tuple[int, dict[int, tuple[object, ...]]]:
    # 下载会改变计数；只比较固定的发布和附件身份，不比较读后变化的字段或顺序。
    release_id = number(release.get("id"))
    attachments: dict[int, tuple[object, ...]] = {}
    for item in sequence(release.get("assets")):
        asset = mapping(item)
        asset_id = number(asset.get("id"))
        require(asset_id > 0 and asset_id not in attachments, "GitHub 附件 ID 无效或重复。")
        attachments[asset_id] = tuple(asset.get(field) for field in ("name", "label", "state", "size", "digest"))
    require(release_id > 0, "GitHub 发布 ID 无效。")
    return release_id, attachments


def attached(release: dict[str, object], record: Record, *, sums: bool) -> bool:
    require(release.get("draft") is True, "GitHub 草稿状态发生变化，停止上传。")
    asset = assets(release, record)[int(sums)]
    return asset is not None and asset.get("state") != "starter"


def assets(release: dict[str, object], record: Record) -> tuple[dict[str, object] | None, dict[str, object] | None]:
    installer = checksum = None
    for item in sequence(release.get("assets")):
        asset = mapping(item)
        name = text(asset.get("name"))
        interrupted = asset.get("state") == "starter" and asset.get("size") == 0 and not asset.get("label")
        expected_name = asset.get("label") == record.installer or (
            interrupted and name.endswith(f"{record.suffix}.exe")
        )
        if installer is None and expected_name and ASSET_NAME.fullmatch(name):
            installer = asset
        elif name == SUMS and checksum is None:
            checksum = asset
        else:
            message = "GitHub 发布包含未知或重复附件，拒绝覆盖。"
            raise RuntimeError(message)
    return installer, checksum


def checksum_bytes(installer: dict[str, object], record: Record) -> bytes:
    return f"{record.expected.sha256} *{text(installer.get('name'))}\n".encode()


def usable_asset(gh: GitHub, release: dict[str, object], record: Record, *, sums: bool,
                 resume: bool) -> tuple[dict[str, object], dict[str, object] | None]:
    asset = assets(release, record)[int(sums)]
    if asset is not None and asset.get("state") == "starter" and asset.get("size") == 0:
        require(resume, "发现上次传输的空附件，须显式续办本机原件。")
        require(release.get("draft") is True, "只允许清理草稿中确认未上传的空附件。")
        expected = release_bytes(release)
        del expected[1][number(asset.get("id"))]
        release = gh.remove_empty_asset(record, asset)
        require(release_bytes(release) == expected, "清理空附件时草稿或其他附件变更。")
        asset = None
    return release, asset


def published_identity(release: dict[str, object]) -> tuple[int, str]:
    release_id = number(release.get("id"))
    require(release_id > 0 and release.get("draft") is False and release.get("prerelease") is False,
            "GitHub 最新指向不是已公开正式版本。")
    return release_id, text(release.get("tag_name"))


def check_versions(gh: GitHub, version: str, releases: list[dict[str, object]]) -> tuple[int, str] | None:
    key = version_key(version)
    highest = None
    for page in gh.pages(f"{API}/tags?per_page=100"):
        for item in sequence(page):
            tag = text(mapping(item).get("name"))
            other = tag_version(tag)
            require(other is None or key > version_key(other), f"GitHub 标签 {tag} 已占用同版或更高版本。")
    for release in releases:
        other = tag_version(text(release.get("tag_name")))
        if other is None:
            continue
        other_key = version_key(other)
        require(key > other_key, "GitHub 已有相同或更新版本或草稿。")
        if release.get("draft") is False and release.get("prerelease") is False:
            entry = other_key, published_identity(release)
            if highest is None or entry > highest:
                highest = entry
    return highest[1] if highest else None


def check_pending(releases: list[dict[str, object]], highest: tuple[int, str] | None,
                  supersede: str) -> tuple[int, str, str] | None:
    previous = tag_version(highest[1]) if highest else None
    pending = None
    for release in releases:
        require(isinstance(release.get("draft"), bool) and isinstance(release.get("prerelease"), bool),
                "GitHub 发布状态不可确认。")
        if not release.get("draft") or release.get("prerelease"):
            continue
        other = tag_version(text(release.get("tag_name")))
        if other is None or (previous and version_key(other) <= version_key(previous)):
            continue
        tag = text(release.get("tag_name"))
        require(pending is None and supersede, f"GitHub 存在未决草稿 {tag}，请先续办本机原件。")
        identity = draft_marker(release)
        require(supersede in (tag, identity[1]), "指定的替代身份与 GitHub 未决草稿不符。")
        pending = number(release.get("id")), tag, identity[0]
    require(not supersede or pending or RELEASE_ID.fullmatch(supersede), "没有对应的 GitHub 未决草稿。")
    return pending


def candidate(releases: list[dict[str, object]], record: Record) -> dict[str, object] | None:
    matches = [item for item in releases if item.get("tag_name") == record.tag]
    require(len(matches) <= 1, "同一 GitHub 标签返回多个发布，拒绝继续。")
    return matches[0] if matches else None


def before_publish(gh: GitHub, version: str, supersede: str | None,
                   prior: dict[str, object] | None) -> tuple[str, str | None]:
    releases = gh.releases()
    if prior is not None:
        reserved = text(prior.get("version"))
        matches = [item for item in releases if tag_version(text(item.get("tag_name"))) == reserved]
        if matches:
            require(len(matches) == 1 and draft_marker(matches[0])[1] == prior.get("github_release_id"),
                    "未决版本已公开或草稿身份冲突，不能替代。")
        elif prior.get("supersede"):
            require(supersede == prior.get("github_release_id"), "未找到指定的未决草稿，不能替代。")
            # B 替代 A 后在创建草稿前中断。授权针对本机 B，远端仍须逐项核对 B 预检时的 A。
            supersede = text(prior.get("supersede"))
            previous = check_previous(gh, reserved, releases, None, supersede)
            require(previous == prior.get("github_previous"), "未决发布的 GitHub 前序已变化，不能替代。")
            return previous, supersede
    return check_previous(gh, version, releases, None, supersede), supersede


def check_previous(gh: GitHub, version: str, releases: list[dict[str, object]], record: Record | None,
                   supersede_tag: str | None) -> str:
    if record is not None:
        require(version == record.version and supersede_tag in (None, record.supersede), "续办身份或替代关系冲突。")
        supersede_tag = record.supersede
    highest = check_versions(gh, version, releases)
    current = gh.latest()
    latest = published_identity(current) if current else None
    if latest is not None:
        require(any(item.get("id") == latest[0] and item.get("tag_name") == latest[1]
                    and item.get("draft") is False and item.get("prerelease") is False for item in releases),
                "GitHub 最新指向和发布清单暂不一致。")
    else:
        require(highest is None, "GitHub 已有正式版但无法确认最新指向。")
    pending = check_pending(releases, highest, supersede_tag or "")
    snapshot = {"highest": highest, "latest": latest, "pending": pending}
    previous = hashlib.sha256(json.dumps(snapshot, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    require(record is None or previous == record.github_previous, "GitHub 前序与本机记录不符，停止发布。")
    gh.journal.event("GitHub 正式前序", "已核对", candidate=version, github_previous=previous, **snapshot)
    return previous


def upload(gh: GitHub, record: Record, release: dict[str, object], path: Path, *, sums: bool) -> dict[str, object]:
    stage = "GitHub 上传校验清单" if sums else "GitHub 上传安装包"
    argument = str(path) if sums else f"{path}#{record.installer}"
    prior = release_bytes(release)
    updated = gh.write_and_read(record, stage, "upload", record.tag, argument,
                                ready=lambda draft: attached(draft, record, sums=sums))
    snapshot = release_bytes(updated)
    asset = mapping(assets(updated, record)[int(sums)])
    del snapshot[1][number(asset.get("id"))]
    require(snapshot == prior, "上传期间 GitHub 草稿或已有附件已变化。")
    return updated


def prepare_uploads(gh: GitHub, record: Record, release: dict[str, object], installer: Path,
                    *, resume: bool) -> dict[str, object]:
    require(release.get("draft") is True, "GitHub 草稿状态发生变化，停止上传。")
    release, remote = usable_asset(gh, release, record, sums=False, resume=resume)
    if remote is None:
        release = upload(gh, record, release, installer, sums=False)
    release = gh.verify_installer(release, record)
    release, _ = usable_asset(gh, release, record, sums=True, resume=resume)
    return release


def make_public(gh: GitHub, record: Record, release: dict[str, object]) -> dict[str, object]:
    snapshot = release_bytes(release)
    releases = gh.releases()
    current = candidate(releases, record)
    if current is None or current.get("draft") is not True or release_bytes(current) != snapshot:
        message = "已核对的 GitHub 草稿发生变化，停止公开。"
        raise RuntimeError(message)
    releases.remove(current)
    _ = check_previous(gh, record.version, releases, record, None)
    gh.check_identity(current, record)
    gh.journal.event("GitHub", "草稿已核对，尚未公开", tag=record.tag, release_id=snapshot[0])
    edited = gh.write_and_read(record, "GitHub 公开正式版", "edit", record.tag, "--draft=false", "--latest",
                               ready=lambda published: published.get("draft") is False)
    require(release_bytes(edited) == snapshot, "GitHub 公开未确认或已核对的附件变化。")
    return edited


def publish(gh: GitHub, record: Record, installer: Path, *, resume: bool, read_only: bool) -> None:
    releases = gh.releases()
    release = candidate(releases, record)
    if release is not None:
        gh.check_identity(release, record)
        releases.remove(release)
    if release is None or release.get("draft") is True:
        require(not read_only, "未找到本机待续办记录，不能写入 GitHub。")
        _ = check_previous(gh, record.version, releases, record, None)
        if release is None:
            release = gh.write_and_read(record, "GitHub 创建草稿", "create", record.tag, "--draft", "--title",
                                        record.title, "--generate-notes", "--notes", marker(record), "--target",
                                        record.commit, ready=lambda draft: draft.get("draft") is True)
        with timed(gh.journal, "GitHub 上传"):
            release = prepare_uploads(gh, record, release, installer, resume=resume)
            remote, sums = assets(release, record)
            if sums is None:
                path = gh.journal.path.parent / SUMS
                _ = path.write_bytes(checksum_bytes(mapping(remote), record))
                release = upload(gh, record, release, path, sums=True)
    else:
        gh.journal.event("GitHub 上传", "NOT RUN")
        release = gh.verify_installer(release, record)
    with timed(gh.journal, "GitHub 远端确认"):
        remote, checksum = assets(release, record)
        if remote is None or checksum is None:
            message = "GitHub 缺少安装包或 SHA256SUMS.txt。"
            raise RuntimeError(message)
        gh.verify_checksum(checksum, remote, record)
        if release.get("draft") is True:
            release = make_public(gh, record, release)
        gh.verify_pointer(record, release)
    release_id, attachments = release_bytes(release)
    result = "已公开并核对"
    url = f"https://github.com/{REPOSITORY}/releases/tag/{record.tag}"
    gh.journal.event("GitHub", result, tag=record.tag, release_id=release_id,
                     asset_ids=sorted(attachments), url=url)
    confirm_delivery(gh.journal, record, "github", result, url)
