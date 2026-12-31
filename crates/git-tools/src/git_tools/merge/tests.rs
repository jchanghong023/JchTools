//! fetch+merge 与合并提交续接 UT：脚本回放覆盖冲突/阻挡/重试/取消分类
//! （迁移旧 fetch_merge/stop_control 集成测试中可离线复现的决策分支）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::shared::GitShared;
use crate::git_tools::testing::{
    any_err, any_fail, any_ok, collect_logs, err, fail, joined, logs_fn, ok, Entry, FakeGit,
};
use std::{path::Path, time::Duration};

fn fetch_and_merge(
    git: &dyn GitRunner,
    root: &Path,
    remote: &str,
    branch: &str,
    ctx: &Ctx<'_>,
    fetched: &mut bool,
) -> MergeOutcome {
    super::fetch_and_merge(
        git, root, remote, branch, ctx, fetched,
        &MergeAttempts::default(),
    )
}

fn make_ctx<'a>(control: &'a Control, shared: &'a GitShared, log: &'a dyn Fn(&str)) -> Ctx<'a> {
    Ctx {
        control,
        shared,
        log,
        unit: Duration::ZERO,
        branch: "main",
        push_url: crate::git_tools::testing::URL,
    }
}

fn text_of(outcome: MergeOutcome) -> String {
    match outcome {
        MergeOutcome::Fatal(s) | MergeOutcome::Retryable(s) | MergeOutcome::BlockedByDirty(s) => s,
        _ => panic!("期望文本型结局"),
    }
}

fn fatal_contains(outcome: &StepOutcome, needle: &str) -> bool {
    match outcome {
        StepOutcome::Fatal(message) => message.contains(needle),
        _ => false,
    }
}

fn temp_root_with_git() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    dir
}

#[test]
fn fetch_and_merge_cancelled_upfront_starts_nothing() {
    let control = Control::default();
    control.cancel();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![]);
    let mut fetched = false;
    assert!(matches!(
        fetch_and_merge(&git, Path::new("."), "origin", "main", &ctx, &mut fetched),
        MergeOutcome::Cancelled
    ));
    assert!(git.calls().is_empty());
}

#[test]
fn fetch_failures_are_retryable_and_keep_fetched_flag() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    let git = FakeGit::new(vec![fail(
        &["fetch", "--no-recurse-submodules", "origin", "main"],
        1,
        "net down",
    )]);
    let mut fetched = false;
    let outcome = fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched);
    assert!(matches!(outcome, MergeOutcome::Retryable(_)));
    assert!(!fetched);
    assert!(
        joined(&logs).contains("git fetch 失败：net down"),
        "{}",
        joined(&logs)
    );

    let git = FakeGit::new(vec![err(
        &["fetch", "--no-recurse-submodules", "origin", "main"],
        "spawn gone",
    )]);
    let mut fetched = false;
    let outcome = fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched);
    assert!(text_of(outcome).contains("spawn gone"));
    assert!(!fetched);
}

#[test]
fn stop_after_fetch_does_not_start_merge() {
    let root = Path::new("C:\\repo");
    let control = std::rc::Rc::new(Control::default());
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![any_ok("")]);
    let control_in_hook = control.clone();
    git.on_call(move |args| {
        if args.first().map(String::as_str) == Some("fetch") {
            control_in_hook.cancel();
        }
    });
    let mut fetched = false;
    assert!(matches!(
        fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched),
        MergeOutcome::Cancelled
    ));
    assert!(fetched, "fetch 已完成，阶段记忆保留");
    assert_eq!(git.calls().len(), 1);
}

