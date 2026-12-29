"""在 Windows 本机构建并直传 GitHub 正式版，或用原件续办."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
import uuid
from pathlib import Path
from typing import TYPE_CHECKING

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from scripts.release_evidence import SummaryError
from scripts.release_github import GitHub, before_publish, draft_identity, publish
from scripts.release_local import (
    app_version,
    child_environment,
    executable,
    invoke_package,
    publish_lock,
    publisher_directory,
)
from scripts.release_record import (
    COMMIT,
    INSTALLER_PREFIX,
    RECORD_NAME,
    RELEASE_ID,
    REPOSITORY,
    ROOT,
    XBERG_SOURCE,
    Journal,
    load_record,
    mapping,
    parse_json,
    require,
    suffix_version,
    text,
    version_key,
)

if TYPE_CHECKING:
    from scripts.release_record import Record

LOCK = "github-" + REPOSITORY.replace("/", "-")


class Arguments(argparse.Namespace):
    release: bool = False
    resume: bool = False
    record: Path | None = None
    installer: Path | None = None
    supersede: str | None = None


def parse_arguments() -> Arguments:
    parser = argparse.ArgumentParser(description="本机构建并直接发布 GitHub Windows 正式安装包。", allow_abbrev=False)
    _ = parser.add_argument("--release", required=True, action="store_true", help="明确发起 GitHub 正式发布")
    mode = parser.add_mutually_exclusive_group()
    _ = mode.add_argument("--resume", action="store_true", help="核实本次原件后仅补缺项，不重编")
    _ = mode.add_argument("--supersede", help="仅另获授权后，用更高版本替代无法恢复的本机发布编号或草稿标签")
    _ = parser.add_argument("--record", type=Path, help="续办所用的 release-record.json")
    _ = parser.add_argument("--installer", type=Path, help="续办所用的原安装包 EXE")
    args = parser.parse_args(namespace=Arguments())
    if args.resume != (args.record is not None) or args.resume != (args.installer is not None):
        parser.error("仅续办时同时指定 --resume、--record 和 --installer。")
    if args.supersede is not None and not RELEASE_ID.fullmatch(args.supersede):
        try:
            if not args.supersede.startswith("v"):
                parser.error("替代对象必须是本机发布编号或以 v 开头的完整草稿标签。")
            _ = suffix_version(args.supersede[1:])
        except (RuntimeError, ValueError) as error:
            parser.error(str(error))
    return args


def source_commit() -> str:
    def git(*args: str) -> str:
        return subprocess.check_output(
            [executable("git"), *args], cwd=ROOT, env=child_environment(), encoding="utf-8", timeout=30,
        ).strip()

    commit = git("rev-parse", "--verify", "HEAD^{commit}")
    require(COMMIT.fullmatch(commit), "无法核实本机源码提交。")
    require(not git("status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=none"),
            "GitHub 正式发布需要干净的工作区，请先处理本地改动。")
    return commit


def save_pending(path: Path, entry: dict[str, object]) -> None:
    # 与机器锁同目录；在改名之前不会把半条记录暴露给下一次启动。
    temp = path.with_suffix(".tmp")
    _ = temp.write_text(json.dumps(entry, ensure_ascii=False), encoding="utf-8")
    _ = temp.replace(path)


def check_pending(gh: GitHub, prior: dict[str, object] | None, version: str, supersede: str | None) -> None:
    if prior is None:
        require(supersede is None, "没有可核对的本机未决记录，不能替代。")
        return
    identity = text(prior.get("github_release_id"))
    directory = Path(text(prior.get("original")))
    if supersede is None:
        message = f"GitHub 发布 {identity} 尚未完成，请用 {directory} 内的记录和原件显式续办。"
        raise RuntimeError(message)
    target = draft_identity(gh, supersede) if supersede.startswith("v") else supersede
    require(target == identity and version_key(version) > version_key(text(prior.get("version"))),
            "须精确指定未决发布且使用更高版本。")
    # 不将访问被拒或读取错误视为原件丢失。
    try:
        files = [file.name for file in directory.iterdir()]
    except FileNotFoundError:
        files = []
    require(RECORD_NAME.casefold() not in {name.casefold() for name in files}
            or not any(name.lower().endswith(".exe") for name in files),
            f"原件和记录仍在 {directory}，只能续办，不能替代。")
    gh.journal.event("GitHub 替代", "已明确指定无法恢复的前序", previous=prior, supersede=supersede)


def build(gh: GitHub, work: Path, pending: Path, prior: dict[str, object] | None,
          supersede: str | None) -> tuple[Record, Path]:
    commit = source_commit()
    version = app_version()
    gh.check_repository(commit)
    check_pending(gh, prior, version, supersede)
    previous = before_publish(gh, version, supersede)
    # 用已认证的 gh 在线选版，只将本轮 API 响应交给打包进程。
    pin = (ROOT / "scripts/7zip.version").read_text(encoding="ascii").strip()
    require(re.fullmatch(r"[0-9]{2}\.[0-9]{2}", pin) is not None, "7-Zip 版本无效。")
    releases = {
        "sevenZip": gh.api(f"repos/ip7z/7zip/releases/tags/{pin}"),
        "xberg": gh.api(XBERG_SOURCE.removeprefix("https://api.github.com/")),
    }
    identity = uuid.uuid4().hex
    original = work / "original"
    entry: dict[str, object] = {"github_release_id": identity, "version": version, "original": str(original),
                                "commit": commit, "github_previous": previous, "supersede": supersede or ""}
    options = ["-GithubOfficial", "-GithubReleaseId", identity, "-GithubPrevious", previous,
               "-ExpectedCommit", commit, "-ExpectedVersion", version]
    if supersede:
        options.extend(["-Supersede", supersede])
    gh.journal.event("GitHub 正式构建", "开始", **entry)
    save_pending(pending, entry)
    started = time.monotonic()
    try:
        invoke_package(original, options, gh_metadata=json.dumps(releases).encode("ascii"))
    except (OSError, subprocess.CalledProcessError):
        # 明确失败且没有生成原件才释放预留；进程意外中断不走此分支。
        if not original.exists():
            if prior is None:
                pending.unlink()
            else:
                save_pending(pending, prior)
        raise
    gh.journal.event("GitHub 正式构建", "打包结束", seconds=time.monotonic() - started)
    path = original / RECORD_NAME
    data = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
    suffix = text(data.get("suffix"))
    require(suffix_version(suffix) == version, "产物与预检版本不一致。")
    installer = original / f"{INSTALLER_PREFIX}{suffix}.exe"
    require({p.name for p in original.iterdir()} == {RECORD_NAME, installer.name}, "正式输出必须是唯一安装包和记录。")
    record = load_record(path, installer)
    require(record.github_release_id == identity and record.commit == commit and record.github_previous == previous
            and record.supersede == (supersede or ""), "正式原件与预检身份不一致。")
    save_pending(pending, {**entry, "seal": record.seal})
    return record, installer


def run_release(args: Arguments, work: Path, journal: Journal) -> None:
    gh = GitHub(journal)
    pending = publisher_directory() / f"{LOCK}.json"
    try:
        prior = mapping(parse_json(pending.read_bytes()))
    except FileNotFoundError:
        prior = None
    if args.record is not None and args.installer is not None:
        record = load_record(args.record, args.installer)
        installer = args.installer
        gh.check_repository("")
        if prior is not None:
            require(
                prior.get("github_release_id") == record.github_release_id and prior.get("version") == record.version
                and prior.get("commit") == record.commit and prior.get("github_previous") == record.github_previous
                and prior.get("supersede") == record.supersede and prior.get("seal", record.seal) == record.seal,
                "本机未决身份或原件记录不符，停止续办。",
            )
    else:
        record, installer = build(gh, work, pending, prior, args.supersede)
    journal.identify(record)
    record_path = (args.record or installer.with_name(RECORD_NAME)).resolve()
    journal.event("GitHub 原件", "已核对", installer=str(installer.resolve()), record=str(record_path))
    print("若发布中断，续办命令：python scripts/publish-github.py --release --resume",
          f'--record "{record_path}" --installer "{installer.resolve()}"', flush=True)
    try:
        publish(gh, record, installer, resume=args.resume, read_only=args.resume and prior is None)
    except SummaryError:
        pending.unlink(missing_ok=True)
        raise
    pending.unlink(missing_ok=True)
    print(f"GitHub 已确认：https://github.com/{REPOSITORY}/releases/tag/{record.tag}")


def main() -> None:
    args = parse_arguments()
    started = time.monotonic()
    work = ROOT / ".tmp" / f"github-delivery-{uuid.uuid4().hex}"
    work.mkdir(parents=True)
    journal = Journal(work / "delivery.jsonl")
    journal.event("GitHub 发布尝试", "开始", journal=str(journal.path), resume=args.resume)
    try:
        with publish_lock(LOCK):
            run_release(args, work, journal)
    except SummaryError as error:
        sys.exit(str(error))
    except (OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        journal.event("GitHub 发布尝试", "未完成，先核对远端再续办", error=str(error))
        sys.exit(f"GitHub 发布未确认：{error}")
    finally:
        print(f"GitHub 发布总耗时：{time.monotonic() - started:.2f} 秒；交付日志：{journal.path}")


if __name__ == "__main__":
    main()
