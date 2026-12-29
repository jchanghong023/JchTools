//! 预检与单文件提交验证 UT：配置脚本回放覆盖 push 目标的拒绝/放行矩阵
//! （迁移旧 push_config 集成测试的可离线决策），并覆盖暂存保护判定。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::status::RepoInfo;
use crate::git_tools::testing::{
    any_err, any_fail, any_ok, any_out, err, ok, truncated_stdout, Entry, FakeGit,
};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

fn info(branch: &str, upstream_branch: &str, remote: &str) -> RepoInfo {
    RepoInfo {
        root: PathBuf::from("C:\\repo"),
        branch: branch.to_owned(),
        upstream: format!("{remote}/{upstream_branch}"),
        upstream_remote: remote.to_owned(),
        upstream_branch: upstream_branch.to_owned(),
    }
}

fn opt(value: Option<&str>) -> Entry {
    match value {
        Some(v) => any_ok(&format!("{v}\n")),
        None => any_fail(1, "", ""),
    }
}

fn boolean(value: Option<bool>) -> Entry {
    match value {
        Some(true) => any_ok("true\n"),
        Some(false) => any_ok("false\n"),
        None => any_fail(1, "", ""),
    }
}

/// steps 1-5 的放行前缀：无 pushRemote/pushDefault、无 refspec、mirror=false、
/// fetch 与 push 展开 URL 一致。
fn happy_prefix() -> Vec<Entry> {
    vec![
        opt(None),
        opt(None),
        opt(None),
        boolean(Some(false)),
        any_ok("https://upstream.example/repo.git\n"),
        any_ok("https://upstream.example/repo.git\n"),
    ]
}

fn run_preflight(entries: Vec<Entry>, repo_info: &RepoInfo) -> (Result<()>, FakeGit) {
    let git = FakeGit::new(entries);
    let result = push_target_preflight(
        &git,
        Path::new("C:\\repo"),
        &repo_info.branch,
        &repo_info.upstream_remote,
        &repo_info.upstream_branch,
    )
    .map(|_| ());
    (result, git)
}

#[test]
fn preflight_happy_paths() {
    let mut entries = happy_prefix();
    entries.push(opt(None));
    let (result, git) = run_preflight(entries, &info("main", "main", "origin"));
    result.unwrap();
    git.assert_exhausted();

    // branch.pushRemote 与 upstream 一致时放行（effective 取该值）。
    let mut entries = vec![opt(Some("origin")), opt(None)];
    entries.extend(happy_prefix().into_iter().skip(2));
    entries.push(opt(Some("upstream")));
    let (result, git) = run_preflight(entries, &info("topic", "main", "origin"));
    result.unwrap();
    git.assert_exhausted();
}

#[test]
fn preflight_local_upstream_skips_url_checks() {
    let entries = vec![
        opt(None),
        opt(None),
        opt(None),
        boolean(None),
        opt(Some("upstream")),
    ];
    let (result, git) = run_preflight(entries, &info("main", "main", "."));
    result.unwrap();
    git.assert_exhausted();
    assert!(git
        .calls()
        .iter()
        .all(|args| !args.iter().any(|a| a == "get-url")));
}