#[test]
fn incoming_and_hidden_checks_fail_closed_as_fatal() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    let git = FakeGit::new(vec![any_fail(1, "", "diff boom")]);
    let mut fetched = true;
    let outcome = fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched);
    assert!(text_of(outcome).contains("检查远端合并路径失败"));

    // 隐藏索引路径存在脏内容：未启动 merge 即阻挡。
    let dir = temp_root_with_git();
    std::fs::write(dir.path().join("z.txt"), b"dirty").unwrap();
    let git = FakeGit::new(vec![
        any_ok("z.txt\0"),
        any_ok("z.txt\0"),
        any_ok("h 100644 deadbeef 0\tz.txt\0"),
        any_ok("otherhash\n"),
    ]);
    let mut fetched = true;
    let outcome = fetch_and_merge(&git, dir.path(), "origin", "main", &ctx, &mut fetched);
    assert!(matches!(outcome, MergeOutcome::BlockedByDirty(_)));

    // 隐藏检查本身失败同样停在门外。
    let git = FakeGit::new(vec![
        any_ok("z.txt\0"),
        any_ok("z.txt\0"),
        any_fail(1, "", "ls-files boom"),
    ]);
    let mut fetched = true;
    let outcome = fetch_and_merge(&git, dir.path(), "origin", "main", &ctx, &mut fetched);
    assert!(text_of(outcome).contains("检查隐藏合并路径失败"));
}

#[test]
fn automatic_stash_refuses_to_demote_a_staged_file() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let log = |_: &str| {};
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok("c.txt\0"), any_ok("c.txt\0"), any_ok(""),
        fail(&["diff", "--cached", "--quiet", "--exit-code"], 1, ""),
        any_ok("true\n"),
    ]);
    let mut fetched = true;
    assert!(matches!(
        fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched),
        MergeOutcome::BlockedByDirty(_)
    ));
    git.assert_exhausted();
}

#[test]
fn merge_ahead_does_not_report_an_uncommitted_merge_as_success() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let log = |_: &str| {};
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        ok(&["merge", "--no-overwrite-ignore", "FETCH_HEAD"], "Automatic merge went well; stopped before committing\n"),
        any_ok(""),
        fail(&["merge-base", "--is-ancestor", "FETCH_HEAD", "HEAD"], 1, ""),
    ]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched)).contains("自动合并未完成"));
    git.assert_exhausted();
}

#[test]
fn branch_with_matching_tag_still_checks_its_merge_options() {
    let git = FakeGit::new(vec![
        fail(&["diff", "--cached", "--quiet", "--exit-code"], 1, ""),
        any_ok("false\n"),
        ok(&["symbolic-ref", "HEAD"], "refs/heads/main\n"),
        ok(
            &["config", "--get", "branch.main.mergeOptions"],
            "--autostash\n",
        ),
    ]);
    assert!(autostash_would_lose_staging(&git, Path::new("."), &Control::default()).unwrap());
    git.assert_exhausted();
}

#[test]
fn merge_success_and_conflict_classification() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    // 成功且索引无未合并条目。
    let git = FakeGit::new(vec![
        any_ok(""),
        ok(&["merge", "--no-overwrite-ignore", "FETCH_HEAD"], "merged\n"),
        any_ok(""),
    ]);
    let mut fetched = true;
    assert!(matches!(
        fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched),
        MergeOutcome::Merged
    ));

    // merge 非零且有未合并条目 → 冲突保留现场。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "conflict out"),
        any_ok("z.txt\0"),
    ]);
    let mut fetched = true;
    match fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched) {
        MergeOutcome::Conflict(files) => assert_eq!(files, vec!["z.txt"]),
        _ => panic!("应为 Conflict"),
    }

    // autostash 场景：退出码成功但索引仍有未合并条目也判冲突。
    let git = FakeGit::new(vec![any_ok(""), any_ok(""), any_ok("z.txt\0")]);
    let mut fetched = true;
    assert!(matches!(
        fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched),
        MergeOutcome::Conflict(_)
    ));

    // 未合并条目查询本身失败 → Fatal。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "boom"),
        any_fail(1, "", "diff boom"),
    ]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(
        &git,
        root,
        "origin",
        "main",
        &ctx,
        &mut fetched
    ))
    .contains("检查合并冲突失败"));
}

