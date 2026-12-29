//! status 纯解析与脚本化仓库检查 UT（对应旧集成测试中可离线迁移的断言）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::testing::{any_fail, any_ok, err, fail, ok, truncated_stdout, FakeGit};
use std::path::Path;

#[test]
fn file_change_paths_cover_every_variant() {
    let added = FileChange::Added("a.txt".into());
    assert_eq!(added.path(), "a.txt");
    assert_eq!(added.stage_paths(), vec!["a.txt"]);
    assert_eq!(added.commit_paths(), vec!["a.txt"]);
    assert_eq!(added.display_path(), "a.txt");

    let renamed = FileChange::Renamed("old.txt".into(), "new.txt".into());
    assert_eq!(renamed.path(), "new.txt");
    assert_eq!(renamed.stage_paths(), vec!["new.txt"]);
    assert_eq!(renamed.commit_paths(), vec!["old.txt", "new.txt"]);
    assert_eq!(renamed.display_path(), "new.txt");

    for change in [
        FileChange::Modified("m.txt".into()),
        FileChange::Deleted("d.txt".into()),
    ] {
        let path = change.path().to_owned();
        assert_eq!(change.stage_paths(), vec![path.clone()]);
        assert_eq!(change.commit_paths(), vec![path]);
    }
}

#[test]
fn parse_status_covers_record_shapes() {
    assert_eq!(parse_status("").unwrap(), vec![]);
    assert_eq!(parse_status("ab\0").unwrap(), vec![], "短于 4 字节的段跳过");
    assert_eq!(
        parse_status("?? new.txt\0").unwrap(),
        vec![FileChange::Added("new.txt".into())]
    );
    assert_eq!(
        parse_status("A  staged.txt\0").unwrap(),
        vec![FileChange::Added("staged.txt".into())]
    );
    assert_eq!(
        parse_status(" M work.txt\0").unwrap(),
        vec![FileChange::Modified("work.txt".into())]
    );
    assert_eq!(
        parse_status(" T type.txt\0").unwrap(),
        vec![FileChange::Modified("type.txt".into())]
    );
    assert_eq!(
        parse_status("M  idx.txt\0").unwrap(),
        vec![FileChange::Modified("idx.txt".into())]
    );
    assert_eq!(
        parse_status("T  idx.txt\0").unwrap(),
        vec![FileChange::Modified("idx.txt".into())]
    );
    assert_eq!(
        parse_status("D  gone.txt\0").unwrap(),
        vec![FileChange::Deleted("gone.txt".into())]
    );
    assert_eq!(
        parse_status(" D gone.txt\0").unwrap(),
        vec![FileChange::Deleted("gone.txt".into())]
    );
    assert_eq!(
        parse_status("  clean.txt\0?? new.txt\0").unwrap(),
        vec![FileChange::Added("new.txt".into())],
        "双空格记录跳过且不丢后续记录"
    );
    assert_eq!(
        parse_status("?? 数据[1].txt\0").unwrap(),
        vec![FileChange::Added("数据[1].txt".into())]
    );
}

#[test]
fn parse_status_consumes_rename_and_copy_origin_segments() {
    // 旧集成测试：工作区 rename 与 MR 记录必须各解析为一个变更且不产生幽灵条目。
    assert_eq!(
        parse_status(" R wt_new.txt\0wt_old.txt\0").unwrap(),
        vec![FileChange::Renamed(
            "wt_old.txt".into(),
            "wt_new.txt".into()
        )]
    );
    assert_eq!(
        parse_status("MR mr_new.txt\0mr_old.txt\0").unwrap(),
        vec![FileChange::Renamed(
            "mr_old.txt".into(),
            "mr_new.txt".into()
        )]
    );
    assert_eq!(
        parse_status("R  new.txt\0old.txt\0 M other.txt\0").unwrap(),
        vec![
            FileChange::Renamed("old.txt".into(), "new.txt".into()),
            FileChange::Modified("other.txt".into()),
        ]
    );
    assert_eq!(
        parse_status("C  dst.txt\0src.txt\0").unwrap(),
        vec![FileChange::Added("dst.txt".into())]
    );
    let error = parse_status("R  new.txt\0").unwrap_err();
    assert!(format!("{error:#}").contains("rename/copy"), "{error:#}");
    let error = parse_status("C  dst.txt\0").unwrap_err();
    assert!(format!("{error:#}").contains("rename/copy"), "{error:#}");
}

