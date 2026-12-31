//! 任务主流程 UT：脚本回放逐文件 add→commit→验证→push 及续接/收尾分支
//! （迁移旧 basic_commit/staging_protection/stop_control 的可离线决策断言）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
mod resume;
use crate::git_tools::status::FileChange;
use crate::git_tools::testing::{
    any_err, any_fail, any_ok, checked_message, collect_logs, fail, joined, logs_fn, ok,
    push_probe, push_reply, pushed, rejected_push, Entry, FakeGit,
};
use std::{path::Path, sync::Arc, time::Duration};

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

fn describe(outcome: &StepOutcome) -> String {
    match outcome {
        StepOutcome::Done => "Done".to_owned(),
        StepOutcome::Cancelled => "Cancelled".to_owned(),
        StepOutcome::PushUnconfirmed => "PushUnconfirmed".to_owned(),
        StepOutcome::Conflict(files) => format!("Conflict({files:?})"),
        StepOutcome::Fatal(message) => message.clone(),
    }
}

fn fatal_text(outcome: &StepOutcome) -> String {
    match outcome {
        StepOutcome::Fatal(message) => message.clone(),
        _ => panic!("期望 Fatal"),
    }
}

#[test]
fn argument_builders_match_contract() {
    assert_eq!(add_args(&["a.txt".into()]), vec!["add", "--", "a.txt"]);
    assert_eq!(
        commit_args("update: a.txt", &["a.txt".into(), "b.txt".into()]),
        vec![
            "commit",
            "--only",
            "-m",
            "update: a.txt",
            "--",
            "a.txt",
            "b.txt"
        ]
    );
}

#[test]
fn happy_path_single_added_file() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        ok(&["add", "--", "a.txt"], ""),
        any_ok("[main abc] update: a.txt\n"),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Added("a.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(matches!(outcome, StepOutcome::Done));
    assert!(
        joined(&logs).contains("push 成功：a.txt"),
        "{}",
        joined(&logs)
    );
    git.assert_exhausted();
}

#[test]
fn partially_staged_file_is_protected_before_add() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    let git = FakeGit::new(vec![any_ok("MM a.txt\0")]);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Modified("a.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(fatal_text(&outcome).contains("部分暂存状态受保护"));
    assert_eq!(git.calls().len(), 1, "不得执行 add");

    let git = FakeGit::new(vec![any_fail(1, "", "status boom")]);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Added("a.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    let text = fatal_text(&outcome);
    assert!(
        text.contains("status boom") && text.contains("add 前预检"),
        "{text}"
    );

    let cancelled = Control::default();
    cancelled.cancel();
    let ctx = make_ctx(&cancelled, &shared, &log);
    let git = FakeGit::new(vec![any_ok("")]);
    assert!(matches!(
        process_change_inner(
            &git,
            root,
            &FileChange::Added("a.txt".into()),
            "origin",
            "main",
            &ctx
        ),
        StepOutcome::Cancelled
    ));
    assert_eq!(git.calls().len(), 1);
}

#[test]
fn add_failures_retry_and_prestaged_deletion_skips_add() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);

    // add 普通失败：核实非预暂存删除后退避，只重跑 add 阶段。
    let git = FakeGit::new(vec![
        any_ok(""),
        fail(&["add", "--", "a.txt"], 1, "add boom"),
        any_ok(" A a.txt\0"),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Added("a.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(matches!(outcome, StepOutcome::Done));
    git.assert_exhausted();

    // add 执行错误同样只重试 add。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_err("spawn gone"),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Added("a.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(matches!(outcome, StepOutcome::Done));

    // 预暂存删除：add 必然失败，核实 `D ` 后跳过直接提交。
    let dir = tempfile::tempdir().unwrap();
    let git = FakeGit::new(vec![
        any_ok(""),
        any_fail(1, "", "pathspec did not match"),
        any_ok("D  gone.txt\0"),
        any_ok(""),
        any_ok("D\0gone.txt\0"),
        checked_message("gone.txt"),
        pushed("a1"),
    ]);
    let outcome = process_change_inner(
        &git,
        dir.path(),
        &FileChange::Deleted("gone.txt".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(
        matches!(&outcome, StepOutcome::Done),
        "{}",
        describe(&outcome)
    );
    assert!(joined(&logs).contains("跳过 add 直接提交"));

    // 结构危险（删除路径被目录占用）在预检即 Fatal，不写索引。
    std::fs::create_dir(dir.path().join("slot")).unwrap();
    let git = FakeGit::new(vec![any_ok("")]);
    let outcome = process_change_inner(
        &git,
        dir.path(),
        &FileChange::Deleted("slot".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(fatal_text(&outcome).contains("已被目录替换"));
    assert_eq!(git.calls().len(), 1);
}

#[test]
fn commit_nonzero_exit_is_verified_against_real_state() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let change = FileChange::Added("a.txt".into());

    // 仍有脏内容 → 只重试 commit。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "hook"),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
        any_ok(" A a.txt\0"),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    assert!(matches!(
        process_change_inner(&git, root, &change, "origin", "main", &ctx),
        StepOutcome::Done
    ));

    // 路径已干净（实际已提交）→ 继续验证与 push。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "post hook"),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    assert!(matches!(
        process_change_inner(&git, root, &change, "origin", "main", &ctx),
        StepOutcome::Done
    ));

    // 身份缺失 → Fatal 透传。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "hook"),
        any_fail(1, "", "no identity"),
    ]);
    let outcome = process_change_inner(&git, root, &change, "origin", "main", &ctx);
    assert!(fatal_text(&outcome).contains("no identity"));

    // 提交后状态核实失败 → Fatal。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "hook"),
        any_ok("A <a@x>\n"),
        any_ok("A <a@x>\n"),
        any_fail(1, "", "status boom"),
    ]);
    let outcome = process_change_inner(&git, root, &change, "origin", "main", &ctx);
    assert!(fatal_text(&outcome).contains("核实提交状态失败"));

    // commit 执行错误 → 重试 commit。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_err("spawn gone"),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    assert!(matches!(
        process_change_inner(&git, root, &change, "origin", "main", &ctx),
        StepOutcome::Done
    ));
}

