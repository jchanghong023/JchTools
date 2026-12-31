//! push 分类与退避重试 UT（迁移旧集成测试中 push/merge 阶段记忆断言）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::shared::GitShared;
use crate::git_tools::testing::{
    any_err, any_fail, any_ok, collect_logs, joined, logs_fn, ok, push_probe, push_reply, pushed,
    rejected_push, FakeGit,
};
use std::{path::Path, time::Duration};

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

fn retry(git: &FakeGit, root: &Path, ctx: &Ctx<'_>, attempt: &mut u64) -> StepOutcome {
    let mut pending = Pending {
        head: "a1".into(),
        local_branch: ctx.branch.into(),
        address_digest: jchtools_file_core::rules::path_digest(ctx.push_url, 64),
        remote: "origin".into(),
        branch: "main".into(),
        path: "a.txt".into(),
        conflict: None,
    };
    pending.save(git, root).unwrap();
    push_with_retry(git, root, &mut pending, ctx, attempt)
}

fn retryable_text(outcome: &PushOutcome) -> Option<&str> {
    match outcome {
        PushOutcome::Retryable(reason, _) => Some(reason),
        _ => None,
    }
}

#[test]
fn try_push_classifies_every_outcome_shape() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let logs = collect_logs();
    let log = logs_fn(&logs);

    let git = FakeGit::new(vec![any_ok(
        " \trefs/heads/main:refs/heads/main\ta1..b2\nDone\n",
    )]);
    assert!(matches!(
        try_push(&git, root, "origin", "main", &log, &control),
        PushOutcome::Ok
    ));
    assert!(joined(&logs).contains("git push --porcelain --no-recurse-submodules"));
    assert!(joined(&logs).contains("git push 输出："));

    // 退出码成功但 porcelain 带拒绝行 → 不算成功，按文本分类。
    let git = FakeGit::new(vec![any_ok("! [rejected] generic\n")]);
    let outcome = try_push(&git, root, "origin", "main", &log, &control);
    assert!(retryable_text(&outcome).is_some());

    for marker in ["fetch first", "non-fast-forward", "stale info"] {
        let git = FakeGit::new(vec![any_fail(
            1, &format!("!\trefs/heads/main:refs/heads/main\t[rejected] ({marker})\n"), "",
        )]);
        match try_push(&git, root, "origin", "main", &log, &control) {
            PushOutcome::NeedMerge => {}
            _ => panic!("{marker} 应分类为 NeedMerge"),
        }
    }

    for row in [
        "!\trefs/heads/main:refs/heads/main\t[remote rejected] (non-fast-forward)",
        "!\trefs/heads/topic:refs/heads/topic\t[rejected] (non-fast-forward)",
    ] {
        let git = FakeGit::new(vec![any_fail(1, row, "remote: fetch first")]);
        let outcome = try_push(&git, root, "origin", "main", &log, &control);
        assert!(retryable_text(&outcome).is_some());
    }

    let git = FakeGit::new(vec![any_fail(1, "", "oken boom")]);
    match try_push(&git, root, "origin", "main", &log, &control) {
        PushOutcome::Retryable(reason, _) => assert_eq!(reason, "oken boom"),
        _ => panic!("应为 Retryable"),
    }

    let git = FakeGit::new(vec![any_err("spawn gone")]);
    match try_push(&git, root, "origin", "main", &log, &control) {
        PushOutcome::Retryable(reason, _) => assert!(reason.contains("spawn gone")),
        _ => panic!("应为 Retryable"),
    }

    // 空输出不产生日志条目（仍先记命令行）。
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let git = FakeGit::new(vec![any_ok("")]);
    assert!(matches!(
        try_push(&git, root, "origin", "main", &log, &control),
        PushOutcome::Unverified
    ));
    assert_eq!(logs.borrow().len(), 1);
    let git = FakeGit::new(vec![any_ok(
        "=\trefs/heads/main:refs/heads/topic\t[up to date]\n",
    )]);
    assert!(matches!(
        try_push(&git, root, "origin", "main", &log, &control),
        PushOutcome::Unverified
    ));
}

#[test]
fn push_with_retry_honours_cancellation_and_stage_memory() {
    let root = Path::new("C:\\repo");

    // 启动前取消：零调用。
    let control = Control::default();
    control.cancel();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![]);
    let mut attempt = 0;
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::Cancelled
    ));
    assert!(git.calls().is_empty());

    // 直接成功不增加 attempt。
    let control = Control::default();
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![pushed("a1")]);
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));
    assert_eq!(attempt, 0);

    // 可重试失败退避后只重试 push 本身。
    let git = FakeGit::new(vec![
        push_reply("a1", any_fail(1, "", "push boom")),
        pushed("a1"),
    ]);
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));
    assert_eq!(attempt, 1);
    assert_eq!(
        git.calls().iter().filter(|call| call[0] == "push").count(),
        2
    );
    assert!(Pending::load(&git, root).unwrap().is_none());
    git.assert_exhausted();

    // 退避日志处取消 → Cancelled。
    let control = Control::default();
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("push 失败") {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![push_reply("a1", any_fail(1, "", "push boom"))]);
    let mut attempt = 0;
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::PushUnconfirmed
    ));
}

