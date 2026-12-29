"""只发布、复核或续办正式工作流的原安装包."""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from scripts.release_cnb import child_environment
from scripts.release_evidence import SummaryError, confirm_delivery
from scripts.release_record import (
    INSTALLER_PREFIX,
    RECORD_NAME,
    REPOSITORY,
    SUFFIX,
    VERSION_PATTERN,
    WORKFLOW,
    Journal,
    digest,
    identifier,
    load_record,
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
    from collections.abc import Callable

    from scripts.release_record import Record


API = f"repos/{REPOSITORY}"
SUMS = "SHA256SUMS.txt"
SEAL_PREFIX = "<!-- jchtools-release-record-sha256:"
MANAGED_MARKER = re.compile(rf"{SEAL_PREFIX}[0-9a-f]{{64}};run=([1-9][0-9]*);attempt=([1-9][0-9]*) -->")
ASSET_NAME = re.compile(r"[0-9A-Za-z_\u4e00-\u9fff.-]+\.exe")
GITHUB_AUTH = frozenset({"GH_TOKEN", "GITHUB_TOKEN"})
OPERATIONS = (OSError, RuntimeError, subprocess.SubprocessError)
HTTP_RESPONSE_PARTS = 2
FORMAL_ARTIFACT_FILES = 2
BUILD_INTENT_NAME = re.compile(r"formal-build-([0-9]+\.[0-9]+\.[0-9]+)-([1-9][0-9]*)-([1-9][0-9]*)")
READBACK_DELAYS = (0, 1, 2, 3)
READBACK_TIMEOUT = 8
BUILD_APPROVAL = "前序构建工件不可用；经显式指定仅允许更高版本"
DRAFT_APPROVAL = "前序原工件不可用；经显式指定仅允许更高版本"


def tag_version(release: dict[str, object]) -> str | None:
    tag = text(release.get("tag_name")).removeprefix("v")
    if SUFFIX.fullmatch(tag):
        return suffix_version(tag)
    return tag if VERSION_PATTERN.fullmatch(tag) else None


def managed(release: dict[str, object]) -> bool:
    body = release.get("body")
    return isinstance(body, str) and any(line.startswith(SEAL_PREFIX) for line in body.splitlines())


def marker(record: Record) -> str:
    return f"{SEAL_PREFIX}{record.seal};run={record.run_id};attempt={record.run_attempt} -->"


class GitHub:
    def __init__(self, journal: Journal) -> None:
        gh = shutil.which("gh")
        if gh is None:
            message = "找不到 GitHub CLI，请安装 gh 并对 github.com 执行 gh auth login。"
            raise RuntimeError(message)
        self.gh: str = gh
        self.journal: Journal = journal
        self._base_env: dict[str, str] = child_environment(keep=GITHUB_AUTH)
        for key in ("GH_DEBUG", "DEBUG"):
            _ = self._base_env.pop(key, None)
        self._base_env.update(GH_HOST="github.com", GH_PROMPT_DISABLED="1", GH_NO_UPDATE_NOTIFIER="1")

    def run(self, *args: str, output: Path | None = None,
            timeout: int | None = None) -> subprocess.CompletedProcess[bytes]:
        env = https_environment("https://api.github.com", self._base_env)
        command = [self.gh, *args]
        transfer = output is not None or args[:2] in {("release", "upload"), ("run", "download")}
        if timeout is None:
            timeout = 1800 if transfer else 120
        if output is None:
            return subprocess.run(command, capture_output=True, env=env, check=False, timeout=timeout)
        with output.open("wb") as stream:
            return subprocess.run(
                command, stdout=stream, stderr=subprocess.PIPE, env=env, check=False, timeout=timeout
            )

    def api(self, endpoint: str, *, optional: bool = False,
            timeout: int | None = None) -> dict[str, object] | None:
        result = self.run("api", "--include", endpoint, "-H", "Cache-Control: no-cache", timeout=timeout)
        split = re.split(rb"\r?\n\r?\n", result.stdout, maxsplit=1)
        status = re.match(rb"HTTP/\S+ ([0-9]{3})", split[0])
        self.journal.event("GitHub API", "返回", endpoint=endpoint, exit_code=result.returncode,
                           http=status[1].decode() if status else "未知")
        if optional and status and status[1] == b"404":
            return None
        require(result.returncode == 0 and len(split) == HTTP_RESPONSE_PARTS, f"GitHub 无法读取 {endpoint}。")
        return mapping(parse_json(split[1]))

    def pages(self, endpoint: str, *, timeout: int | None = None) -> list[object]:
        result = self.run("api", "--paginate", "--slurp", endpoint, "-H", "Cache-Control: no-cache", timeout=timeout)
        self.journal.event("GitHub API", "返回", endpoint=endpoint, exit_code=result.returncode)
        require(result.returncode == 0, f"GitHub 无法读取 {endpoint}。")
        return sequence(parse_json(result.stdout))

    def releases(self, *, timeout: int | None = None) -> list[dict[str, object]]:
        return [mapping(item) for page in self.pages(f"{API}/releases?per_page=100", timeout=timeout)
                for item in sequence(page)]

    def artifacts(self) -> list[dict[str, object]]:
        return [mapping(item) for page in self.pages(f"{API}/actions/artifacts?per_page=100")
                for item in sequence(mapping(page).get("artifacts"))]

    def latest(self, *, timeout: int | None = None) -> dict[str, object] | None:
        return self.api(f"{API}/releases/latest", optional=True, timeout=timeout)

    def release(self, record: Record, *, timeout: int | None = None) -> dict[str, object] | None:
        # 通过清单读取草稿；普通 tag API 不保证返回未公开草稿。
        matches = [item for item in self.releases(timeout=timeout) if item.get("tag_name") == record.tag]
        require(len(matches) <= 1, "同一 GitHub 标签返回多个发布，拒绝继续。")
        return matches[0] if matches else None

    def source_run(self, run_id: str, attempt: str) -> dict[str, object]:
        path = f"{API}/actions/runs/{run_id}/attempts/{attempt}"
        run = self.api(path)
        require(run is not None, "找不到原正式构建运行。")
        source = mapping(run)
        require(
            number(source.get("id")) == int(run_id) and number(source.get("run_attempt")) == int(attempt)
            and source.get("event") == "workflow_dispatch" and source.get("path") == WORKFLOW
            and mapping(source.get("repository")).get("full_name") == REPOSITORY
            and mapping(source.get("head_repository")).get("full_name") == REPOSITORY,
            "源运行并非本仓指定的手动正式发布工作流。",
        )
        return source

    def approvals(self, reservation: str) -> dict[str, str]:
        # 正式构建留痕就是该次预检日志；只信任指定运行中已核对的替代关系。
        match = BUILD_INTENT_NAME.fullmatch(reservation)
        if match is None:
            message = "替代关系缺少有效的正式构建留痕名。"
            raise RuntimeError(message)
        version, run_id, attempt = match.groups()
        _ = self.source_run(run_id, attempt)
        with tempfile.TemporaryDirectory(dir=self.journal.path.parent) as directory:
            self.journal.event("GitHub 前序构建留痕", "读取", artifact=reservation)
            result = self.run(
                "run", "download", run_id, "--repo", REPOSITORY, "--name", reservation, "--dir", directory
            )
            self.journal.event("GitHub 前序构建留痕", "返回", artifact=reservation, exit_code=result.returncode)
            require(result.returncode == 0, "前序构建留痕不可读取，不能确认历史替代关系。")
            rows = Journal(Path(directory) / "delivery.jsonl").entries()
        require(
            rows
            and rows[0].get("workflow_run") == run_id
            and rows[0].get("workflow_attempt") == attempt
            and any(
                row.get("stage") == "GitHub 正式前序"
                and row.get("candidate") == version
                and row.get("state") == "已核对"
                for row in rows
            ),
            "前序构建留痕与正式运行或版本不符。",
        )
        approved: dict[str, str] = {}
        for row in rows:
            if row.get("state") != "已核对":
                continue
            if row.get("stage") == BUILD_APPROVAL:
                name = tag = text(row.get("reservation"))
            elif row.get("stage") == DRAFT_APPROVAL:
                tag = text(row.get("supersede_tag"))
                other = suffix_version(tag.removeprefix("v"))
                source_run = identifier(row.get("source_run"))
                source_attempt = identifier(row.get("source_attempt"))
                name = f"formal-build-{other}-{source_run}-{source_attempt}"
            else:
                continue
            previous = BUILD_INTENT_NAME.fullmatch(name)
            require(
                previous and version_key(previous[1]) < version_key(version) and name not in approved,
                "前序构建留痕中的替代关系冲突。",
            )
            approved[name] = tag
        return approved

    def original(self, work: Path, run_id: str, attempt: str) -> tuple[Record, Path]:
        source = self.source_run(run_id, attempt)
        name = f"formal-release-{run_id}-{attempt}"
        run_dir = work / "original"
        run_dir.mkdir()
        result = self.run("run", "download", run_id, "--repo", REPOSITORY, "--name", name, "--dir", str(run_dir))
        self.journal.event("GitHub 原运行工件", "返回", artifact=name, exit_code=result.returncode)
        require(result.returncode == 0, "找不到本轮正式原件；不得重编同一发布。")
        files = sorted(path.name for path in run_dir.iterdir())
        installers = [name for name in files if name.startswith(INSTALLER_PREFIX) and name.endswith(".exe")]
        require(len(installers) == 1 and len(files) == FORMAL_ARTIFACT_FILES and RECORD_NAME in files,
                "原工件不是唯一 EXE 与记录。")
        installer = run_dir / installers[0]
        record = load_record(run_dir / RECORD_NAME, installer)
        require(record.run_id == run_id and record.run_attempt == attempt, "原记录与原运行的尝试编号不同。")
        check_run_identity(source, record)
        return record, installer

    def check_identity(self, release: dict[str, object], record: Record) -> None:
        body = release.get("body")
        require(
            release.get("tag_name") == record.tag and release.get("name") == record.title
            and release.get("prerelease") is False
            and isinstance(body, str) and [line for line in body.splitlines() if line.startswith(SEAL_PREFIX)]
            == [marker(record)],
            "GitHub 标签、显示名、发布类型或原记录摘要冲突；不覆盖。",
        )
        tag_object = self.api(f"{API}/git/ref/tags/{record.tag}", optional=True)
        if tag_object is None:
            # 草稿标签尚未生成时，公开必须由正式提交创建。
            require(release.get("draft") is True and release.get("target_commitish") == record.commit,
                    "未生成的 GitHub 标签不指向记录的提交。")
        else:
            target = mapping(tag_object.get("object"))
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
        message = f"{stage} 尚未确认完成；用原运行续办，不要重编。"
        raise RuntimeError(message)

    def remove_empty_asset(self, record: Record, asset: dict[str, object]) -> dict[str, object]:
        asset_id = number(asset.get("id"))
        endpoint = f"{API}/releases/assets/{asset_id}"
        self.journal.event("清理中断的空附件", "写入前", asset_id=asset_id)
        try:
            result = self.run("api", "--method", "DELETE", endpoint)
        except OPERATIONS:
            self.journal.event("清理中断的空附件", "未知：先回读", asset_id=asset_id)
        else:
            self.journal.event("清理中断的空附件", "请求返回：先回读", asset_id=asset_id, exit_code=result.returncode)
        return self.wait_for_release(
            record, "清理中断的空附件",
            lambda release: release.get("draft") is True and all(
                number(mapping(item).get("id")) != asset_id for item in sequence(release.get("assets"))
            ),
        )

    def download(self, asset: dict[str, object], path: Path) -> None:
        asset_id = number(asset.get("id"))
        endpoint = f"{API}/releases/assets/{asset_id}"
        result = self.run("api", endpoint, "-H", "Accept: application/octet-stream", output=path)
        self.journal.event("GitHub 附件原件回读", "请求返回", asset_id=asset_id, exit_code=result.returncode)
        require(result.returncode == 0, "GitHub 附件原件不可读。")

    def verify_public(self, record: Record, work: Path) -> dict[str, object]:
        latest = self.latest()
        if latest is None:
            message = "GitHub 尚无公开正式版本。"
            raise RuntimeError(message)
        require(latest.get("draft") is False, "草稿不能视为 GitHub 已公开。")
        self.check_identity(latest, record)
        check_run_identity(self.source_run(record.run_id, record.run_attempt), record)
        self.verify_assets(latest, record, work)
        self.verify_pointer(record, latest)
        return latest

    def verify_pointer(self, record: Record, verified: dict[str, object], *, wait: bool = False) -> None:
        expected = release_bytes(verified)
        for delay in READBACK_DELAYS if wait else (0,):
            if delay:
                time.sleep(delay)
            latest = self.latest(timeout=READBACK_TIMEOUT)
            if latest is None or latest.get("tag_name") != record.tag:
                observed = tag_version(latest) if latest is not None else None
                require(observed is None or version_key(observed) < version_key(record.version),
                        "GitHub 最新正式指向已变为同版或更新版本。")
                continue
            require(latest.get("draft") is False and release_bytes(latest) == expected,
                    "已核对的 GitHub 发布或附件在操作期间发生变化。")
            self.check_identity(latest, record)
            result = "已公开并核对"
            url = f"https://github.com/{REPOSITORY}/releases/tag/{record.tag}"
            self.journal.event("GitHub", result, tag=record.tag, release_id=expected[0],
                               asset_ids=sorted(expected[1]), url=url)
            confirm_delivery(self.journal, record, "github", result, url)
            return
        message = "GitHub 最新正式指向尚未确认；用原运行续办，不要重编。"
        raise RuntimeError(message)

    def verify_assets(self, release: dict[str, object], record: Record, work: Path) -> None:
        installer, checksum = assets(release, record)
        if installer is None or checksum is None:
            message = "GitHub 缺少安装包或 SHA256SUMS.txt。"
            raise RuntimeError(message)
        self.verify_installer(installer, record, work)
        self.verify_checksum(checksum, installer, record, work)

    def verify_installer(self, asset: dict[str, object], record: Record, work: Path) -> None:
        require(asset.get("state") == "uploaded" and number(asset.get("size")) == record.expected.size,
                "GitHub 安装包尚未完成上传或长度不一致。")
        reported = asset.get("digest")
        require(reported in (None, f"sha256:{record.expected.sha256}"), "GitHub 安装包附件摘要不一致。")
        path = work / "github-installer.readback"
        self.download(asset, path)
        require(digest(path) == record.expected, "GitHub 安装包回读与原件长度或 SHA-256 不一致。")
        path.unlink()
        self.journal.event("GitHub 安装包", "字节已核对", asset_id=number(asset.get("id")),
                           download_name=text(asset.get("name")), display_name=record.installer,
                           size=record.expected.size, sha256=record.expected.sha256)

    def verify_checksum(self, checksum: dict[str, object], installer: dict[str, object], record: Record,
                        work: Path) -> None:
        expected = checksum_bytes(installer, record)
        require(checksum.get("state") == "uploaded" and number(checksum.get("size")) == len(expected),
                "GitHub 校验附件尚未完成上传或长度不一致。")
        path = work / "github-sums.readback"
        self.download(checksum, path)
        require(path.read_bytes() == expected, "GitHub 校验清单与实际安装包下载名或摘要不符。")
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


def check_run_identity(source: dict[str, object], record: Record) -> None:
    require(record.commit == source.get("head_sha")
            and record.workflow_ref == f"{REPOSITORY}/{WORKFLOW}@refs/heads/{text(source.get('head_branch'))}",
            "原记录与正式运行的提交或分支不同。")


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
        require(resume, "发现上次传输的空附件，须显式续办原运行。")
        require(release.get("draft") is True, "只允许清理草稿中确认未上传的空附件。")
        release = gh.remove_empty_asset(record, asset)
        asset = assets(release, record)[int(sums)]
    return release, asset


def confirm_lost_original(gh: GitHub, release: dict[str, object]) -> tuple[str, str]:
    matches = [match for line in text(release.get("body")).splitlines() if (match := MANAGED_MARKER.fullmatch(line))]
    if len(matches) != 1:
        message = "前序缺少可确认的原运行编号，不能替代。"
        raise RuntimeError(message)
    run_id, attempt = matches[0].groups()
    name = f"formal-release-{run_id}-{attempt}"
    response = mapping(gh.api(f"{API}/actions/runs/{run_id}/artifacts?name={name}"))
    artifacts = sequence(response.get("artifacts"))
    require(number(response.get("total_count")) == len(artifacts) and len(artifacts) <= 1,
            "原工件是否能够恢复不可确认，拒绝替代。")
    require(not artifacts or (mapping(artifacts[0]).get("name") == name
                              and mapping(artifacts[0]).get("expired") is True),
            "原工件仍可从 Actions 恢复，只能续办原运行。")
    gh.journal.event("前序原工件不可用", "已核对", artifact=name, tag=release.get("tag_name"))
    return run_id, attempt


@dataclass(frozen=True)
class Predecessor:
    published: tuple[str, int, str] | None
    latest: tuple[int, str] | None
    drafts: tuple[tuple[str, str], ...]


def before_publish(gh: GitHub, version: str, record: Record | None = None,
                   supersede_tag: str | None = None) -> Predecessor:
    key = version_key(version)
    latest = gh.latest()
    releases = gh.releases()
    if latest is not None:
        require(latest.get("draft") is False and latest.get("prerelease") is False,
                "GitHub 最新指向不是已公开正式版本。")
        require(any(item.get("id") == latest.get("id") and item.get("tag_name") == latest.get("tag_name")
                    and item.get("draft") is False for item in releases),
                "GitHub 最新指向和发布清单暂不一致。")
    published: list[tuple[str, int, str]] = []
    pending: list[tuple[str, dict[str, object]]] = []
    for release in releases:
        tag = text(release.get("tag_name"))
        if record is not None and tag == record.tag:
            gh.check_identity(release, record)
            require(release.get("draft") is True, "候选草稿已变为公开发布；请用原运行续办核对。")
            continue
        other = tag_version(release)
        if release.get("prerelease") is True or other is None:
            continue
        require(key > version_key(other), "GitHub 已有相同或更新正式版本或草稿。")
        if release.get("draft") is False:
            published.append((other, number(release.get("id")), tag))
        elif managed(release):
            require(release.get("draft") is True, "GitHub 正式发布状态不可确认。")
            pending.append((other, release))

    prior = max(published, key=lambda item: (version_key(item[0]), item[1]), default=None)
    drafts: list[tuple[str, str]] = []
    for other, draft in pending:
        if prior is not None and version_key(other) <= version_key(prior[0]):
            continue
        require(supersede_tag, "GitHub 前序草稿尚未完成；须以原记录续办，不允许并行推进。")
        run_id, attempt = confirm_lost_original(gh, draft)
        drafts.append((f"formal-build-{other}-{run_id}-{attempt}", text(draft.get("tag_name"))))
    gh.journal.event("GitHub 正式前序", "已核对", candidate=version,
                     published=prior[2] if prior else None, latest=latest.get("tag_name") if latest else None)
    return Predecessor(
        prior, (number(latest.get("id")), text(latest.get("tag_name"))) if latest else None, tuple(sorted(drafts))
    )


@dataclass(frozen=True)
class Options:
    resume: bool
    supersede_tag: str | None


def check_build_intents(gh: GitHub, version: str, prior: Predecessor, supersede_tag: str | None,
                        record: Record | None = None) -> None:
    artifacts = gh.artifacts()
    live = {text(item.get("name")) for item in artifacts if item.get("expired") is False}
    pending = dict(prior.drafts)
    require(len(pending) == len(prior.drafts), "同一正式构建留痕对应多个前序草稿。")
    for item in artifacts:
        name = text(item.get("name"))
        match = BUILD_INTENT_NAME.fullmatch(name)
        if match is None:
            continue
        other_version, run_id, attempt = match.groups()
        if other_version == version:
            require(record is not None and (run_id, attempt) == (record.run_id, record.run_attempt),
                    f"该版本已开始正式构建，请使用原运行 {run_id} / {attempt} 续办，不得重编同版。")
            continue
        after_prior = prior.published is None or version_key(other_version) > version_key(prior.published[0])
        if not after_prior:
            continue
        require(
            version_key(version) > version_key(other_version),
            f"运行 {run_id} / {attempt} 的正式发布仍未完成；请先续办。",
        )
        require(f"formal-release-{run_id}-{attempt}" not in live, "原运行工件仍可恢复，只能按原件续办。")
        _ = pending.setdefault(name, name)
    if not pending and supersede_tag is None:
        return
    selected = [name for name, tag in pending.items() if tag == supersede_tag]
    require(len(selected) == 1, "须明确指定唯一未决前序的草稿标签或正式构建留痕名。")
    reservation = selected[0]
    inherited = gh.approvals(reservation) if len(pending) > 1 else {}
    for name, tag in pending.items():
        require(name == reservation or inherited.get(name) == tag, f"前序 {tag} 没有对应的替代授权，须先续办。")
    # 每次预检把仍未决的整条授权链写进本次留痕，后续只需读取直接前序。
    for name, tag in pending.items():
        if name == tag:
            gh.journal.event(BUILD_APPROVAL, "已核对", reservation=name, supersede_tag=supersede_tag)
        else:
            _, run_id, attempt = name.rsplit("-", 2)
            gh.journal.event(
                DRAFT_APPROVAL,
                "已核对",
                artifact=f"formal-release-{run_id}-{attempt}",
                supersede_tag=tag,
                source_run=run_id,
                source_attempt=attempt,
            )


def publish(gh: GitHub, work: Path, record: Record, installer: Path, options: Options) -> None:
    release = gh.release(record)
    if release is not None and release.get("draft") is False:
        _ = gh.verify_public(record, work)
        return
    prior = before_publish(gh, record.version, record, options.supersede_tag)
    check_build_intents(gh, record.version, prior, options.supersede_tag, record)
    if release is None:
        release = gh.write_and_read(record, "创建 GitHub 草稿", "create", record.tag, "--draft", "--title",
                                    record.title, "--generate-notes", "--notes", marker(record), "--target",
                                    record.commit, ready=lambda draft: draft.get("draft") is True)
    else:
        gh.check_identity(release, record)
    require(release.get("draft") is True, "GitHub 草稿状态发生变化，停止上传。")
    release, remote = usable_asset(gh, release, record, sums=False, resume=options.resume)
    if remote is None:
        release = gh.write_and_read(record, "上传 GitHub 安装包", "upload", record.tag,
                                    f"{installer}#{record.installer}",
                                    ready=lambda draft: attached(draft, record, sums=False))
        remote, _ = assets(release, record)
    if remote is None:
        message = "GitHub 安装包上传未确认；用原运行续办。"
        raise RuntimeError(message)
    gh.verify_installer(remote, record, work)
    verified_installation = release_bytes(release)
    release, sums = usable_asset(gh, release, record, sums=True, resume=options.resume)
    if sums is None:
        path = work / SUMS
        _ = path.write_bytes(checksum_bytes(remote, record))
        release = gh.write_and_read(record, "上传 GitHub 校验清单", "upload", record.tag, str(path),
                                    ready=lambda draft: attached(draft, record, sums=True))
        _, sums = assets(release, record)
    if sums is None:
        message = "GitHub 校验清单上传未确认；用原运行续办。"
        raise RuntimeError(message)
    gh.verify_checksum(sums, remote, record, work)
    snapshot = release_bytes(release)
    installer_id = number(remote.get("id"))
    require(snapshot[0] == verified_installation[0]
            and snapshot[1].get(installer_id) == verified_installation[1][installer_id],
            "已核对的 GitHub 安装包在草稿上传期间变化，停止公开。")
    current = before_publish(gh, record.version, record, options.supersede_tag)
    require(current == prior, "GitHub 前序在草稿上传期间变化，停止公开。")
    check_build_intents(gh, record.version, current, options.supersede_tag, record)
    current_draft = gh.release(record)
    if current_draft is None or current_draft.get("draft") is not True or release_bytes(current_draft) != snapshot:
        message = "已核对的 GitHub 草稿发生变化，停止公开。"
        raise RuntimeError(message)
    gh.check_identity(current_draft, record)
    gh.journal.event("GitHub", "草稿字节已核对，尚未公开", tag=record.tag, release_id=snapshot[0])
    edited = gh.write_and_read(record, "公开 GitHub 正式版", "edit", record.tag, "--draft=false", "--latest",
                               ready=lambda published: published.get("draft") is False)
    require(release_bytes(edited) == snapshot,
            "GitHub 公开未确认或已核对的附件变化。")
    gh.verify_pointer(record, edited, wait=True)


class Arguments(argparse.Namespace):
    stage: str = ""
    work: Path = Path()
    version: str | None = None
    run_id: str | None = None
    run_attempt: str | None = None
    resume: bool = False
    supersede_tag: str | None = None


def execute(args: Arguments, gh: GitHub) -> None:
    if args.stage == "preflight":
        version = text(args.version)
        prior = before_publish(gh, version, supersede_tag=args.supersede_tag)
        check_build_intents(gh, version, prior, args.supersede_tag)
    else:
        record, installer = gh.original(args.work, identifier(args.run_id), identifier(args.run_attempt))
        gh.journal.identify(record)
        publish(gh, args.work, record, installer, Options(args.resume, args.supersede_tag))


def main() -> None:
    parser = argparse.ArgumentParser(description="复核或续办正式工作流的 GitHub 发布。", allow_abbrev=False)
    _ = parser.add_argument("stage", choices=("preflight", "publish"))
    _ = parser.add_argument("--work", type=Path, required=True)
    _ = parser.add_argument("--version")
    _ = parser.add_argument("--run-id")
    _ = parser.add_argument("--run-attempt")
    _ = parser.add_argument("--resume", action="store_true")
    _ = parser.add_argument("--supersede-tag")
    args = parser.parse_args(namespace=Arguments())
    args.work.mkdir(parents=True, exist_ok=False)
    journal = Journal(args.work / "delivery.jsonl")
    journal.event("GitHub", "未确认", workflow_run=os.environ.get("GITHUB_RUN_ID"),
                  workflow_attempt=os.environ.get("GITHUB_RUN_ATTEMPT"))
    try:
        execute(args, GitHub(journal))
    except SummaryError as error:
        sys.exit(str(error))
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        journal.event(args.stage, "未完成；已写入的状态以远端回读为准", error=str(error))
        sys.exit(f"GitHub 发布未确认：{error}")


if __name__ == "__main__":
    main()