#[test]
fn successful_hook_cannot_change_the_published_commit_message() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let log = |_: &str| {};
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        ok(
            &["log", "-1", "--format=format:%H%x00%B", "HEAD", "--"],
            "1234\0ABC-1 update: a.txt\n",
        ),
    ]);
    let outcome = process_change_inner(
        &git, root, &FileChange::Added("a.txt".into()), "origin", "main", &ctx,
    );
    assert!(fatal_text(&outcome).contains("提交信息"), "{}", describe(&outcome));
    git.assert_exhausted();
}

#[test]
fn commit_boundary_stop_and_verify_failure() {
    let root = Path::new("C:\\repo");
    let shared = GitShared::new();
    let change = FileChange::Added("a.txt".into());

    // commit 命令日志处取消：不启动 commit。
    let control = Control::default();
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("git commit --only") {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![any_ok(""), any_ok("")]);
    assert!(matches!(
        process_change_inner(&git, root, &change, "origin", "main", &ctx),
        StepOutcome::Cancelled
    ));
    assert_eq!(git.calls().len(), 2);

    // 单文件验证不符 → Fatal（G-05）。
    let control = Control::default();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("M\0other.txt\0"),
    ]);
    let outcome = process_change_inner(&git, root, &change, "origin", "main", &ctx);
    assert!(fatal_text(&outcome).contains("commit 验证"));

    // push 冲突原样透传。
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        rejected_push(),
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "conflict"),
        any_ok("z.txt\0"),
    ]);
    match process_change_inner(&git, root, &change, "origin", "main", &ctx) {
        StepOutcome::Conflict(files) => assert_eq!(files, vec!["z.txt"]),
        _ => panic!("应为 Conflict"),
    }
}