#[test]
fn merge_nonzero_exit_classification_chain() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    // 脏工作区阻挡（autostash 开启，未跟踪文件与远端路径重叠）。
    let git = FakeGit::new(vec![
        any_ok("z.txt\0"),
        any_ok("z.txt\0"),
        any_ok("H 100644 abc 0\tz.txt\0"),
        any_fail(1, "", "merge boom"),
        any_ok(""),
        any_ok("true\n"),
        any_ok("z.txt\0"),
    ]);
    let mut fetched = true;
    match fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched) {
        MergeOutcome::BlockedByDirty(reason) => assert_eq!(reason, "merge boom"),
        _ => panic!("应为 BlockedByDirty"),
    }

    // 不阻挡但身份缺失 → Fatal 透传身份错误。
    let git = FakeGit::new(vec![
        any_ok("z.txt\0"),
        any_ok("z.txt\0"),
        any_ok("H 100644 abc 0\tz.txt\0"),
        any_fail(1, "", "merge boom"),
        any_ok(""),
        any_ok("true\n"),
        any_ok("other.txt\0"),
        any_fail(1, "", "no identity"),
    ]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(
        &git,
        root,
        "origin",
        "main",
        &ctx,
        &mut fetched
    ))
    .contains("no identity"));

    // 身份齐备、MERGE_HEAD 仍在 → Fatal 保留中间态。
    std::fs::write(dir.path().join(".git").join("MERGE_HEAD"), "abc\n").unwrap();
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "merge boom"),
        any_ok(""),
        any_ok("false\n"),
        any_ok(""),
        any_ok(""),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
        any_ok(".git\n"),
    ]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(
        &git,
        root,
        "origin",
        "main",
        &ctx,
        &mut fetched
    ))
    .contains("自动合并未完成"));
    std::fs::remove_file(dir.path().join(".git").join("MERGE_HEAD")).unwrap();

    // 退出码 129 与无退出码 → Fatal（确定性失败不重试）。
    for entry in [
        any_fail(129, "", "usage boom"),
        crate::git_tools::testing::any_out(crate::git_tools::testing::output(
            false,
            None,
            "",
            "signalled",
        )),
    ] {
        let git = FakeGit::new(vec![
            any_ok(""),
            entry,
            any_ok(""),
            any_ok("false\n"),
            any_ok(""),
            any_ok(""),
            any_ok("A <a@x>\n"),
            any_ok("A <a@x>\n"),
            any_ok(".git\n"),
        ]);
        let mut fetched = true;
        assert!(matches!(
            fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched),
            MergeOutcome::Fatal(_)
        ));
    }

    // 其余非零退出 → Retryable。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "temporary merge boom"),
        any_ok(""),
        any_ok("false\n"),
        any_ok(""),
        any_ok(""),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
        any_ok(".git\n"),
    ]);
    let mut fetched = true;
    match fetch_and_merge(&git, root, "origin", "main", &ctx, &mut fetched) {
        MergeOutcome::Retryable(reason) => assert_eq!(reason, "temporary merge boom"),
        _ => panic!("应为 Retryable"),
    }

    // merge 命令执行错误 → Retryable。
    let git = FakeGit::new(vec![any_ok(""), any_err("merge spawn gone")]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(
        &git,
        root,
        "origin",
        "main",
        &ctx,
        &mut fetched
    ))
    .contains("merge spawn gone"));

    // 阻挡状态查询失败 → Fatal。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "merge boom"),
        any_ok(""),
        any_ok("false\n"),
        any_fail(1, "", "status boom"),
    ]);
    let mut fetched = true;
    assert!(text_of(fetch_and_merge(
        &git,
        root,
        "origin",
        "main",
        &ctx,
        &mut fetched
    ))
    .contains("检查合并阻挡状态失败"));
}

