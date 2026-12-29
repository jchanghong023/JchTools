"""为独立验证命令保留本机可核对的提交回执."""

from __future__ import annotations

import hashlib
import json
import msvcrt
import os
import re
import shutil
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Literal

if TYPE_CHECKING:
    from collections.abc import Generator

Kind = Literal["ut", "static_check"]
_COMMIT = re.compile(r"[0-9a-f]{40}")


def _git(root: Path, *args: str) -> bytes | None:
    git = shutil.which("git")
    if git is None:
        return None
    # 只核对入口所在工作树；禁用索引写回、fsmonitor 和按需获取对象。
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("GIT_")}
    env.update(GIT_OPTIONAL_LOCKS="0", GIT_NO_LAZY_FETCH="1")
    try:
        result = subprocess.run(
            [Path(git).resolve(), "-c", "core.fsmonitor=false", *args],
            cwd=root,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    return result.stdout if result.returncode == 0 else None


def _head(root: Path) -> str | None:
    output = _git(root, "rev-parse", "--show-prefix", "HEAD")
    prefix, _, remainder = (output or b"").partition(b"\n")
    commit = remainder.rstrip(b"\r\n").decode("ascii", errors="replace")
    # 单独复制的静态检查入口不能把其祖先仓库认作自己的源码。
    return commit if not prefix.rstrip(b"\r") and _COMMIT.fullmatch(commit) else None


def _clean_at(root: Path, commit: str) -> bool:
    status = _git(
        root,
        "status",
        "--porcelain=v2",
        "--branch",
        "--no-ahead-behind",
        "-z",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    )
    rows = (status or b"").split(b"\0")
    return b"# branch.oid " + commit.encode("ascii") in rows and all(not row or row.startswith(b"# ") for row in rows)


def _directory(path: Path) -> None:
    if path.resolve() != path:
        message = f"验证证据目录不能是链接或目录联接：{path}"
        raise OSError(message)
    path.mkdir(exist_ok=True)


def _publish(path: Path, commit: str, kind: Kind, report: str | None = None, sha256: str | None = None) -> None:
    _directory(path.parent)
    data = {
        "commit": commit,
        "kind": kind,
        "status": "PASS" if sha256 is not None else "NOT VERIFIED",
        "report": report,
        "sha256": sha256,
    }
    staged: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as stream:
            staged = Path(stream.name)
            _ = stream.write(json.dumps(data, ensure_ascii=False) + "\n")
        _ = staged.replace(path)
    finally:
        if staged is not None:
            staged.unlink(missing_ok=True)


@contextmanager
def _command_lock(temp: Path, kind: Kind) -> Generator[None]:
    directory = temp / "verification-locks"
    _directory(directory)
    # 同类命令不能覆盖彼此的结果；UT 和静态检查使用不同的锁。
    with (directory / f"{kind}.lock").open("ab") as stream:
        _ = stream.seek(0)
        try:
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError as error:
            message = f"无法锁定 {kind} 提交证据：{error}"
            raise OSError(message) from error
        yield


@dataclass
class Verification:
    # 只有原有检查全部通过后，入口才提供本轮结果文件。
    report: Path | None = None


@contextmanager
def verification(root: Path, kind: Kind) -> Generator[Verification]:
    temp = root / ".tmp"
    _directory(temp)
    result = Verification()
    with _command_lock(temp, kind):
        commit = _head(root)
        if commit is None or not _clean_at(root, commit):
            # 本轮无法绑定到干净的提交，仍运行检查，但不改动既有回执。
            print(f"{kind} 提交证据：NOT VERIFIED（无法确认起始 Git 提交及干净工作树）", file=sys.stderr)
            yield result
            return

        receipt = temp / f"verification-{commit}" / f"{kind}.json"
        # 开始前先使本提交的旧成功失效，异常退出时也不会留下旧成功。
        _publish(receipt, commit, kind)

        completed = False
        try:
            yield result
            completed = True
        finally:
            if not completed:
                print(f"{kind} 提交证据：NOT VERIFIED（本轮未完成）", file=sys.stderr)

        if _head(root) != commit or not _clean_at(root, commit):
            print(f"{kind} 提交证据：NOT VERIFIED（无法确认同一干净的 Git 提交）", file=sys.stderr)
        elif result.report is None:
            print(f"{kind} 提交证据：NOT VERIFIED（本轮未通过）", file=sys.stderr)
        else:
            try:
                report = result.report.resolve(strict=True)
                relative = report.relative_to(temp)
                with report.open("rb") as stream:
                    sha256 = hashlib.file_digest(stream, "sha256").hexdigest()
                _publish(receipt, commit, kind, (Path(".tmp") / relative).as_posix(), sha256)
            except (OSError, ValueError) as error:
                print(f"{kind} 提交证据：NOT VERIFIED（无法核对或写入结果：{error}）", file=sys.stderr)