#[test]
fn preflight_rejects_redirected_push_targets() {
    let repo = info("main", "main", "origin");

    let (result, _git) = run_preflight(vec![opt(Some("other")), opt(None)], &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("branch.main.pushRemote"),
        "pushRemote 分叉"
    );

    let (result, _git) = run_preflight(vec![opt(None), opt(Some("other"))], &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("remote.pushDefault"),
        "pushDefault 分叉"
    );

    let (result, _git) = run_preflight(
        vec![
            opt(None),
            opt(None),
            opt(Some("+refs/heads/*:refs/heads/*")),
        ],
        &repo,
    );
    assert!(
        format!("{:#}", result.unwrap_err()).contains("remote.origin.push"),
        "自定义 refspec"
    );

    let (result, _git) = run_preflight(
        vec![opt(None), opt(None), opt(None), boolean(Some(true))],
        &repo,
    );
    assert!(
        format!("{:#}", result.unwrap_err()).contains("mirror=true"),
        "mirror"
    );

    let mut entries = happy_prefix();
    entries.truncate(5);
    entries.push(any_ok("https://other.example/repo.git\n"));
    let (result, _git) = run_preflight(entries, &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("实际目标不同于"),
        "push URL 分叉"
    );

    let mut entries = happy_prefix();
    entries.truncate(5);
    entries.push(any_ok(""));
    let (result, _git) = run_preflight(entries, &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("实际目标不同于"),
        "push URL 为空"
    );

    let mut entries = happy_prefix();
    entries.truncate(4);
    entries.push(any_fail(2, "", "no such remote"));
    let (result, _git) = run_preflight(entries, &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("fetch URL 失败"),
        "读 fetch URL 失败"
    );

    let mut entries = happy_prefix();
    entries.truncate(5);
    entries.push(any_fail(2, "", "no such remote"));
    let (result, _git) = run_preflight(entries, &repo);
    assert!(
        format!("{:#}", result.unwrap_err()).contains("push URL 失败"),
        "读 push URL 失败"
    );
}

#[test]
fn preflight_refuses_implicit_tag_publication() {
    let repo = info("main", "main", "origin");
    for value in [Some(true), Some(false), None] {
        let mut entries = happy_prefix();
        let query = ["config", "--bool", "--get", "push.followTags"];
        let reply = match value {
            Some(true) => ok(&query, "true\n"),
            Some(false) => ok(&query, "false\n"),
            None => crate::git_tools::testing::fail(&query, 1, ""),
        };
        entries.extend([opt(None), reply]);
        let (result, git) = run_preflight(entries, &repo);
        if value == Some(true) {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("push.followTags") && error.contains("标签"), "{error}");
        } else {
            result.unwrap();
        }
        git.assert_exhausted();
    }
}

#[test]
fn preflight_rejects_unsafe_push_default_values() {
    let cases: &[(&str, &str, &str)] = &[
        // (push.default, 本地分支, upstream 分支)
        ("matching", "main", "main"),
        ("nothing", "main", "main"),
        ("simple", "topic", "main"),
        ("current", "topic", "main"),
        ("bogus-mode", "main", "main"),
    ];
    for (value, branch, upstream_branch) in cases {
        let mut entries = happy_prefix();
        entries.push(opt(Some(value)));
        let (result, _git) = run_preflight(entries, &info(branch, upstream_branch, "origin"));
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains(&format!("push.default={value}")),
            "{value}: {error}"
        );
    }
    // 未设置时默认按 simple 处理：同名放行（happy_paths 已覆盖），异名拒绝。
    let mut entries = happy_prefix();
    entries.push(opt(None));
    let (result, _git) = run_preflight(entries, &info("topic", "main", "origin"));
    assert!(
        format!("{:#}", result.unwrap_err()).contains("push.default=simple"),
        "默认 simple 异名"
    );

    // current 同名、tracking、upstream 异名均放行。
    for value in ["current", "tracking", "upstream"] {
        let mut entries = happy_prefix();
        entries.push(opt(Some(value)));
        let (result, _git) = run_preflight(entries, &info("main", "main", "origin"));
        result.unwrap_or_else(|e| panic!("{value} 应放行：{e:#}"));
    }
}