#[test]
fn modified_submodule_structure_gate_then_happy_path() {
    let dir = tempfile::tempdir().unwrap();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok(""),
        any_ok("100644 blob xyz\tsub\0"),
        any_ok(""),
        any_ok(""),
        any_ok("M\0sub\0"),
        checked_message("sub"),
        pushed("a1"),
    ]);
    let outcome = process_change_inner(
        &git,
        dir.path(),
        &FileChange::Modified("sub".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(
        matches!(&outcome, StepOutcome::Done),
        "{}",
        describe(&outcome)
    );
}

#[test]
fn ahead_behind_parses_counts_and_errors() {
    let root = Path::new("C:\\repo");
    let git = FakeGit::new(vec![any_ok("2\t3\n")]);
    assert_eq!(ahead_behind(&git, root).unwrap(), (2, 3));

    let git = FakeGit::new(vec![any_err("spawn gone")]);
    assert!(
        format!("{:#}", ahead_behind(&git, root).unwrap_err()).contains("执行 git rev-list 失败")
    );
    let git = FakeGit::new(vec![any_fail(1, "", "rev-list boom")]);
    assert!(format!("{:#}", ahead_behind(&git, root).unwrap_err()).contains("rev-list boom"));
    let git = FakeGit::new(vec![any_ok("5\n")]);
    assert!(format!("{:#}", ahead_behind(&git, root).unwrap_err()).contains("--count 输出"));
    let git = FakeGit::new(vec![any_ok("x\t3\n")]);
    assert!(format!("{:#}", ahead_behind(&git, root).unwrap_err()).contains("远端领先数"));
    let git = FakeGit::new(vec![any_ok("2\tx\n")]);
    assert!(format!("{:#}", ahead_behind(&git, root).unwrap_err()).contains("本地领先数"));
}

#[test]
fn finish_without_changes_reports_sync_state_honestly() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    for (result, detail, state) in [
        (any_ok("0\t0\n"), "HEAD 与本地已知 upstream 记录一致", "完成"),
        (any_ok("3\t0\n"), "远端领先 3 个提交", "完成"),
        (any_fail(1, "", "rev-list boom"), "无法核实与远端的同步状态", "失败"),
    ] {
        let git = FakeGit::new(startup_script(root, "", result));
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &control, &|_| {}, &shared);
        assert!(text.contains(detail), "{text}");
        assert_eq!(shared.state(), state);
        git.assert_exhausted();
    }
}

#[test]
fn stopped_startup_never_runs_the_next_probe() {
    let dir = temp_repo();
    let root = dir.path();
    for stop in [
        "--show-toplevel",
        "branch.main.remote",
        "branch.main.pushRemote",
        "--push",
        "--git-path",
        "--diff-filter=U",
    ] {
        let git = FakeGit::new(startup_script(root, "", any_ok("0\t0\n")));
        let control = git.stop_on_argument(stop);
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &control, &|_| {}, &shared);
        assert!(text.contains("已停止"), "{stop}: {text}");
        assert_eq!(shared.state(), "已停止");
        assert!(
            git.calls().last().unwrap().iter().any(|arg| arg == stop),
            "{stop}"
        );
    }
}

#[test]
fn push_retry_stops_on_changed_branch_upstream_address_or_head() {
    let dir = temp_repo();
    let root = dir.path();
    for (probe, reason) in [
        (vec![any_ok("refs/heads/topic\n")], "当前分支"),
        (
            {
                let mut entries = push_probe("a1");
                entries[3] = any_ok("fork\n");
                entries
            },
            "pushRemote",
        ),
        (
            {
                let mut entries = push_probe("a1");
                entries[3] = any_err("无法读取配置");
                entries
            },
            "pushRemote",
        ),
        (
            vec![
                any_ok("refs/heads/main\n"),
                any_ok("other\n"),
                any_ok("refs/heads/main\n"),
            ],
            "上游",
        ),
        (
            vec![
                any_ok("refs/heads/main\n"),
                any_ok("origin\n"),
                any_ok("refs/heads/topic\n"),
            ],
            "上游",
        ),
        (
            {
                let mut entries = push_probe("a1");
                entries[7] = any_ok("https://other.example/repo.git\n");
                entries[8] = any_ok("https://other.example/repo.git\n");
                entries
            },
            "地址",
        ),
        (push_probe("a2"), "HEAD"),
    ] {
        let mut entries = startup_script(root, "", any_ok("0\t1\n"));
        entries.push(ok(&["rev-parse", "HEAD"], "a1\n"));
        entries.push(push_reply("a1", any_fail(1, "", "offline")));
        entries.extend(probe);
        let git = FakeGit::new(entries);
        pending("a1").save(&git, root).unwrap();
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
        assert!(text.contains(reason), "{text}");
        assert_eq!(shared.state(), "失败");
        assert_eq!(shared.done.load(Ordering::Relaxed), 0);
        assert_eq!(
            git.calls().iter().filter(|call| call[0] == "push").count(),
            1
        );
        assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "a1");
    }
}

