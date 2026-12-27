//! 命令层纯逻辑 UT：输出整理、失败提示分类、PATH 解析与 runner 默认实现。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::testing::{collect_logs, joined, logs_fn, output};

#[test]
fn command_stage_maps_every_subcommand() {
    for (args, want) in [
        (&["rev-parse"][..], "rev_parse"),
        (&["symbolic-ref"][..], "symbolic_ref"),
        (&["config"][..], "config"),
        (&["status"][..], "status"),
        (&["diff"][..], "diff"),
        (&["diff-tree"][..], "diff_tree"),
        (&["rev-list"][..], "rev_list"),
        (&["remote"][..], "remote"),
        (&["add"][..], "add"),
        (&["commit"][..], "commit"),
        (&["push"][..], "push"),
        (&["fetch"][..], "fetch"),
        (&["merge"][..], "merge"),
        (&["var"][..], "other"),
        (&[][..], "other"),
    ] {
        assert_eq!(command_stage(args), want, "{args:?}");
    }
}

#[test]
fn failure_hint_classifies_markers_case_insensitively() {
    let cases: &[(&[u8], &str)] = &[
        (b"fatal: Authentication failed for 'x'", "authentication"),
        (b"Permission denied (publickey).", "authentication"),
        (b"could not resolve host: example.invalid", "dns"),
        (b"Could not resolve hostname example", "dns"),
        (b"certificate problem: expired", "peer_identity"),
        (b"Host key verification failed.", "peer_identity"),
        (
            b"! [rejected] main -> main (non-fast-forward)",
            "remote_ref_moved",
        ),
        (b"hint: fetch first", "remote_ref_moved"),
        (b"remote rejected", "remote_rejected"),
        (
            b"Unable to create '.git/index.lock': File exists.",
            "index_lock",
        ),
        (
            b"fatal: not a git repository (or any of the parent directories)",
            "not_a_repository",
        ),
        (
            b"unable to access 'https://x/': Connection timed out",
            "transport",
        ),
        (b"connection timed out", "transport"),
        (b"something else entirely", "unclassified"),
        (b"", "unclassified"),
    ];
    for (input, want) in cases {
        assert_eq!(git_failure_hint(input), *want, "{input:?}");
    }
    // 优先级：认证标记先于其余标记命中。
    assert_eq!(
        git_failure_hint(b"authentication failed; could not resolve host"),
        "authentication"
    );
}

#[test]
fn output_text_is_lossy() {
    assert_eq!(output_text(b"hello"), "hello");
    assert_eq!(output_text(&[0xff, b'a']), "\u{fffd}a");
    assert_eq!(output_text(b""), "");
}

#[test]
fn summarize_prefers_stderr_and_caps_at_eight_lines() {
    assert_eq!(summarize("  err1 \n\nerr2\n", "out"), "err1 | err2");
    assert_eq!(summarize("", " out1 \nout2 "), "out1 | out2");
    assert_eq!(summarize("  \n ", ""), "");
    let many = (1..=12)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        summarize(&many, ""),
        "line1 | line2 | line3 | line4 | line5 | line6 | line7 | line8"
    );
}

#[test]
fn bounded_text_keeps_short_and_cuts_long_by_chars() {
    assert_eq!(bounded_text("abc"), "abc");
    let exact = "x".repeat(2000);
    assert_eq!(bounded_text(&exact), exact);
    let long = format!("{}tail", "y".repeat(2005));
    let cut = bounded_text(&long);
    assert_eq!(
        cut.chars().count(),
        2000 + "\n…（输出过长，已截断）".chars().count()
    );
    assert!(cut.ends_with("…（输出过长，已截断）"));
    // 多字节字符按字符计数而非字节。
    let wide = "界".repeat(2001);
    assert_eq!(
        bounded_text(&wide)
            .chars()
            .take(2000)
            .filter(|c| *c == '界')
            .count(),
        2000
    );
}