#[test]
fn verify_commit_paths_compares_sorted_scopes() {
    let seen_args = RefCell::new(Vec::<Vec<String>>::new());
    let check = |text: &str| {
        verify_commit_paths(&["b.txt".into(), "a.txt".into()], |args: &[&str]| {
            seen_args
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            Ok(text.to_owned())
        })
    };
    assert!(check("M\0a.txt\0M\0b.txt\0").unwrap());
    let error = check("M\0a.txt\0M\0c.txt\0").unwrap_err();
    assert!(
        format!("{error:#}").contains("实际包含 2 个路径"),
        "{error:#}"
    );
    assert_eq!(
        seen_args.borrow()[0],
        vec![
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "-r",
            "--root",
            "-z",
            "HEAD"
        ]
    );

    // rename 记录贡献新旧两条路径。
    assert!(
        verify_commit_paths(&["old.txt".into(), "new.txt".into()], |_| {
            Ok("R100\0old.txt\0new.txt\0".to_owned())
        })
        .unwrap()
    );
    assert!(
        verify_commit_paths(&["src.txt".into(), "dst.txt".into()], |_| {
            Ok("C\0src.txt\0dst.txt\0".to_owned())
        })
        .unwrap()
    );
    assert!(verify_commit_paths(&[], |_| Ok(String::new())).unwrap());
    let error = verify_commit_paths(&["a".into()], |_| Err(anyhow::anyhow!("boom"))).unwrap_err();
    assert!(format!("{error:#}").contains("boom"));
}

#[test]
fn verify_single_path_commit_uses_runner() {
    let git = FakeGit::new(vec![ok(
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "-r",
            "--root",
            "-z",
            "HEAD",
        ],
        "A\0a.txt\0",
    )]);
    assert!(verify_single_path_commit(&git, Path::new("C:\\repo"), &["a.txt".into()]).unwrap());
}

#[test]
fn conflict_resolution_cannot_stage_local_only_edits_or_rewrite_an_auto_merge() {
    const UNMERGED: &str = ":100644 000000 old 000000 U\0conflict.txt\0";
    const REMOTE: &str = ":100644 100644 old new M\0auto-merged.txt\0";
    let attempted = format!("{REMOTE}:100644 100644 old edit M\0local-only.txt\0");
    let original = format!("{REMOTE}{UNMERGED}");
    let conflict = ["conflict.txt".into()];
    assert!(!super::super::recovery::staging_matches(&original, &attempted, &conflict).unwrap());
    assert!(!super::super::recovery::staging_matches(
        &original, ":100644 100644 old rewritten M\0auto-merged.txt\0", &conflict,
    ).unwrap());
    assert!(super::super::recovery::staging_matches(
        &original, &format!("{REMOTE}:100644 100644 old resolved M\0conflict.txt\0"), &conflict,
    ).unwrap());
}

#[test]
fn identity_check_covers_both_slots_and_cancellation() {
    let root = Path::new("C:\\repo");
    let control = Control::default();
    let git = FakeGit::new(vec![any_ok("A <a@x>\n"), any_ok("A <a@x>\n")]);
    check_commit_identity(&git, root, &control).unwrap();
    git.assert_exhausted();

    let git = FakeGit::new(vec![any_fail(1, "", "no identity")]);
    let error = check_commit_identity(&git, root, &control).unwrap_err();
    assert!(format!("{error:#}").contains("无法提交"), "{error:#}");
    assert!(format!("{error:#}").contains("no identity"), "{error:#}");

    let git = FakeGit::new(vec![any_ok("ok\n"), any_fail(1, "", "second missing")]);
    assert!(format!(
        "{:#}",
        check_commit_identity(&git, root, &control).unwrap_err()
    )
    .contains("second missing"));

    let cancelled = Control::default();
    cancelled.cancel();
    let git = FakeGit::new(vec![]);
    assert!(check_commit_identity(&git, root, &cancelled).is_err());
    assert!(git.calls().is_empty());
}