#[test]
fn stop_at_merge_log_boundary_does_not_start_merge() {
    let dir = temp_root_with_git();
    let control = Control::default();
    let shared = GitShared::new();
    let log = {
        let control = &control;
        move |line: &str| {
            if line == "git merge --no-overwrite-ignore FETCH_HEAD" {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![any_ok("")]);
    let mut fetched = true;
    assert!(matches!(
        fetch_and_merge(&git, dir.path(), "origin", "main", &ctx, &mut fetched),
        MergeOutcome::Cancelled
    ));
    assert!(git.calls().iter().all(|args| args[0] != "merge"), "不得启动 merge");
}

#[test]
fn incoming_merge_paths_intersects_differing_paths() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let git = FakeGit::new(vec![any_ok("")]);
    assert_eq!(incoming_merge_paths(&git, root, &control).unwrap(), "");

    let git = FakeGit::new(vec![
        any_ok("a.txt\0b.txt\0c.txt\0"),
        any_ok("b.txt\0c.txt\0"),
    ]);
    assert_eq!(
        incoming_merge_paths(&git, root, &control).unwrap(),
        "b.txt\0c.txt\0"
    );

    let git = FakeGit::new(vec![any_ok("a.txt\0"), any_ok("")]);
    assert_eq!(incoming_merge_paths(&git, root, &control).unwrap(), "");

    let cancelled = Control::default();
    cancelled.cancel();
    assert!(incoming_merge_paths(&FakeGit::new(vec![]), root, &cancelled).is_err());
}

#[test]
fn dirty_blocker_variants() {
    let root = Path::new("C:\\repo");
    let control = Control::default();

    // autostash 开启：未跟踪路径在目录前缀上重叠也阻挡。
    let git = FakeGit::new(vec![any_ok("true\n"), any_ok("dir/file.txt\0")]);
    assert!(merge_has_dirty_blocker(&git, root, "dir\0", &control).unwrap());
    let git = FakeGit::new(vec![any_ok("true\n"), any_ok("other.txt\0")]);
    assert!(!merge_has_dirty_blocker(&git, root, "z.txt\0", &control).unwrap());

    // autostash 关闭：已暂存内容一律阻挡。
    let git = FakeGit::new(vec![any_ok("false\n"), any_ok(""), any_ok("staged.txt\0")]);
    assert!(merge_has_dirty_blocker(&git, root, "z.txt\0", &control).unwrap());

    // 无暂存且变更不重叠 → 放行；rename 旧路径重叠 → 阻挡。
    let git = FakeGit::new(vec![
        any_ok("false\n"),
        any_ok(" M other.txt\0"),
        any_ok(""),
    ]);
    assert!(!merge_has_dirty_blocker(&git, root, "z.txt\0", &control).unwrap());
    let git = FakeGit::new(vec![
        any_ok("false\n"),
        any_ok("R  new.txt\0old.txt\0"),
        any_ok(""),
    ]);
    assert!(merge_has_dirty_blocker(&git, root, "old.txt\0", &control).unwrap());

    let cancelled = Control::default();
    cancelled.cancel();
    assert!(merge_has_dirty_blocker(&FakeGit::new(vec![]), root, "", &cancelled).is_err());
}

#[test]
fn hidden_blocker_batches_long_path_lists() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    assert!(!merge_has_hidden_dirty_blocker(&FakeGit::new(vec![]), root, "", &control).unwrap());

    let incoming: String = (0..60)
        .map(|i| format!("{i:03}{}\0", "x".repeat(100)))
        .collect();
    let entries: Vec<Entry> = (0..4).map(|_| any_ok("")).collect();
    let git = FakeGit::new(entries);
    assert!(!merge_has_hidden_dirty_blocker(&git, root, &incoming, &control).unwrap());
    assert_eq!(
        git.calls().len(),
        4,
        "路径预算把查询拆为固定批数：{}",
        git.calls().len()
    );
}