#[test]
fn intent_to_add_is_staged_in_full_before_commit_and_push() {
    let dir = temp_repo();
    let root = dir.path();
    let mut entries = startup_script(root, " A a.txt\0", any_ok("0\t0\n"));
    entries.extend([
        any_ok(" A a.txt\0"),
        ok(&["add", "--", "a.txt"], ""),
        ok(
            &["commit", "--only", "-m", "update: a.txt", "--", "a.txt"],
            "",
        ),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let git = FakeGit::new(entries);
    let shared = Arc::new(GitShared::new());
    let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
    assert!(text.contains("全部完成：1 / 1"), "{text}");
    git.assert_exhausted();
}

#[test]
fn verified_pending_file_is_retried_before_the_next_file() {
    let dir = temp_repo();
    let root = dir.path();
    let mut entries = startup_script(root, "?? b.txt\0", any_ok("0\t1\n"));
    entries.extend([
        ok(&["rev-parse", "HEAD"], "a1\n"),
        pushed("a1"),
        any_ok("?? b.txt\0"),
        ok(&["add", "--", "b.txt"], ""),
        ok(&["commit", "--only", "-m", "update: b.txt", "--", "b.txt"], ""),
        any_ok("A\0b.txt\0"),
        checked_message("b.txt"),
        pushed("a1"),
    ]);
    let git = FakeGit::new(entries);
    pending("a1").save(&git, root).unwrap();
    let shared = Arc::new(GitShared::new());
    let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
    assert!(text.contains("全部完成：2 / 2"), "{text}");
    git.assert_exhausted();
}

#[test]
fn pending_push_terminations_preserve_the_verified_commit() {
    let dir = temp_repo();
    let root = dir.path();
    for (answers, detail, state, stopped) in [
        (
            vec![push_reply("a1", any_fail(1, "", "connection closed during receipt"))],
            "未收到补推结果", "已停止", true,
        ),
        (
            vec![rejected_push(), any_ok(""), any_ok(""), any_fail(1, "", "conflict"), any_ok("z.txt\0")],
            "补推时自动合并出现冲突", "冲突", false,
        ),
        (
            vec![rejected_push(), any_ok(""), any_fail(1, "", "diff boom")],
            "补推停止：检查远端合并路径失败", "失败", false,
        ),
    ] {
        let mut entries = startup_script(root, "", any_ok("0\t1\n"));
        entries.push(ok(&["rev-parse", "HEAD"], "a1\n"));
        entries.extend(answers);
        let git = FakeGit::new(entries);
        pending("a1").save(&git, root).unwrap();
        let control = if stopped { git.stop_on_argument("push") } else { std::rc::Rc::new(Control::default()) };
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &control, &|_| {}, &shared);
        assert!(text.contains(detail), "{text}");
        assert_eq!(shared.state(), state);
        assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "a1");
        git.assert_exhausted();
    }
}

fn pending(head: &str) -> Pending {
    Pending {
        head: head.into(), remote: "origin".into(), branch: "main".into(),
        local_branch: "main".into(),
        address_digest: jchtools_file_core::rules::path_digest(crate::git_tools::testing::URL, 64),
        path: "a.txt".into(), conflict: None,
    }
}

fn startup_script(root: &Path, scan: &str, sync: Entry) -> Vec<Entry> {
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok(scan), sync]);
    entries
}

fn inspect_ok(root: &Path) -> Vec<Entry> {
    vec![
        any_ok(&format!("{}\n", root.display())),
        ok(&["symbolic-ref", "HEAD"], "refs/heads/main\n"),
        any_ok("origin/main\n"),
        any_ok("origin\n"),
        any_ok("refs/heads/main\n"),
    ]
}

fn preflight_ok() -> Vec<Entry> {
    vec![
        any_fail(1, "", ""),
        any_fail(1, "", ""),
        any_fail(1, "", ""),
        any_ok("false\n"),
        any_ok("https://upstream.example/repo.git\n"),
        any_ok("https://upstream.example/repo.git\n"),
        any_fail(1, "", ""),
    ]
}