#[test]
fn retry_does_not_replace_another_pending_record_or_accept_another_destination() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let shared = GitShared::new();
    let git = FakeGit::new(vec![push_reply("a1", any_fail(1, "", "offline"))]);
    let log = |line: &str| {
        if line.starts_with("第 1 次失败") {
            Pending {
                head: "b2".into(),
                local_branch: "main".into(),
                address_digest: jchtools_file_core::rules::path_digest(crate::git_tools::testing::URL, 64),
                remote: "origin".into(),
                branch: "main".into(),
                path: "b.txt".into(),
                conflict: None,
            }
            .save(&git, root)
            .unwrap();
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    assert!(
        matches!(retry(&git, root, &ctx, &mut 0), StepOutcome::Fatal(text) if text.contains("待推送记录已变化"))
    );
    assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "b2");
    git.assert_exhausted();

    let git = FakeGit::new(vec![push_reply(
        "a1",
        any_ok("=\trefs/heads/main:refs/heads/other\t[up to date]\n"),
    )]);
    assert!(
        matches!(retry(&git, root, &ctx, &mut 0), StepOutcome::Fatal(text) if text.contains("origin/main"))
    );
    assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "a1");
    git.assert_exhausted();
}

#[test]
fn need_merge_paths_cover_fetch_retry_merge_and_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = make_ctx(&control, &shared, &log);
    let mut attempt = 0;

    // fetch 失败退避后重跑 fetch（fetched 阶段记忆），最终 push 成功。
    let git = FakeGit::new(vec![
        rejected_push(),
        any_fail(1, "", "net down"),
    ].into_iter().chain(push_probe("a1")).chain([
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        ok(&["rev-parse", "HEAD"], "merged"),
        pushed("merged"),
    ]).collect());
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));

    // merge 成功后回 push。
    let git = FakeGit::new(vec![
        rejected_push(),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        any_ok(""),
        ok(&["rev-parse", "HEAD"], "merged"),
        pushed("merged"),
    ]);
    assert!(matches!(
        retry(&git, root, &ctx, &mut attempt),
        StepOutcome::Done
    ));

    // merge 冲突透传文件清单。
    let git = FakeGit::new(vec![
        rejected_push(),
        any_ok(""),
        any_ok(""),
        any_fail(1, "", "conflict"),
        any_ok("z.txt\0"),
    ]);
    match retry(&git, root, &ctx, &mut attempt) {
        StepOutcome::Conflict(files) => assert_eq!(files, vec!["z.txt"]),
        _ => panic!("应为 Conflict"),
    }

    // merge 被隐藏脏路径阻挡 → Fatal 点名阶段。
    std::fs::write(root.join("z.txt"), b"dirty").unwrap();
    let git = FakeGit::new(vec![
        rejected_push(),
        any_ok(""),
        any_ok("z.txt\0"),
        any_ok("z.txt\0"),
        any_ok("h 100644 deadbeef 0\tz.txt\0"),
        any_ok("otherhash\n"),
    ]);
    match retry(&git, root, &ctx, &mut attempt) {
        StepOutcome::Fatal(message) => {
            assert!(message.contains("合并被本地未提交变更阻挡"), "{message}");
            assert!(message.contains("阶段：merge"), "{message}");
        }
        _ => panic!("应为 Fatal"),
    }

    // merge 检查失败 → Fatal 原样透传。
    let git = FakeGit::new(vec![
        rejected_push(),
        any_ok(""),
        any_fail(1, "", "diff boom"),
    ]);
    match retry(&git, root, &ctx, &mut attempt) {
        StepOutcome::Fatal(message) => {
            assert!(message.contains("检查远端合并路径失败"), "{message}")
        }
        _ => panic!("应为 Fatal"),
    }
}

#[test]
fn need_merge_cancelled_at_merge_boundary() {
    let dir = tempfile::tempdir().unwrap();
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
    let git = FakeGit::new(vec![rejected_push(), any_ok(""), any_ok("")]);
    let mut attempt = 0;
    assert!(matches!(
        retry(&git, dir.path(), &ctx, &mut attempt),
        StepOutcome::Cancelled
    ));
}

#[test]
fn non_fast_forward_without_progress_waits_before_reissuing_push() {
    let dir = tempfile::tempdir().unwrap();
    let control = Control::default();
    let shared = GitShared::new();
    let log = |line: &str| {
        if line.starts_with("第 1 次失败") {
            control.cancel();
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        rejected_push(),
        any_ok(""),
        any_ok(""),
        ok(&["merge-base", "--is-ancestor", "FETCH_HEAD", "HEAD"], ""),
    ]);
    assert!(matches!(
        retry(&git, dir.path(), &ctx, &mut 0),
        StepOutcome::Cancelled
    ));
    git.assert_exhausted();
}

#[test]
fn merge_retryable_wait_cancelled_stops_push_loop() {
    let dir = tempfile::tempdir().unwrap();
    let control = Control::default();
    let shared = GitShared::new();
    let log = {
        let control = &control;
        move |line: &str| {
            if line.starts_with("fetch/merge 失败") {
                control.cancel();
            }
        }
    };
    let ctx = make_ctx(&control, &shared, &log);
    let git = FakeGit::new(vec![
        rejected_push(),
        any_fail(1, "", "net down"),
    ]);
    let mut attempt = 0;
    assert!(matches!(
        retry(&git, dir.path(), &ctx, &mut attempt),
        StepOutcome::Cancelled
    ));
    assert_eq!(attempt, 0, "退避未启动则 attempt 不递增");
}