#[test]
fn hidden_entries_parse_and_compare_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control = Control::default();
    std::fs::write(root.join("a.txt"), b"content").unwrap();

    // 解析形态错误逐项拒绝。
    for (entries, want) in [
        ("garbage\0", "缺少路径分隔符"),
        ("h 100644 abc\ta.txt\0", "元数据不完整"),
        ("hh 100644 abc 0\ta.txt\0", "索引标记无效"),
    ] {
        let git = FakeGit::new(vec![]);
        let error =
            hidden_index_entries_have_dirty_content(&git, root, entries, &control).unwrap_err();
        assert!(
            format!("{error:#}").contains(want),
            "{entries:?}: {error:#}"
        );
    }

    // 普通（大写）标记跳过；小写标记但文件不存在（稀疏检出）放行。
    let git = FakeGit::new(vec![]);
    assert!(!hidden_index_entries_have_dirty_content(
        &git,
        root,
        "H 100644 abc 0\ta.txt\0",
        &control
    )
    .unwrap());
    assert!(!hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 100644 abc 0\tmissing.txt\0",
        &control
    )
    .unwrap());

    // 哈希一致放行、不一致阻挡。
    let git = FakeGit::new(vec![ok(
        &["hash-object", "--path=a.txt", "--", "a.txt"],
        "abc\n",
    )]);
    assert!(!hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 100644 abc 0\ta.txt\0",
        &control
    )
    .unwrap());
    let git = FakeGit::new(vec![any_ok("different\n")]);
    assert!(hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 100644 abc 0\ta.txt\0",
        &control
    )
    .unwrap());

    // 目录冒充普通文件 → 阻挡；未知 mode → 拒绝核对。
    std::fs::create_dir(root.join("adir")).unwrap();
    let git = FakeGit::new(vec![]);
    assert!(hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 100644 abc 0\tadir\0",
        &control
    )
    .unwrap());
    let error =
        hidden_index_entries_have_dirty_content(&git, root, "h 160000 abc 0\ta.txt\0", &control)
            .unwrap_err();
    assert!(format!("{error:#}").contains("文件类型"), "{error:#}");

    // 链接模式 + core.symlinks=false 时以 --no-filters 哈希核对。
    let git = FakeGit::new(vec![any_ok("false\n"), any_ok("abc\n")]);
    assert!(!hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 120000 abc 0\ta.txt\0",
        &control
    )
    .unwrap());
    // 非模拟链接的普通文件无法核对 → 阻挡。
    let git = FakeGit::new(vec![any_ok("true\n")]);
    assert!(hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 120000 abc 0\ta.txt\0",
        &control
    )
    .unwrap());

    // 取消检查在元数据读取前生效。
    let cancelled = Control::default();
    cancelled.cancel();
    assert!(hidden_index_entries_have_dirty_content(
        &FakeGit::new(vec![]),
        root,
        "h 100644 abc 0\ta.txt\0",
        &cancelled
    )
    .is_err());
}

#[cfg(windows)]
#[path = "../../../../../build_support/junction_tests.rs"]
mod junction_tests;

#[test]
fn hidden_symlink_target_compared_when_link_creatable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control = Control::default();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file("target.txt", root.join("link.txt"));
    #[cfg(not(windows))]
    let created = std::os::unix::fs::symlink("target.txt", root.join("link.txt"));
    // 普通 Windows 账号不一定能创建文件符号链接。此时使用同样由 read_link 读取的
    // 真实目录链接，仍经工作树元数据、Git 索引类型和目标原文三重核对。
    let target = match created {
        Ok(()) => std::path::PathBuf::from("target.txt"),
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(1314) => {
            let destination = root.join("target");
            std::fs::create_dir(&destination).unwrap();
            let link = root.join("link.txt");
            junction_tests::make_dir_link(&link, &destination).unwrap();
            let value = std::fs::read_link(link).unwrap();
            assert_eq!(value.canonicalize().unwrap(), destination.canonicalize().unwrap());
            value
        }
        Err(error) => panic!("无法创建文件符号链接夹具：{error}"),
    };
    let git = FakeGit::new(vec![ok(&["cat-file", "blob", "abc"], target.to_str().unwrap())]);
    assert!(!hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 120000 abc 0\tlink.txt\0",
        &control
    )
    .unwrap());
    let git = FakeGit::new(vec![ok(&["cat-file", "blob", "abc"], "other.txt")]);
    assert!(hidden_index_entries_have_dirty_content(
        &git,
        root,
        "h 120000 abc 0\tlink.txt\0",
        &control
    )
    .unwrap());
}

fn staging_ok() -> Vec<Entry> {
    vec![any_ok(""), any_ok("")]
}

#[test]
fn complete_merge_commit_happy_and_verified_retry_paths() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    // 直接成功。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_ok(""));
    let git = FakeGit::new(entries);
    let mut attempt = 0;
    assert!(matches!(
        complete_merge_commit(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));
    git.assert_exhausted();

    // 非零退出但现场已干净且父提交吻合 → 视为已提交。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "hook noise"));
    entries.extend([any_ok(".git\n"), any_ok(""), any_ok("head p1 p2\n")]);
    let git = FakeGit::new(entries);
    assert!(matches!(
        complete_merge_commit(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));

    // 父提交不吻合 → Fatal 保留现场。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "hook noise"));
    entries.extend([any_ok(".git\n"), any_ok(""), any_ok("head px py\n")]);
    let git = FakeGit::new(entries);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "不是预期的合并提交"));
}