fn clean_middle() -> Vec<Entry> {
    vec![any_ok(".git\n"), any_ok("")]
}

fn run_with(
    git: &FakeGit,
    root: &Path,
    control: &Control,
    log: &dyn Fn(&str),
    shared: &Arc<GitShared>,
) -> String {
    let status = |_: &str| {};
    run_task(git, root, control, shared, log, &status, Duration::ZERO)
}

fn temp_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    dir
}

#[test]
fn run_task_early_exits() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let logs = collect_logs();
    let log = logs_fn(&logs);

    let git = FakeGit::new(vec![any_fail(
        128,
        "",
        "fatal: not a git repository (or any of the parent directories): .git",
    )]);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(
        text.starts_with("无法开始：所选目录不是 Git 仓库，请重新选择项目目录"),
        "{text}"
    );
    assert_eq!(shared.state(), "失败");

    let mut entries = inspect_ok(root);
    entries.extend([any_ok("other\n"), any_fail(1, "", "")]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("branch.main.pushRemote"), "{text}");

    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    std::fs::create_dir(root.join(".git").join("rebase-merge")).unwrap();
    entries.push(any_ok(".git\n"));
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("未完成的 rebase"), "{text}");
    std::fs::remove_dir_all(root.join(".git").join("rebase-merge")).unwrap();

    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend([any_ok(".git\n"), any_ok("z.txt\0")]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(
        text.contains("未解决的合并冲突（1 个文件：z.txt）"),
        "{text}"
    );
    assert_eq!(shared.state(), "冲突");

    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend([any_ok(".git\n"), any_fail(1, "", "diff boom")]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("检查仓库状态失败"), "{text}");

    // 预检通过后取消：尚未处理任何文件。
    let cancelled = Control::default();
    cancelled.cancel();
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &cancelled, &log, &shared);
    assert!(git.calls().is_empty());
    assert_eq!(text, "任务已停止：尚未开始处理文件");
    assert_eq!(shared.state(), "已停止");

    // 扫描失败。
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.push(any_fail(1, "", "status boom"));
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.starts_with("扫描失败："), "{text}");
}

#[test]
fn task_leaves_an_externally_started_no_commit_merge_intact() {
    let dir = temp_repo();
    let root = dir.path();
    std::fs::write(root.join(".git").join("MERGE_HEAD"), "another-tip\n").unwrap();
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    let git = FakeGit::new(entries);
    let shared = Arc::new(GitShared::new());
    let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
    assert!(text.contains("无法确认") && text.contains("合并"), "{text}");
    assert_eq!(shared.state(), "失败");
    git.assert_exhausted();
}

#[test]
fn stopped_work_does_not_publish_an_unverified_tip_with_or_without_more_files() {
    for scan in ["", "?? b.txt\0"] {
        let dir = temp_repo();
        let root = dir.path();
        let mut entries = inspect_ok(root);
        entries.extend(preflight_ok());
        entries.extend(clean_middle());
        entries.extend([any_ok(scan), any_ok("0\t1\n"), any_ok("a1\n")]);
        let git = FakeGit::new(entries);
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
        assert!(text.contains("未能确认") && text.contains("不会自动推送"), "{text}");
        assert_eq!(shared.state(), "失败");
        git.assert_exhausted();
    }
}

#[test]
fn stop_during_clean_scan_does_not_query_divergence_or_report_success() {
    let dir = temp_repo();
    let root = dir.path();
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.push(any_ok(""));
    let git = FakeGit::new(entries);
    let control = git.stop_on_argument("status");
    let shared = Arc::new(GitShared::new());
    let text = run_with(&git, root, &control, &|_| {}, &shared);
    assert!(text.contains("任务已停止"), "{text}");
    assert_eq!(shared.state(), "已停止");
    git.assert_exhausted();
}

