from __future__ import annotations

import subprocess
from dataclasses import dataclass
from typing import TYPE_CHECKING

import pytest

from e2e.isolation import local, require, system_git
from e2e.model import BlockedError

if TYPE_CHECKING:
    from pathlib import Path

    from e2e.environment import Session
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence

_OLD = "notes/draft.txt"
_NEW = "notes/plan.txt"
_ADDED = "notes/checklist.txt"
_PLAN = b"Visit the lake on Saturday.\n"
_LIST = b"Binoculars\nWater\n"
_FIELD = r"选择或输入本地 Git 项目目录，例如 D:\code\my-project"
_RENAME = f"R100\t{_OLD}\t{_NEW}"
_ADD = f"A\t{_ADDED}"


@dataclass(frozen=True)
class _Repo:
    git: Path
    root: Path

    def run(self, *args: str) -> bytes:
        return subprocess.check_output(
            [self.git, "--no-pager", *args], cwd=local(self.root), stdin=subprocess.DEVNULL, stderr=subprocess.PIPE
        )

    def init(self, *, bare: bool) -> None:
        self.root.mkdir()
        options = ("--bare",) if bare else ()
        # 不复制系统或用户模板；仅在新仓库设置身份、空钩子目录和本地发布策略。
        hooks = self.root / "empty-hooks"
        hooks.mkdir()
        _ = self.run("-c", f"core.hooksPath={hooks.as_posix()}", "init", "--template=", "-b", "outing", *options)
        admin = self.root if bare else self.root / ".git"
        with local(admin / "config").open("a", encoding="utf-8") as config:
            _ = config.write(
                f"""
[core]
    hooksPath = "{hooks.as_posix()}"
    fsmonitor = false
    logAllRefUpdates = true
[user]
    name = Trip Planner
    email = planner@example.invalid
[commit]
    gpgSign = false
[push]
    gpgSign = false
    default = simple
    followTags = false
[maintenance]
    auto = false
[gc]
    auto = 0
[status]
    renames = true
"""
            )
        # 仓库级属性优先于继承的转换器，保证样本按原字节进入索引。
        info = admin / "info"
        info.mkdir(exist_ok=True)
        _ = (local(info) / "attributes").write_bytes(b"* -filter -text -ident -working-tree-encoding\n")
        keys = self.run("config", "--includes", "--null", "--name-only", "--list").lower().split(b"\0")
        unsafe = (b"remote.", b"branch.outing.", b"core.worktree", b"hook.", b"includeif.hasconfig:")
        require(not any(key.startswith(unsafe) for key in keys))
        require(self.run("config", "--get", "core.hooksPath").decode().splitlines() == [hooks.as_posix()])

    def check_target(self, remote: _Repo) -> None:
        # Git 展开 insteadOf、pushInsteadOf 和所有多值 URL 后必须只剩本轮裸仓。
        for options in ((), ("--push",)):
            urls = self.run("remote", "get-url", *options, "--all", "trip")
            require(urls.decode().splitlines() == [remote.root.as_posix()])

    def history(self) -> list[str]:
        return self.run("rev-list", "--reverse", "refs/heads/outing").decode().splitlines()


def _prepare(work: Path) -> tuple[_Repo, _Repo, str]:
    try:
        git = system_git()
        repo = _Repo(git, local(work) / "outing")
        remote = _Repo(git, work / "trip.git")
        remote.init(bare=True)
        repo.init(bare=False)
        (repo.root / "notes").mkdir()
        _ = (repo.root / _OLD).write_bytes(_PLAN)
        _ = repo.run("add", "--", _OLD)
        _ = repo.run("commit", "-m", "Plan a trip")
        _ = repo.run("remote", "add", "trip", remote.root.as_posix())
        repo.check_target(remote)
        _ = repo.run("push", "-u", "trip", "outing")
        base = repo.run("rev-parse", "HEAD").decode().strip()
        require(remote.history() == [base])
        _ = repo.run("mv", _OLD, _NEW)
        _ = (repo.root / _ADDED).write_bytes(_LIST)
        _ = repo.run("add", "-N", "--", _ADDED)
        status = repo.run("status", "--porcelain").decode().splitlines()
        require(set(status) == {f"R  {_OLD} -> {_NEW}", f" A {_ADDED}"})
        repo.check_target(remote)
    except (OSError, subprocess.CalledProcessError, UnicodeError):
        message = "无法用系统 Git 独占准备本轮工作仓与本地上游"
        raise BlockedError(message) from None
    return repo, remote, base


