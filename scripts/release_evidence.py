"""按正式原件的提交关联独立报告；不运行验证、不联网."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path, PurePosixPath
from typing import TYPE_CHECKING, Literal

from scripts.release_record import (
    COMMIT,
    INSTALLER_PREFIX,
    LEGACY_FIELDS,
    RECORD_NAME,
    RELEASE_ID,
    ROOT,
    SHA256_PATTERN,
    XBERG_SOURCE,
    Digest,
    digest,
    load_record,
    mapping,
    number,
    parse_json,
    require,
    suffix_version,
    text,
)

if TYPE_CHECKING:
    from scripts.release_record import Journal, Record


Kind = Literal["ut", "static_check"]
Channel = Literal["cnb", "github"]
SUCCESS = "PASS"
NOT_VERIFIED = "NOT VERIFIED"
SUMMARY_NAME = "delivery-evidence.json"
DELIVERY_STAGE = "正式交付"
CONFIRMED = "已核对"


def confined_file(path: Path, directory: Path) -> Path:
    resolved = path.resolve(strict=True)
    require(resolved.is_relative_to(directory) and resolved.is_file(), "证据必须是 .tmp/ 内的文件。")
    return resolved


def _read_receipt(root: Path, commit: str, kind: Kind) -> dict[str, object]:
    try:
        temp = root.resolve() / ".tmp"
        require(temp.resolve(strict=True) == temp, "证据目录 .tmp/ 不可重定向。")
        path = confined_file(temp / f"verification-{commit}" / f"{kind}.json", temp)
        receipt = mapping(parse_json(path.read_text(encoding="utf-8-sig")))
        require(receipt.get("commit") == commit and receipt.get("kind") == kind, "回执的提交或类别不符。")
        if receipt.get("status") == NOT_VERIFIED:
            return {"status": NOT_VERIFIED, "reason": "验证回执未确认通过。"}
        require(receipt.get("status") == SUCCESS, "回执的状态无效。")
        report = text(receipt.get("report"))
        relative = PurePosixPath(report)
        require(
            report.startswith(".tmp/")
            and relative.as_posix() == report
            and ".." not in relative.parts
            and "\\" not in report
            and ":" not in report,
            "报告路径必须是 .tmp/ 内的仓库相对路径。",
        )
        sha256 = text(receipt.get("sha256"))
        require(SHA256_PATTERN.fullmatch(sha256), "报告的 SHA-256 无效。")
        actual = digest(confined_file(temp.parent / report, temp))
        require(actual.size > 0 and actual.sha256 == sha256, "报告为空或实际摘要与回执不符。")
    except FileNotFoundError:
        return {"status": NOT_VERIFIED, "reason": "缺少回执或报告。"}
    except (OSError, RuntimeError, TypeError, ValueError) as error:
        return {"status": NOT_VERIFIED, "reason": f"无法核对回执或报告：{error}"}
    return {"status": SUCCESS, "report": report, "sha256": sha256}


def source_evidence(commit: str, root: Path = ROOT) -> dict[str, object]:
    """仅使用原件的完整提交身份，不回退到当前工作树、版本或别的提交."""
    require(COMMIT.fullmatch(commit), "原件提交不是完整的小写 Git SHA。")
    return {"ut": _read_receipt(root, commit, "ut"), "static_check": _read_receipt(root, commit, "static_check")}


def summary(
    journal: Path,
    journal_sha256: str,
    original: dict[str, object],
    delivery: dict[str, object],
    *,
    root: Path,
) -> dict[str, object]:
    commit = text(original["commit"])
    return {
        "schema_version": 1,
        "commit": commit,
        "version": original["version"],
        "original": {"record": RECORD_NAME, **original},
        "journal": {"name": journal.name, "sha256": journal_sha256},
        "verification": {**source_evidence(commit, root), "build": SUCCESS, "delivery": delivery},
    }


def write_summary(path: Path, result: dict[str, object]) -> None:
    with path.open("x", encoding="utf-8", newline="\n") as stream:
        _ = stream.write(json.dumps(result, ensure_ascii=False, indent=2) + "\n")


class SummaryError(Exception):
    """交付已确认，只有派生的汇总文件未能生成。"""


def confirm_delivery(
    journal: Journal,
    record: Record,
    channel: Channel,
    result: str,
    url: str,
) -> None:
    """只在相应渠道确认正式交付后调用；原安装包和构建记录保持不变."""
    original = record.identity()
    delivery: dict[str, object] = {"channel": channel, "status": SUCCESS, "result": result, "url": url}
    validate_original(original, channel)
    journal.event(DELIVERY_STAGE, CONFIRMED, original=original, build=SUCCESS, delivery=delivery, summary=SUMMARY_NAME)
    path = journal.path.with_name(SUMMARY_NAME)
    try:
        write_summary(path, link_journal(journal.path, record=record))
        print(f"正式交付证据：{path}", flush=True)
    except (OSError, RuntimeError, TypeError, ValueError) as error:
        message = (
            f"{channel} 正式交付已确认，汇总生成或输出失败：{error}。无需重新发布，"
            f'可离线重建：python -m scripts.release_evidence "{journal.path}" --output <新摘要路径>'
        )
        raise SummaryError(message) from error


def validate_original(original: dict[str, object], channel: object) -> None:
    name = text(original.get("installer"))
    require(
        name.startswith(INSTALLER_PREFIX)
        and name.endswith(".exe")
        and suffix_version(name.removeprefix(INSTALLER_PREFIX).removesuffix(".exe")) == original.get("version"),
        "日志的安装包与版本身份不符。",
    )
    _ = Digest.parse(original.get("size"), original.get("sha256"))
    require(SHA256_PATTERN.fullmatch(text(original.get("record_sha256"))), "日志缺少有效的原记录摘要。")
    local_id = "github_release_id" if channel == "github" else "release_id"
    require(original.keys() == {"version", "commit", "installer", "record_sha256", "size", "sha256", local_id}
            and RELEASE_ID.fullmatch(text(original.get(local_id))), "日志中的本机原件身份与渠道不符。")


def _note_channels(row: dict[str, object], stage: object, channels: set[str]) -> None:
    if "channel" in row:
        channels.add(text(row["channel"]))
    if isinstance(stage, str):
        if stage == "发布尝试" or stage.startswith("CNB "):
            channels.add("cnb")
        elif stage == "GitHub" or stage.startswith("GitHub "):
            # 两个渠道都可用 gh 获取构建依赖，旧日志也要能离线重算。
            endpoint = row.get("endpoint")
            dependency = stage == "GitHub API" and isinstance(endpoint, str) and (
                endpoint == XBERG_SOURCE.removeprefix("https://api.github.com/")
                or re.fullmatch(r"repos/ip7z/7zip/releases/tags/[0-9]{2}\.[0-9]{2}", endpoint) is not None
            )
            if not dependency:
                channels.add("github")


def _note_identity(row: dict[str, object], channels: set[str], identities: dict[str, object]) -> None:
    require(LEGACY_FIELDS.isdisjoint(row), "不接受旧工作流交付日志。")
    if "github_release_id" in row:
        channels.add("github")
    if "release_id" in row:
        # GitHub 远端编号是整数；CNB 本机编号是 32 位十六进制字符串。
        release_id = row["release_id"]
        if isinstance(release_id, str) and RELEASE_ID.fullmatch(release_id):
            channels.add("cnb")
        else:
            require(number(release_id) > 0, "GitHub 远端发布编号无效。")
            channels.add("github")
    for key in ("github_release_id", "release_id", "record_sha256"):
        if key in row:
            require(identities.setdefault(key, row[key]) == row[key], f"日志中的 {key} 身份冲突。")


def link_journal(journal: Path, *, root: Path = ROOT, record: Record | None = None) -> dict[str, object]:
    """离线重算可信交付日志与本机回执的匹配；不复验远端渠道."""
    raw = journal.read_bytes()
    original: dict[str, object] | None = None
    delivery: dict[str, object] | None = None
    journal_channels: set[str] = set()
    identities: dict[str, object] = {}
    for line in raw.decode("utf-8-sig").split("\n"):
        if not line.strip():
            continue
        require(delivery is None, "已核对的正式交付必须是日志的最后一条事件。")
        row = mapping(parse_json(line))
        stage = row.pop("stage", None)
        state = row.pop("state", None)
        _ = row.pop("utc", None)
        _note_channels(row, stage, journal_channels)
        _note_identity(row, journal_channels, identities)
        if stage == "原件" and state == CONFIRMED:
            require(original is None, "日志包含多个正式原件身份。")
            original = row
        elif stage == DELIVERY_STAGE and state == CONFIRMED:
            require(
                original is not None and row.get("original") == original and row.get("build") == SUCCESS,
                "日志中的交付与已核对的原件或构建不符。",
            )
            delivery = mapping(row.get("delivery"))
    if original is None or delivery is None:
        message = "日志没有已核对的正式交付；不能以草稿、构建或失败尝试代替。"
        raise RuntimeError(message)
    channel = text(delivery.get("channel"))
    require(channel in ("cnb", "github") and delivery.get("status") == SUCCESS, "日志未确认有效渠道的正式交付。")
    require(not journal_channels.difference((channel,)), "日志中的尝试或原件身份与正式交付渠道冲突。")
    _ = text(delivery.get("result")), text(delivery.get("url"))
    validate_original(original, channel)
    if record is not None:
        require(original == record.identity(), "日志与提供的正式发布记录或原件不符。")
    return summary(journal, hashlib.sha256(raw).hexdigest(), original, delivery, root=root)


class Arguments(argparse.Namespace):
    journal: Path = Path()
    output: Path | None = None
    record: Path | None = None
    installer: Path | None = None
    cnb: bool = False


def main() -> None:
    parser = argparse.ArgumentParser(description="离线关联正式交付日志与本机 UT、静态检查报告。", allow_abbrev=False)
    _ = parser.add_argument("journal", type=Path, help="可信发布日志 delivery.jsonl，不是预检日志")
    _ = parser.add_argument("--output", type=Path, help="新建独立 JSON 摘要；默认写到标准输出")
    _ = parser.add_argument("--record", type=Path, help="可选：同时核对本机原件的 release-record.json")
    _ = parser.add_argument("--installer", type=Path, help="与 --record 一并提供原安装包")
    _ = parser.add_argument("--cnb", action="store_true", help="提供的是 CNB 本机正式原件，而非 GitHub 原件")
    args = parser.parse_args(namespace=Arguments())
    if (args.record is None) != (args.installer is None) or (args.cnb and args.record is None):
        parser.error("--record 与 --installer 须一并提供；--cnb 仅用于核对 CNB 原件。")
    try:
        record = (
            load_record(args.record, args.installer, local_cnb=args.cnb)
            if args.record is not None and args.installer is not None
            else None
        )
        result = link_journal(args.journal, record=record)
        if args.output is None:
            print(json.dumps(result, ensure_ascii=False, indent=2))
        else:
            write_summary(args.output, result)
    except (OSError, RuntimeError, TypeError, ValueError) as error:
        sys.exit(f"未能关联正式交付证据：{error}")


if __name__ == "__main__":
    main()