#[test]
fn deletion_fully_staged_matches_porcelain_shape() {
    let root = Path::new("C:\\repo");
    let paths = vec!["a.txt".to_owned(), "b.txt".to_owned()];
    assert!(!deletion_fully_staged(&FakeGit::new(vec![]), root, &[]));

    let git = FakeGit::new(vec![any_err("run failed")]);
    assert!(!deletion_fully_staged(&git, root, &paths));
    let git = FakeGit::new(vec![any_fail(1, "", "boom")]);
    assert!(!deletion_fully_staged(&git, root, &paths));
    let git = FakeGit::new(vec![any_out(truncated_stdout("D  a.txt\0D  b.txt\0"))]);
    assert!(!deletion_fully_staged(&git, root, &paths));

    let git = FakeGit::new(vec![any_ok("D  a.txt\0D  b.txt\0")]);
    assert!(deletion_fully_staged(&git, root, &paths));
    let git = FakeGit::new(vec![any_ok("D  a.txt\0")]);
    assert!(
        !deletion_fully_staged(&git, root, &paths),
        "条数不足不算完全暂存"
    );
    let git = FakeGit::new(vec![any_ok(" M a.txt\0D  b.txt\0")]);
    assert!(!deletion_fully_staged(&git, root, &paths));
    let git = FakeGit::new(vec![any_ok("D\0")]);
    assert!(
        !deletion_fully_staged(&git, root, &paths),
        "短记录不算删除暂存"
    );
    let git = FakeGit::new(vec![any_ok("")]);
    assert!(!deletion_fully_staged(&git, root, &paths));
}

#[test]
fn partial_stage_divergence_detects_split_staging() {
    let root = Path::new("C:\\repo");
    let paths = vec!["f.txt".to_owned()];
    assert!(!partial_stage_divergence(&FakeGit::new(vec![]), root, &[]).unwrap());

    let git = FakeGit::new(vec![any_err("spawn died")]);
    assert!(format!(
        "{:#}",
        partial_stage_divergence(&git, root, &paths).unwrap_err()
    )
    .contains("执行 git status 失败"));
    let git = FakeGit::new(vec![any_fail(1, "", "status boom")]);
    assert!(format!(
        "{:#}",
        partial_stage_divergence(&git, root, &paths).unwrap_err()
    )
    .contains("status boom"));

    for (text, want) in [
        ("MM f.txt\0", true),
        ("AM f.txt\0", true),
        ("MD f.txt\0", true),
        ("D  f.txt\0?? f.txt\0", true),
        ("?? f.txt\0", false),
        (" M f.txt\0", false),
        ("A  f.txt\0", false),
        ("D  f.txt\0", false),
        ("", false),
    ] {
        let git = FakeGit::new(vec![any_ok(text)]);
        assert_eq!(
            partial_stage_divergence(&git, root, &paths).unwrap(),
            want,
            "{text:?}"
        );
    }
}

#[test]
fn change_structure_rejects_directory_replacement_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control = Control::default();
    let git = FakeGit::new(vec![]);

    std::fs::create_dir(root.join("slot")).unwrap();
    let error = check_change_structure(&git, root, &FileChange::Deleted("slot".into()), &control)
        .unwrap_err();
    assert!(format!("{error:#}").contains("已被目录替换"), "{error:#}");
    let error = check_change_structure(
        &git,
        root,
        &FileChange::Renamed("slot".into(), "new".into()),
        &control,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("已被目录替换"), "{error:#}");

    // 不存在的删除路径与普通文件路径均放行；Added 直接放行。
    check_change_structure(&git, root, &FileChange::Deleted("gone".into()), &control).unwrap();
    std::fs::write(root.join("plain"), b"x").unwrap();
    check_change_structure(&git, root, &FileChange::Deleted("plain".into()), &control).unwrap();
    check_change_structure(&git, root, &FileChange::Added("slot".into()), &control).unwrap();

    let cancelled = Control::default();
    cancelled.cancel();
    assert!(
        check_change_structure(&git, root, &FileChange::Deleted("gone".into()), &cancelled)
            .is_err()
    );
    assert!(check_change_structure(
        &git,
        root,
        &FileChange::Modified("plain".into()),
        &cancelled
    )
    .is_err());
    assert!(git.calls().is_empty());
}