#[test]
fn parse_status_rejects_conflicts_and_unknown_states() {
    for record in [
        "UU conflict.txt\0",
        "AU conflict.txt\0",
        "UA conflict.txt\0",
        "AA both.txt\0",
        "DD both.txt\0",
    ] {
        let error = parse_status(record).unwrap_err();
        assert!(format!("{error:#}").contains("冲突"), "{record}: {error:#}");
    }
    let error = parse_status(" Z weird.txt\0").unwrap_err();
    assert!(
        format!("{error:#}").contains("未处理的变更状态：Z"),
        "{error:#}"
    );
    let error = parse_status("Z  weird.txt\0").unwrap_err();
    assert!(
        format!("{error:#}").contains("未处理的变更状态：Z"),
        "{error:#}"
    );
}

#[test]
fn inspect_parses_slashed_upstream_branch_structurally() {
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("sub");
    std::fs::create_dir(&child).unwrap();
    let git = FakeGit::new(vec![
        ok(&["rev-parse", "--show-toplevel"], &format!("{}\n", dir.path().display())),
        // 同名标签会让 --short 返回 heads/feature/demo，配置键必须仍以 feature/demo 查询。
        ok(&["symbolic-ref", "HEAD"], "refs/heads/feature/demo\n"),
        ok(
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
            "origin/feature/demo\n",
        ),
        ok(
            &["config", "--get", "branch.feature/demo.remote"],
            "origin\n",
        ),
        ok(
            &["config", "--get", "branch.feature/demo.merge"],
            "refs/heads/feature/demo\n",
        ),
    ]);
    let info = inspect_with(&git, &child).unwrap();
    assert_eq!(info.root, dir.path());
    assert_eq!(info.branch, "feature/demo");
    assert_eq!(info.upstream, "origin/feature/demo");
    assert_eq!(info.upstream_remote, "origin");
    assert_eq!(info.upstream_branch, "feature/demo");
    git.assert_exhausted();
}

#[test]
fn inspect_without_refs_heads_prefix_keeps_merge_value() {
    let dir = tempfile::tempdir().unwrap();
    let git = FakeGit::new(vec![
        any_ok(&format!("{}\n", dir.path().display())),
        any_ok("refs/heads/main\n"),
        any_ok("main\n"),
        any_ok(".\n"),
        any_ok("main\n"),
    ]);
    let info = inspect_with(&git, dir.path()).unwrap();
    assert_eq!(info.upstream_remote, ".");
    assert_eq!(info.upstream_branch, "main");
    git.assert_exhausted();
}