#[test]
fn run_task_resumes_resolved_merge_then_reports_clean() {
    let dir = temp_repo();
    let root = dir.path();
    std::fs::write(root.join(".git").join("MERGE_HEAD"), "p2\n").unwrap();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let logs = collect_logs();
    let log = logs_fn(&logs);

    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([
        any_ok("p1\np2\n"), any_ok(""),
        any_ok("p1\np2\n"), any_ok(""), any_ok(""), any_ok(""),
        ok(&["rev-parse", "HEAD"], "merged\n"), pushed("merged"),
        any_ok(""), any_ok("0\t0\n"),
    ]);
    let git = FakeGit::new(entries);
    std::fs::write(git.recovery_file(root).unwrap().with_file_name("MERGE_HEAD"), "p2\n").unwrap();
    let mut record = pending("p1");
    record.conflict = Some(crate::git_tools::recovery::Conflict {
        incoming: "p2".into(),
        generation: Some(merge_generation(&git, root).unwrap()),
        paths: vec!["conflict.txt".into()],
        staged: String::new(),
    });
    record.save(&git, root).unwrap();
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("全部完成：1 / 1"), "{text}");
    assert!(joined(&logs).contains("合并提交已 push 成功"), "{text}");
    git.assert_exhausted();
}

#[test]
fn run_task_processes_files_and_stops_honestly() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let logs = collect_logs();
    let log = logs_fn(&logs);

    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0"), any_ok("0\t0\n")]);
    entries.extend([
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert_eq!(text, "全部完成：1 / 1 个文件已逐个 commit 并 push 成功");
    assert_eq!(shared.done.load(std::sync::atomic::Ordering::Relaxed), 1);
    git.assert_exhausted();

    // 文件级 Fatal：如实报告已完成数。
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0"), any_ok("0\t0\n")]);
    entries.push(any_ok("MM a.txt\0"));
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(
        text.contains("任务停止：a.txt 处于部分暂存状态受保护"),
        "{text}"
    );
    assert!(text.contains("已完成 0 / 1"), "{text}");
    assert_eq!(shared.state(), "失败");

    // 文件级冲突：保留现场文案。
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0"), any_ok("0\t0\n")]);
    entries.extend([
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        rejected_push(),
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "c"),
        any_ok("z.txt\0"),
    ]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(
        text.contains("自动合并出现冲突（当前文件：a.txt，阶段：merge）"),
        "{text}"
    );
    assert_eq!(shared.state(), "冲突");
}

#[test]
fn run_task_does_not_publish_commit_with_an_extra_staged_path() {
    let dir = temp_repo();
    let root = dir.path();
    let shared = Arc::new(GitShared::new());
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([
        any_ok("A  a.txt\0M  staged.txt\0"),
        any_ok("0\t0\n"),
        any_ok("A  a.txt\0"),
        ok(&["add", "--", "a.txt"], ""),
        ok(
            &["commit", "--only", "-m", "update: a.txt", "--", "a.txt"],
            "[main abc123] update: a.txt\n",
        ),
        any_ok("A\0a.txt\0M\0staged.txt\0"),
        // 若错误地进入 push，允许它返回并模拟用户停止，以观察越界发布。
        any_ok(""),
    ]);
    let git = FakeGit::new(entries);
    let control = git.stop_on_argument("push");

    let text = run_with(&git, root, &control, &|_| {}, &shared);

    assert!(
        git.calls().iter().all(|args| args[0] != "push"),
        "提交混入其他暂存文件，禁止推送：{text}"
    );
    assert!(
        text.contains("提交验证失败") && text.contains("staged.txt"),
        "{text}"
    );
    assert!(text.contains("已完成 0 / 2"), "{text}");
    assert_eq!(shared.state(), "失败");
}

#[test]
fn run_task_reports_running_state_while_processing_files() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let observed = std::cell::Cell::new(String::new());
    let log = |line: &str| {
        if line.starts_with("git add -- a.txt") {
            observed.set(shared.state());
        }
    };
    let status = |_: &str| {};
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0"), any_ok("0\t0\n")]);
    entries.extend([
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let git = FakeGit::new(entries);
    let text = run_task(&git, root, &control, &shared, &log, &status, Duration::ZERO);
    assert!(text.contains("全部完成：1 / 1"), "{text}");
    assert_eq!(observed.take(), "运行中");
}

#[test]
fn run_task_cancelled_during_first_file_reports_partial_progress() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("开始处理") {
                control.cancel();
            }
        }
    };
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0"), any_ok("0\t0\n")]);
    entries.push(any_ok(""));
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("已完成 0 / 1"), "{text}");
    assert_eq!(shared.state(), "已停止");
}