#[test]
fn output_log_entry_omits_empty_streams() {
    assert_eq!(output_log_entry("", ""), None);
    assert_eq!(output_log_entry("  \n", "\t"), None);
    assert_eq!(
        output_log_entry("out", ""),
        Some("stdout：\nout".to_owned())
    );
    assert_eq!(
        output_log_entry("", "err"),
        Some("stderr：\nerr".to_owned())
    );
    assert_eq!(
        output_log_entry("out", "err"),
        Some("stdout：\nout\nstderr：\nerr".to_owned())
    );
}

#[test]
fn log_command_output_labels_entry_and_skips_empty() {
    let logs = collect_logs();
    let log = logs_fn(&logs);
    log_command_output(&log, "git add", &output(true, Some(0), "", ""));
    assert!(logs.borrow().is_empty());
    log_command_output(&log, "git add", &output(true, Some(0), "added", ""));
    assert_eq!(joined(&logs), "git add 输出：\nstdout：\nadded");
}

#[test]
fn truncation_note_names_truncated_streams() {
    let base = output(true, Some(0), "x", "");
    assert_eq!(base.truncation_note(), None);
    let mut both = base.clone();
    both.stdout_truncated = true;
    both.stderr_truncated = true;
    assert!(both.truncation_note().unwrap().contains("stdout 与 stderr"));
    let mut one = base.clone();
    one.stdout_truncated = true;
    assert!(one.truncation_note().unwrap().contains("子进程stdout"));
    let mut other = base;
    other.stderr_truncated = true;
    assert!(other.truncation_note().unwrap().contains("子进程stderr"));
}

#[test]
fn resolve_git_skips_relative_and_missing_directories() {
    let dir = tempfile::tempdir().unwrap();
    let with_git = dir.path().join("with-git");
    std::fs::create_dir(&with_git).unwrap();
    std::fs::write(with_git.join("git.exe"), b"").unwrap();
    let without = dir.path().join("without");
    std::fs::create_dir(&without).unwrap();
    // 相对条目即使同名文件存在也不被选中（防仓库内劫持）。
    assert_eq!(
        resolve_git([PathBuf::from("relative"), with_git.clone()]),
        Some(with_git.join("git.exe"))
    );
    assert_eq!(resolve_git([without]), None);
    assert_eq!(resolve_git(Vec::<PathBuf>::new()), None);
}

#[test]
fn find_git_uses_first_absolute_path_entry_and_reports_missing() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first choice");
    let second = dir.path().join("second");
    for candidate in [&first, &second] {
        std::fs::create_dir(candidate).unwrap();
        std::fs::write(candidate.join("git.exe"), b"").unwrap();
    }
    let path = std::env::join_paths([Path::new("relative"), &first, &second]).unwrap();
    assert_eq!(
        find_git_with_path(|| Some(path)).unwrap(),
        first.join("git.exe")
    );
    for path in [None, Some("relative".into())] {
        let error = find_git_with_path(|| path).unwrap_err();
        assert!(format!("{error:#}").contains("找不到 git.exe"), "{error:#}");
    }
}

/// 脚本化 runner 的默认 `run_ok`：成功返回文本、失败带退出码与摘要、
/// 截断拒绝解析、执行错误带子命令上下文。
#[test]
fn runner_run_ok_contract() {
    use crate::git_tools::testing::{
        any_err, any_fail, any_ok, any_out, truncated_stdout, FakeGit,
    };

    let git = FakeGit::new(vec![any_ok("hello\n")]);
    assert_eq!(git.run_ok(Path::new("."), &["status"]).unwrap(), "hello\n");

    let git = FakeGit::new(vec![any_fail(3, "out", "boom")]);
    let error = git.run_ok(Path::new("."), &["status"]).unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("git status 失败（退出码 3）"), "{text}");
    assert!(text.contains("boom"), "{text}");

    let git = FakeGit::new(vec![any_out(GitOutput {
        code: None,
        ..output(false, None, "", "no-code")
    })]);
    let error = git.run_ok(Path::new("."), &[]).unwrap_err();
    assert!(format!("{error:#}").contains("退出码 -1"), "{error:#}");

    let git = FakeGit::new(vec![any_out(truncated_stdout("partial"))]);
    let error = git.run_ok(Path::new("."), &["status"]).unwrap_err();
    assert!(format!("{error:#}").contains("输出不完整"), "{error:#}");

    let git = FakeGit::new(vec![any_err("spawn failed")]);
    let error = git.run_ok(Path::new("."), &["status"]).unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("执行 git status 失败"), "{text}");
    assert!(text.contains("spawn failed"), "{text}");
}