#[test]
fn inspect_rejects_invalid_detached_and_upstreamless_repos() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let top_level = format!("{}\n", root.display());
    let git = FakeGit::new(vec![fail(
        &["rev-parse", "--show-toplevel"],
        128,
        "fatal: not a git repository (or any of the parent directories): .git",
    )]);
    let error = inspect_with(&git, root).unwrap_err();
    assert!(
        format!("{error:#}").contains("请重新选择项目目录"),
        "{error:#}"
    );

    let git = FakeGit::new(vec![
        any_ok(&top_level),
        fail(&["symbolic-ref", "HEAD"], 1, ""),
    ]);
    let error = inspect_with(&git, root).unwrap_err();
    assert!(format!("{error:#}").contains("detached HEAD"), "{error:#}");

    let git = FakeGit::new(vec![
        any_ok(&top_level),
        any_ok("refs/heads/main\n"),
        any_fail(128, "", "no upstream"),
    ]);
    let error = inspect_with(&git, root).unwrap_err();
    assert!(
        format!("{error:#}").contains("未配置 upstream"),
        "{error:#}"
    );

    let git = FakeGit::new(vec![
        any_ok(&top_level),
        any_ok("refs/heads/main\n"),
        any_ok("origin/main\n"),
        any_fail(1, "", ""),
    ]);
    let error = inspect_with(&git, root).unwrap_err();
    assert!(
        format!("{error:#}").contains("branch.main.remote"),
        "{error:#}"
    );

    let git = FakeGit::new(vec![
        any_ok(&top_level),
        any_ok("refs/heads/main\n"),
        any_ok("origin/main\n"),
        any_ok("origin\n"),
        err(&["config", "--get", "branch.main.merge"], "config boom"),
    ]);
    let error = inspect_with(&git, root).unwrap_err();
    assert!(
        format!("{error:#}").contains("branch.main.merge"),
        "{error:#}"
    );
    git.assert_exhausted();
}

#[test]
fn inspect_reports_actual_repository_probe_failure() {
    let root = Path::new(r"C:\repo");
    for stderr in [
        "fatal: detected dubious ownership in repository at 'C:/repo'",
        "fatal: bad config line 1 in file C:/not a git repository/.gitconfig",
    ] {
        let git = FakeGit::new(vec![fail(&["rev-parse", "--show-toplevel"], 128, stderr)]);
        let error = format!("{:#}", inspect_with(&git, root).unwrap_err());
        assert!(error.contains(stderr) && error.contains("128"), "{error}");
        assert!(error.contains("检查 Git 仓库目录"), "{error}");
        assert!(!error.contains("不是有效的 Git repository"), "{error}");
        git.assert_exhausted();
    }

    let git = FakeGit::new(vec![err(
        &["rev-parse", "--show-toplevel"],
        "启动被系统拒绝",
    )]);
    let error = format!("{:#}", inspect_with(&git, root).unwrap_err());
    assert!(error.contains("启动被系统拒绝"), "{error}");
    assert!(error.contains("检查 Git 仓库目录"), "{error}");
    assert!(error.contains("修复 Git for Windows") && error.contains("PATH"), "{error}");
    git.assert_exhausted();
}

#[test]
fn inspect_refuses_worktree_redirected_to_another_project() {
    let selected = tempfile::tempdir().unwrap();
    let redirected = tempfile::tempdir().unwrap();
    let git = FakeGit::new(vec![any_ok(&format!("{}\n", redirected.path().display()))]);
    let error = format!("{:#}", inspect_with(&git, selected.path()).unwrap_err());
    assert!(error.contains("不属于所选目录") && error.contains("GIT_WORK_TREE"), "{error}");
    git.assert_exhausted();
}

#[test]
fn git_dir_joins_relative_and_keeps_absolute() {
    let repo = Path::new("C:\\repo");
    let git = FakeGit::new(vec![any_ok(".git\n"), any_ok("C:\\elsewhere\\.git\n")]);
    assert_eq!(
        git_dir(&git, repo).unwrap(),
        PathBuf::from("C:\\repo\\.git")
    );
    assert_eq!(
        git_dir(&git, repo).unwrap(),
        PathBuf::from("C:\\elsewhere\\.git")
    );
    git.assert_exhausted();
}

fn repo_with_git_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join(".git");
    std::fs::create_dir(&git_dir).unwrap();
    (dir, git_dir)
}