#[test]
fn complete_merge_commit_classifies_middle_states() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let mut attempt = 0;

    // 仍有未解决冲突 → Conflict。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "boom"));
    entries.extend([any_ok(".git\n"), any_ok("z.txt\0")]);
    let git = FakeGit::new(entries);
    match complete_merge_commit(&git, root, &ctx, &mut attempt) {
        StepOutcome::Conflict(files) => assert_eq!(files, vec!["z.txt"]),
        _ => panic!("应为 Conflict"),
    }

    // commit 执行错误同样先核实真实状态。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_err("spawn gone"));
    entries.extend([any_ok(".git\n"), any_ok("z.txt\0")]);
    let git = FakeGit::new(entries);
    assert!(matches!(
        complete_merge_commit(&git, root, &ctx, &mut attempt),
        StepOutcome::Conflict(_)
    ));

    // 干净但父提交查询失败 → Fatal。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "boom"));
    entries.extend([
        any_ok(".git\n"),
        any_ok(""),
        any_fail(1, "", "rev-list boom"),
    ]);
    let git = FakeGit::new(entries);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "核实合并提交失败"));

    // 现场查询失败 → Fatal。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "boom"));
    entries.push(any_fail(128, "", "git-dir boom"));
    let git = FakeGit::new(entries);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "核实合并现场失败"));

    // 其他未完成操作（rebase）→ Fatal 点名种类。
    std::fs::create_dir(dir.path().join(".git").join("rebase-merge")).unwrap();
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "boom"));
    entries.push(any_ok(".git\n"));
    let git = FakeGit::new(entries);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "未完成的 rebase"));
    std::fs::remove_dir_all(dir.path().join(".git").join("rebase-merge")).unwrap();
}

#[test]
fn complete_merge_commit_retries_only_commit_stage() {
    let dir = temp_root_with_git();
    let root = dir.path();
    std::fs::write(dir.path().join(".git").join("MERGE_HEAD"), "p2\n").unwrap();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let mut attempt = 0;

    // 合并仍在进行（无未解决条目）→ 退避后只重试 commit，第二轮成功。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "hook once"));
    entries.extend([
        any_ok(".git\n"),
        any_ok(""),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
    ]);
    entries.extend(staging_ok());
    entries.push(any_ok(""));
    let git = FakeGit::new(entries);
    assert!(matches!(
        complete_merge_commit(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));
    assert_eq!(attempt, 1);
    git.assert_exhausted();
}

#[test]
fn complete_merge_commit_fatal_and_cancel_edges() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let control = Control::default();
    control.cancel();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let mut attempt = 0;
    assert!(matches!(
        complete_merge_commit(&FakeGit::new(vec![]), root, &ctx, &mut attempt),
        StepOutcome::Cancelled
    ));

    let control = Control::default();
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![any_fail(128, "", "no merge")]);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "读取合并父提交失败"));

    // 合并暂存区含范围外文件 → Fatal。
    let git = FakeGit::new(vec![any_ok("p1\np2\n"), any_ok("extra.txt\0"), any_ok("")]);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "extra.txt"));

    // 提交失败后身份缺失 → Fatal。
    let mut entries = vec![any_ok("p1\np2\n")];
    entries.extend(staging_ok());
    entries.push(any_fail(1, "", "boom"));
    std::fs::write(dir.path().join(".git").join("MERGE_HEAD"), "p2\n").unwrap();
    entries.extend([any_ok(".git\n"), any_ok(""), any_fail(1, "", "no identity")]);
    let git = FakeGit::new(entries);
    let outcome = complete_merge_commit(&git, root, &ctx, &mut attempt);
    assert!(fatal_contains(&outcome, "no identity"));
    std::fs::remove_file(dir.path().join(".git").join("MERGE_HEAD")).unwrap();
}