/// 默认 `run_network`：启动前取消直接失败；成功/失败/执行错误三路透传
/// 脚本输出并把取消状态反映到诊断分类（仅断言可观察结果）。
#[test]
fn runner_run_network_contract() {
    use crate::git_tools::testing::{any_err, any_fail, any_ok, FakeGit};

    let control = Control::default();
    control.cancel();
    let git = FakeGit::new(vec![]);
    assert!(git
        .run_network(Path::new("."), "origin", &["push"], &control, &|_| {})
        .is_err());
    assert!(git.calls().is_empty());

    let control = Control::default();
    let git = FakeGit::new(vec![any_ok("pushed")]);
    let out = git
        .run_network(Path::new("."), "origin", &["push"], &control, &|_| {})
        .unwrap();
    assert!(out.success);
    assert_eq!(git.calls(), vec![vec!["push".to_owned()]]);

    let git = FakeGit::new(vec![any_fail(1, "", "nope")]);
    let out = git
        .run_network(Path::new("."), "origin", &["fetch"], &control, &|_| {})
        .unwrap();
    assert!(!out.success);

    let git = FakeGit::new(vec![any_err("down")]);
    assert!(git
        .run_network(Path::new("."), "origin", &["fetch"], &control, &|_| {})
        .is_err());
}

#[test]
fn output_reporting_is_immediate_and_preserves_split_utf8() {
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let mut reporter = OutputReporter::new("git commit", &log);
    reporter.receive(true, b"hook started\n");
    assert!(joined(&logs).contains("stderr：\nhook started"));
    let bytes = "暂".as_bytes();
    reporter.receive(false, &bytes[..2]);
    reporter.receive(false, &bytes[2..]);
    assert!(joined(&logs).contains("stdout：\n暂"));
    assert!(!joined(&logs).contains('\u{fffd}'));
    reporter.receive(false, &vec![b'x'; 10_000]);
    reporter.receive(false, b"ignored tail");
    let text = joined(&logs);
    assert!(text.contains("已截断") && !text.contains("ignored tail"));
    assert!(text.len() < 2400);
}

#[test]
fn config_getters_normalize_values() {
    use crate::git_tools::testing::{any_fail, any_ok, FakeGit};

    let git = FakeGit::new(vec![
        any_ok("  value \n"),
        any_ok("  \n"),
        any_fail(1, "", ""),
    ]);
    assert_eq!(
        config_get_opt(&git, Path::new("."), "k"),
        Some("value".to_owned())
    );
    assert_eq!(config_get_opt(&git, Path::new("."), "k"), None);
    assert_eq!(config_get_opt(&git, Path::new("."), "k"), None);

    let git = FakeGit::new(vec![
        any_ok("true\n"),
        any_ok("false\n"),
        any_ok("yes\n"),
        any_fail(1, "", ""),
    ]);
    assert_eq!(config_get_bool(&git, Path::new("."), "k"), Some(true));
    assert_eq!(config_get_bool(&git, Path::new("."), "k"), Some(false));
    assert_eq!(config_get_bool(&git, Path::new("."), "k"), None);
    assert_eq!(config_get_bool(&git, Path::new("."), "k"), None);
}