#[test]
fn change_structure_submodule_head_rules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control = Control::default();
    let modified = FileChange::Modified("sub".into());

    // HEAD 未变的子模块（仅内部脏内容）拒绝。
    let git = FakeGit::new(vec![
        ok(
            &["ls-tree", "-z", "HEAD", "--", "sub"],
            "160000 commit abc123\tsub\0",
        ),
        ok(&["rev-parse", "HEAD"], "abc123\n"),
    ]);
    let error = check_change_structure(&git, root, &modified, &control).unwrap_err();
    assert!(format!("{error:#}").contains("HEAD 未改变"), "{error:#}");

    // HEAD 已变则放行。
    let git = FakeGit::new(vec![
        any_ok("160000 commit abc123\tsub\0"),
        any_ok("def456\n"),
    ]);
    check_change_structure(&git, root, &modified, &control).unwrap();

    // 非 gitlink 条目与其余路径条目跳过。
    let git = FakeGit::new(vec![any_ok("100644 blob xyz\tplain\0")]);
    check_change_structure(&git, root, &modified, &control).unwrap();
    let git = FakeGit::new(vec![any_ok("160000 commit abc123\tother\0")]);
    check_change_structure(&git, root, &modified, &control).unwrap();

    // 解析失败与执行失败分别报错。
    let git = FakeGit::new(vec![any_ok("garbage-without-tab\0")]);
    assert!(format!(
        "{:#}",
        check_change_structure(&git, root, &modified, &control).unwrap_err()
    )
    .contains("HEAD 条目失败"));
    let git = FakeGit::new(vec![any_ok("160000 tree abc123\tsub\0")]);
    assert!(format!(
        "{:#}",
        check_change_structure(&git, root, &modified, &control).unwrap_err()
    )
    .contains("gitlink 失败"));
    let git = FakeGit::new(vec![any_fail(128, "", "ls-tree boom")]);
    assert!(check_change_structure(&git, root, &modified, &control).is_err());
    let git = FakeGit::new(vec![
        any_ok("160000 commit abc123\tsub\0"),
        any_fail(128, "", "sub boom"),
    ]);
    assert!(format!(
        "{:#}",
        check_change_structure(&git, root, &modified, &control).unwrap_err()
    )
    .contains("检查子模块"));
}

#[test]
fn merge_staging_scope_guard() {
    let root = Path::new("C:\\repo");
    let control = Control::default();

    let git = FakeGit::new(vec![any_ok("a.txt\0"), any_ok("a.txt\0b.txt\0")]);
    check_merge_staging(&git, root, &control).unwrap();
    git.assert_exhausted();

    let git = FakeGit::new(vec![any_ok(""), any_ok("")]);
    check_merge_staging(&git, root, &control).unwrap();

    let git = FakeGit::new(vec![any_ok("a.txt\0extra.txt\0"), any_ok("a.txt\0")]);
    let error = check_merge_staging(&git, root, &control).unwrap_err();
    assert!(format!("{error:#}").contains("extra.txt"), "{error:#}");

    let git = FakeGit::new(vec![any_fail(1, "", "cached boom")]);
    assert!(format!(
        "{:#}",
        check_merge_staging(&git, root, &control).unwrap_err()
    )
    .contains("检查合并暂存区失败"));

    let git = FakeGit::new(vec![
        any_ok(""),
        err(
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                "HEAD",
                "MERGE_HEAD",
            ],
            "scope boom",
        ),
    ]);
    assert!(format!(
        "{:#}",
        check_merge_staging(&git, root, &control).unwrap_err()
    )
    .contains("无法确定合并涉及的文件范围"));

    let cancelled = Control::default();
    cancelled.cancel();
    let git = FakeGit::new(vec![]);
    assert!(check_merge_staging(&git, root, &cancelled).is_err());
}