#[test]
fn stopping_during_merge_prevents_further_git_operations() {
    let dir = temp_root_with_git();
    let shared = GitShared::new();
    let log = |_: &str| {};
    for (stop_on, entries) in [
        (
            "HEAD...FETCH_HEAD",
            vec![any_fail(1, "", "cannot compare revisions")],
        ),
        (
            "ls-files",
            vec![
                any_ok("z.txt\0"),
                any_ok("z.txt\0"),
                any_fail(1, "", "index unreadable"),
            ],
        ),
        (
            "--no-overwrite-ignore",
            vec![any_ok(""), ok(&["merge", "--no-overwrite-ignore", "FETCH_HEAD"], "Merged\n")],
        ),
        (
            "--diff-filter=U",
            vec![any_ok(""), any_ok(""), any_ok("z.txt\0")],
        ),
        (
            "merge.autoStash",
            vec![
                any_ok(""),
                any_fail(1, "", "merge failed"),
                any_ok(""),
                any_ok("false"),
            ],
        ),
        (
            "GIT_AUTHOR_IDENT",
            vec![
                any_ok(""),
                any_fail(1, "", "merge failed"),
                any_ok(""),
                any_ok("false"),
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "no identity"),
            ],
        ),
        (
            "GIT_COMMITTER_IDENT",
            vec![
                any_ok(""),
                any_fail(1, "", "merge failed"),
                any_ok(""),
                any_ok("false"),
                any_ok(""),
                any_ok(""),
                any_ok("Author"),
                any_ok("Committer"),
            ],
        ),
    ] {
        let git = FakeGit::new(entries);
        let control = git.stop_on_argument(stop_on);
        let ctx = make_ctx(&control, &shared, &log);
        let mut fetched = true;
        assert!(
            matches!(
                fetch_and_merge(&git, dir.path(), "origin", "main", &ctx, &mut fetched),
                MergeOutcome::Cancelled
            ),
            "merge must stop after {stop_on}"
        );
        git.assert_exhausted();
    }
}

#[test]
fn failed_merge_refuses_to_retry_if_git_directory_cannot_be_read() {
    let dir = temp_root_with_git();
    let control = Control::default();
    let shared = GitShared::new();
    let log = |_: &str| {};
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "merge failed"),
        any_ok(""),
        any_ok("false"),
        any_ok(""),
        any_ok(""),
        any_ok("Author"),
        any_ok("Committer"),
        fail(&["rev-parse", "--git-path", "."], 128, "directory missing"),
    ]);
    let mut fetched = true;
    let outcome = fetch_and_merge(&git, dir.path(), "origin", "main", &ctx, &mut fetched);
    assert!(matches!(
        outcome,
        MergeOutcome::Fatal(message) if message.contains("检查合并现场失败") && message.contains("directory missing")
    ));
}

#[test]
fn resolved_merge_stop_preserves_merge_marker_and_does_not_retry_commit() {
    let dir = temp_root_with_git();
    let root = dir.path();
    let marker = root.join(".git").join("MERGE_HEAD");
    std::fs::write(&marker, "p2\n").unwrap();
    let shared = GitShared::new();
    let log = |_: &str| {};
    for (stop_on, tail) in [
        ("MERGE_HEAD", vec![]),
        ("--cached", vec![any_ok("resolved.txt\0")]),
        (
            "--no-edit",
            vec![any_ok(""), any_ok(""), any_fail(1, "", "hook failed")],
        ),
        (
            "--diff-filter=U",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_ok(".git\n"),
                any_ok(""),
            ],
        ),
        (
            "GIT_AUTHOR_IDENT",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_ok(".git\n"),
                any_ok(""),
                any_fail(1, "", "no identity"),
            ],
        ),
        (
            "GIT_COMMITTER_IDENT",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_ok(".git\n"),
                any_ok(""),
                any_ok("Author"),
                any_ok("Committer"),
            ],
        ),
    ] {
        let mut entries = vec![ok(&["rev-parse", "HEAD", "MERGE_HEAD"], "p1\np2\n")];
        entries.extend(tail);
        let git = FakeGit::new(entries);
        let control = git.stop_on_argument(stop_on);
        let ctx = make_ctx(&control, &shared, &log);
        let mut attempt = 0;
        assert!(
            matches!(
                complete_merge_commit(&git, root, &ctx, &mut attempt),
                StepOutcome::Cancelled
            ),
            "resolved merge must stop after {stop_on}"
        );
        assert_eq!(attempt, 0, "{stop_on}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "p2\n");
        git.assert_exhausted();
    }
}