#[test]
fn middle_state_detects_markers_in_precedence_order() {
    let (dir, git_dir) = repo_with_git_dir();
    let repo = dir.path();

    std::fs::create_dir(git_dir.join("rebase-merge")).unwrap();
    std::fs::write(git_dir.join("CHERRY_PICK_HEAD"), "").unwrap();
    let git = FakeGit::new(vec![any_ok(".git\n")]);
    assert!(matches!(
        middle_state_with(&git, repo).unwrap(),
        MiddleState::Other("rebase")
    ));
    std::fs::remove_dir_all(git_dir.join("rebase-merge")).unwrap();

    std::fs::create_dir(git_dir.join("rebase-apply")).unwrap();
    let git = FakeGit::new(vec![any_ok(".git\n")]);
    assert!(matches!(
        middle_state_with(&git, repo).unwrap(),
        MiddleState::Other("rebase")
    ));
    std::fs::remove_dir_all(git_dir.join("rebase-apply")).unwrap();

    let git = FakeGit::new(vec![any_ok(".git\n")]);
    assert!(matches!(
        middle_state_with(&git, repo).unwrap(),
        MiddleState::Other("cherry-pick")
    ));
    std::fs::remove_file(git_dir.join("CHERRY_PICK_HEAD")).unwrap();

    std::fs::write(git_dir.join("REVERT_HEAD"), "").unwrap();
    let git = FakeGit::new(vec![any_ok(".git\n")]);
    assert!(matches!(
        middle_state_with(&git, repo).unwrap(),
        MiddleState::Other("revert")
    ));
    std::fs::remove_file(git_dir.join("REVERT_HEAD")).unwrap();

    // 未合并条目优先报告冲突。
    let git = FakeGit::new(vec![
        any_ok(".git\n"),
        ok(
            &["diff", "--name-only", "--diff-filter=U", "-z"],
            "a.txt\0b.txt\0",
        ),
    ]);
    match middle_state_with(&git, repo).unwrap() {
        MiddleState::Merge { unresolved } => assert_eq!(unresolved, vec!["a.txt", "b.txt"]),
        _ => panic!("应为 Merge"),
    }

    // MERGE_HEAD 存在且冲突已解完：Merge 空清单。
    std::fs::write(git_dir.join("MERGE_HEAD"), "abc\n").unwrap();
    let git = FakeGit::new(vec![any_ok(".git\n"), any_ok("")]);
    match middle_state_with(&git, repo).unwrap() {
        MiddleState::Merge { unresolved } => assert!(unresolved.is_empty()),
        _ => panic!("应为 Merge"),
    }
    std::fs::remove_file(git_dir.join("MERGE_HEAD")).unwrap();

    let git = FakeGit::new(vec![any_ok(".git\n"), any_ok("")]);
    assert!(matches!(
        middle_state_with(&git, repo).unwrap(),
        MiddleState::Clean
    ));
    git.assert_exhausted();
}

#[test]
fn middle_state_propagates_git_errors() {
    let (dir, _git_dir) = repo_with_git_dir();
    let git = FakeGit::new(vec![any_fail(128, "", "nope")]);
    assert!(middle_state_with(&git, dir.path()).is_err());

    let git = FakeGit::new(vec![any_ok(".git\n"), any_fail(1, "", "diff boom")]);
    assert!(middle_state_with(&git, dir.path()).is_err());
}

#[test]
fn status_changes_parses_and_rejects_failure_and_truncation() {
    let root = Path::new("C:\\repo");
    let git = FakeGit::new(vec![ok(
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        " M a.txt\0?? b.txt\0",
    )]);
    assert_eq!(
        status_changes_with(&git, root).unwrap(),
        vec![
            FileChange::Modified("a.txt".into()),
            FileChange::Added("b.txt".into())
        ]
    );

    let git = FakeGit::new(vec![any_fail(1, "", "status boom")]);
    let error = status_changes_with(&git, root).unwrap_err();
    assert!(
        format!("{error:#}").contains("git status 失败：status boom"),
        "{error:#}"
    );

    let git = FakeGit::new(vec![crate::git_tools::testing::any_out(truncated_stdout(
        " M a.txt\0",
    ))]);
    let error = status_changes_with(&git, root).unwrap_err();
    assert!(format!("{error:#}").contains("不完整"), "{error:#}");

    let git = FakeGit::new(vec![err(
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        "spawn gone",
    )]);
    assert!(format!("{:#}", status_changes_with(&git, root).unwrap_err()).contains("spawn gone"));
}