def _published(repo: _Repo, remote: _Repo, path: str, content: bytes) -> bool:
    target = repo.root / path
    return (
        target.is_file(follow_symlinks=False)
        and local(target).read_bytes() == content
        and repo.run("cat-file", "blob", f":{path}") == content
        and remote.run("cat-file", "blob", f"outing:{path}") == content
    )


@pytest.mark.acceptance(
    {
        "git-file-publishing/current-upstream": "321108f9e60eab25e08e178d68e4a3424aff6d8a08fc18f96cec15fbd1733562",
        "git-file-publishing/rename-published-once": "6d4d6557638cc26d2ae75fea987bf87df5f8c5c6606836d6756b2524ae841576",
        "git-file-publishing/publish-per-file": "ac502510fc1e0c12e06fda7e1adfc74c5e65182118d150ffeefd63d13cb87cee",
        "git-file-publishing/publish-intent-content": (
            "f9c6ddd01bc54c35d712e266d1c91f0a158266d936c13367f22550beef84b9dc"
        ),
        "git-file-publishing/relative-commit-messages": (
            "1071d238719ae6042030664422c6c07610f1828788f743c62d4dde4c90689c3a"
        ),
        "git-file-publishing/published-progress": "c738c6f804b99d48ed2cd9946488f05b41ee8e4e3931026dd58027f1bf458148",
    },
)
def test_git_publish(session: Session, toolbox: Toolbox, evidence: Evidence) -> None:
    repo, remote, base = _prepare(session.work)
    config = local(repo.root / ".git/config").read_bytes()
    window = toolbox.open("Git 工具")
    window.set_text(str(repo.root), placeholder=_FIELD)
    result = window.submit(
        "开始",
        ("全部完成：", "任务停止：", "任务已停止：", "没有需要提交的变更", "扫描失败："),
    )
    history = remote.history()
    commits = history[1:]
    evidence.check(
        "git-file-publishing/current-upstream",
        matched=bool(commits)
        and history[0] == base
        and local(repo.root / ".git/config").read_bytes() == config
        and repo.run("symbolic-ref", "HEAD").strip() == b"refs/heads/outing"
        and repo.run("rev-parse", "--abbrev-ref", "@{upstream}").strip() == b"trip/outing"
        and repo.history() == history
        and repo.run("rev-parse", "@{upstream}").decode().strip() == history[-1],
    )
    # 仅看最终历史无法识别一次批量推送；逐次核对裸仓分支实际收到的更新。
    updates = remote.run("reflog", "show", "--format=%H", "refs/heads/outing").decode().splitlines()
    changes = {
        commit: remote.run("diff-tree", "--no-commit-id", "-r", "-M", "--name-status", commit).decode().strip()
        for commit in commits
    }
    expected_changes = sorted(changes.values()) == [_ADD, _RENAME]
    separate = history == [base, *commits] and updates == history[::-1] and expected_changes
    clean = not repo.run("status", "--porcelain", "--untracked-files=all")
    evidence.check("git-file-publishing/publish-per-file", matched=separate and clean)
    evidence.check(
        "git-file-publishing/rename-published-once",
        matched=separate and not (repo.root / _OLD).exists() and _published(repo, remote, _NEW, _PLAN),
    )
    evidence.check(
        "git-file-publishing/publish-intent-content",
        matched=separate and _published(repo, remote, _ADDED, _LIST),
    )
    messages = {_ADD: f"update: {_ADDED}\n", _RENAME: f"update: {_NEW}\n"}
    evidence.check(
        "git-file-publishing/relative-commit-messages",
        matched=expected_changes
        and all(
            remote.run("cat-file", "commit", commit).partition(b"\n\n")[2] == messages[change].encode()
            for commit, change in changes.items()
        ),
    )
    evidence.check(
        "git-file-publishing/published-progress",
        matched=separate and result.startswith("全部完成：2 / 2 ") and "2 / 2" in window.texts(),
    )