#[test]
fn resume_resolved_merge_all_outcomes() {
    let dir = temp_repo();
    let root = dir.path();
    let info = pending("a1");

    // 预取消。
    let control = Control::default();
    control.cancel();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let text = resume_resolved_merge(&FakeGit::new(vec![]), root, info, &ctx).unwrap();
    assert!(text.contains("尚未完成合并提交"), "{text}");
    assert_eq!(shared.state(), "已停止");

    // 完成并推送成功 → None（继续扫描）。
    let control = Control::default();
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok("p1\np2\n"),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        ok(&["rev-parse", "HEAD"], "merged"),
        pushed("merged"),
    ]);
    assert!(resume_resolved_merge(&git, root, pending("a1"), &ctx).is_none());
    git.assert_exhausted();

    // 完成合并提交时取消。
    let control = Control::default();
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("检测到已解决的合并") {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![any_ok("p1\np2\n"), any_ok(""), any_ok("")]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(text.contains("已保留合并现场"), "{text}");
    assert_eq!(shared.state(), "已停止");

    let log = logs_fn(&logs);
    let control = Control::default();
    let ctx = make_ctx(&control, &shared, &log);

    // 完成时冲突。
    let git = FakeGit::new(vec![
        any_ok("p1\np2\n"),
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "boom"),
        any_ok(".git\n"),
        any_ok("z.txt\0"),
    ]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(
        text.contains("完成合并提交时发现未解决冲突（1 个文件：z.txt）"),
        "{text}"
    );
    assert_eq!(shared.state(), "冲突");

    // 完成时 Fatal。
    let git = FakeGit::new(vec![any_fail(128, "", "no merge")]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(text.contains("读取合并父提交失败"), "{text}");
    assert_eq!(shared.state(), "失败");

    // 推送再次冲突。
    let git = FakeGit::new(vec![
        any_ok("p1\np2\n"),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        ok(&["rev-parse", "HEAD"], "a1"),
        rejected_push(),
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "c"),
        any_ok("z.txt\0"),
    ]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(text.contains("合并提交的推送再次遇到冲突"), "{text}");

    // 推送 Fatal。
    let git = FakeGit::new(vec![
        any_ok("p1\np2\n"),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        ok(&["rev-parse", "HEAD"], "a1"),
        rejected_push(),
        any_ok(""),
        any_fail(1, "", "diff boom"),
    ]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(
        text.contains("合并提交推送失败：检查远端合并路径失败"),
        "{text}"
    );
}

#[test]
fn resume_push_cancelled_after_local_merge_commit() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("git commit --no-edit 输出") {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        any_ok("p1\np2\n"),
        any_ok(""),
        any_ok(""),
        any_ok("merged\n"),
    ]);
    let text = resume_resolved_merge(&git, root, pending("a1"), &ctx).unwrap();
    assert!(text.contains("合并提交已在本地完成，尚未启动推送"), "{text}");
    assert_eq!(shared.state(), "已停止");
}

#[test]
fn stopping_during_git_command_prevents_next_file_operation() {
    let root = Path::new("C:\\repo");
    let change = FileChange::Added("a.txt".into());
    let shared = GitShared::new();
    let log = |_: &str| {};
    for (stop_on, script) in [
        ("add", vec![any_ok(""), any_ok("")]),
        ("add", vec![any_ok(""), any_fail(1, "", "index lock")]),
        (
            "--only",
            vec![any_ok(""), any_ok(""), any_ok("[main a123] update: a.txt")],
        ),
        (
            "--only",
            vec![any_ok(""), any_ok(""), any_fail(1, "", "hook failed")],
        ),
        (
            "GIT_AUTHOR_IDENT",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_fail(1, "", "no identity"),
            ],
        ),
        (
            "GIT_COMMITTER_IDENT",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_ok("Author"),
                any_ok("Committer"),
            ],
        ),
    ] {
        let git = FakeGit::new(script);
        let control = git.stop_on_argument(stop_on);
        let ctx = make_ctx(&control, &shared, &log);
        let outcome = process_change_inner(&git, root, &change, "origin", "main", &ctx);
        assert!(
            matches!(&outcome, StepOutcome::Cancelled),
            "{stop_on}: {}",
            describe(&outcome)
        );
        git.assert_exhausted();
    }
}

#[test]
fn stopping_during_submodule_inspection_does_not_stage_the_gitlink() {
    let root = Path::new("C:\\repo");
    let shared = GitShared::new();
    let git = FakeGit::new(vec![
        any_ok(""),
        ok(
            &["ls-tree", "-z", "HEAD", "--", "sub"],
            "160000 commit abc123\tsub\0",
        ),
    ]);
    let control = git.stop_on_argument("ls-tree");
    let log = |_: &str| {};
    let ctx = make_ctx(&control, &shared, &log);
    let outcome = process_change_inner(
        &git,
        root,
        &FileChange::Modified("sub".into()),
        "origin",
        "main",
        &ctx,
    );
    assert!(
        matches!(&outcome, StepOutcome::Cancelled),
        "{}",
        describe(&outcome)
    );
    git.assert_exhausted();
}

#[test]
fn stopping_at_write_or_failure_message_does_not_write_again() {
    let root = Path::new("C:\\repo");
    let shared = GitShared::new();
    let change = FileChange::Added("a.txt".into());
    for (message, script) in [
        ("git add --", vec![any_ok("")]),
        (
            "git add 失败",
            vec![
                any_ok(""),
                any_fail(1, "", "index lock"),
                any_ok("?? a.txt\0"),
            ],
        ),
        (
            "git add 失败",
            vec![any_ok(""), any_err("cannot start Git")],
        ),
        (
            "git commit 失败",
            vec![
                any_ok(""),
                any_ok(""),
                any_fail(1, "", "hook failed"),
                any_ok("Author"),
                any_ok("Committer"),
                any_ok("A  a.txt\0"),
            ],
        ),
        (
            "git commit 失败",
            vec![any_ok(""), any_ok(""), any_err("cannot start Git")],
        ),
    ] {
        let control = Control::default();
        let log = |line: &str| {
            if line.starts_with(message) {
                control.cancel();
            }
        };
        let git = FakeGit::new(script);
        let ctx = make_ctx(&control, &shared, &log);
        let outcome = process_change_inner(&git, root, &change, "origin", "main", &ctx);
        assert!(
            matches!(&outcome, StepOutcome::Cancelled),
            "{message}: {}",
            describe(&outcome)
        );
        git.assert_exhausted();
    }
}

#[test]
fn stopping_during_rejected_push_does_not_count_the_file_or_stage_the_next() {
    let dir = temp_repo();
    let root = dir.path();
    let shared = Arc::new(GitShared::new());
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([
        any_ok("?? a.txt\0?? b.txt\0"),
        any_ok("0\t0\n"),
        any_ok("?? a.txt\0"),
        ok(&["add", "--", "a.txt"], ""),
        ok(
            &["commit", "--only", "-m", "update: a.txt", "--", "a.txt"],
            "[main abc123] update: a.txt\n",
        ),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        push_reply("a1", any_ok("!\trefs/heads/main:refs/heads/main\t[remote rejected] (hook declined)\n")),
    ]);
    let git = FakeGit::new(entries);
    let control = git.stop_on_argument("push");
    let logs = collect_logs();

    let text = run_with(&git, root, &control, &logs_fn(&logs), &shared);

    assert!(text.contains("已完成 0 / 2"), "{text}");
    assert_eq!(shared.done.load(Ordering::Relaxed), 0);
    assert_eq!(shared.state(), "已停止");
    assert!(joined(&logs).contains("git push 输出"));
    git.assert_exhausted();
}

#[test]
fn run_task_stops_between_files_after_first_success() {
    let dir = temp_repo();
    let root = dir.path();
    let control = Control::default();
    let shared = Arc::new(GitShared::new());
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("push 成功") {
                control.cancel();
            }
        }
    };
    let mut entries = inspect_ok(root);
    entries.extend(preflight_ok());
    entries.extend(clean_middle());
    entries.extend([any_ok("?? a.txt\0?? b.txt\0"), any_ok("0\t0\n")]);
    entries.extend([
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok("A\0a.txt\0"),
        checked_message("a.txt"),
        pushed("a1"),
    ]);
    let git = FakeGit::new(entries);
    let text = run_with(&git, root, &control, &log, &shared);
    assert!(text.contains("已完成 1 / 2"), "{text}");
    assert_eq!(shared.state(), "已停止");
    git.assert_exhausted();
}
