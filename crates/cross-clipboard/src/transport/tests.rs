#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    cell::RefCell,
    collections::VecDeque,
    process::{Command, ExitStatus},
    sync::atomic::AtomicBool,
};

type Capture =
    dyn FnMut(&Command, Duration, &AtomicBool, Option<usize>) -> Result<CapturedOutput, String>;

struct GitFixture {
    executable: Option<PathBuf>,
    proxy: SystemProxy,
    custom_resolution: bool,
    capture: Box<Capture>,
}

thread_local! {
    static GIT: RefCell<Option<GitFixture>> = const { RefCell::new(None) };
}

fn with_git<T>(git: GitFixture, test: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            GIT.with_borrow_mut(|git| *git = None);
        }
    }
    GIT.with_borrow_mut(|slot| assert!(slot.replace(git).is_none()));
    let _clear = Clear;
    test()
}

pub(super) fn git_executable() -> Option<PathBuf> {
    GIT.with_borrow(|git| {
        git.as_ref()
            .expect("install a Git fixture")
            .executable
            .clone()
    })
}

pub(super) fn system_proxy() -> SystemProxy {
    GIT.with_borrow(|git| git.as_ref().expect("install a Git fixture").proxy.clone())
}

pub(super) fn capture_git(
    command: &Command,
    timeout: Duration,
    cancel: &AtomicBool,
    limit: Option<usize>,
) -> Result<CapturedOutput, String> {
    GIT.with_borrow_mut(|git| {
        let git = git.as_mut().expect("install a Git fixture");
        if !git.custom_resolution && !git.proxy.is_enabled() && timeout == Duration::from_secs(8) {
            let args = git_args(command);
            if args.iter().any(|arg| arg == "--get-url") {
                if let Some(url) = args.last() {
                    return Ok(reply(url));
                }
            }
            if args.last().is_some_and(|arg| arg == "--verbose") {
                let assignment = args[1].strip_prefix("remote.").unwrap();
                let (remote, url) = assignment.split_once(".url=").unwrap();
                return Ok(reply(&format!("{remote}\t{url} (fetch)\n{remote}\t{url} (push)\n")));
            }
        }
        (git.capture)(command, timeout, cancel, limit)
    })
}

fn fixture(
    capture: impl FnMut(&Command, Duration, &AtomicBool, Option<usize>) -> Result<CapturedOutput, String>
        + 'static,
) -> GitFixture {
    GitFixture {
        executable: Some(PathBuf::from("git.exe")),
        proxy: SystemProxy::default(),
        custom_resolution: false,
        capture: Box::new(capture),
    }
}

fn unexpected_capture(
    _: &Command,
    _: Duration,
    _: &AtomicBool,
    _: Option<usize>,
) -> Result<CapturedOutput, String> {
    panic!("validation should prevent a Git invocation")
}

// Git command arguments at the OS boundary; strip the shared sandbox and batch prefix.
fn git_args(command: &Command) -> Vec<String> {
    let mut args = args(command).into_iter();
    assert_eq!(args.next().as_deref(), Some("--no-replace-objects"));
    let mut args: Vec<_> = args.collect();
    if args
        .get(1)
        .is_some_and(|arg| arg == "credential.interactive=false")
    {
        args.drain(..2);
    }
    if args.get(3).is_some_and(|arg| arg.contains(".pushurl=")) {
        args.drain(..4);
    }
    args
}

fn reply(text: &str) -> CapturedOutput {
    output(0, text.as_bytes(), b"", false)
}

#[test]
fn requests_validate_git_availability_and_cache_creation() {
    let cancel = AtomicBool::new(false);
    let missing = GitFixture {
        executable: None,
        ..fixture(unexpected_capture)
    };
    with_git(missing, || {
        assert_eq!(
            check("https://example.invalid/repo.git", &cancel).unwrap_err(),
            "找不到系统 Git，请安装 Git 并将其加入 PATH。"
        );
    });

    let temp = tempfile::tempdir().unwrap();
    with_git(fixture(unexpected_capture), || {
        let git = Session::new_in(
            "  https://example.invalid/repo.git\n",
            &cancel,
            false,
            Some(temp.path()),
        )
        .unwrap();
        assert_eq!(git.url, "https://example.invalid/repo.git");
        assert_eq!(git.root.path().parent(), Some(temp.path()));
        assert_eq!(
            Session::new_in(
                "https://example.invalid/repo.git",
                &cancel,
                false,
                Some(&temp.path().join("missing"))
            )
            .err()
            .unwrap(),
            "无法建立跨机剪贴板的临时 Git 缓存。"
        );
    });
}

#[test]
fn successful_send_replaces_only_the_dedicated_branch_and_does_not_keep_body_in_cache() {
    let advertised = "a".repeat(64);
    let fetched = "f".repeat(64);
    let known_blob = "b".repeat(64);
    let new_blob = "c".repeat(64);
    let new_tree = "d".repeat(64);
    let new_commit = "e".repeat(64);
    let snapshot = vec![
        Item::Text("跨机正文\r\n".into()),
        Item::File("a.bin".into(), vec![0, 9]),
    ];
    let to_send = snapshot.iter().cloned().map(Arc::new).collect::<Vec<_>>();
    let mut operations = Vec::new();
    let (played, completed) = std::sync::mpsc::channel();
    let git = fixture(move |command, timeout, _, limit| {
        let args = git_args(command);
        let root = command.get_current_dir().unwrap();
        assert_eq!(timeout, Duration::from_secs(20));
        assert_eq!(limit, None);
        operations.push(args[0].clone());
        let result = match args[0].as_str() {
            "ls-remote" => reply(&format!("{advertised}\t{BRANCH}\n")),
            "init" => {
                assert!(args.iter().any(|arg| arg == "--object-format=sha256"));
                reply("")
            }
            "fetch" => reply(""),
            "rev-parse" => reply(&format!("{fetched}\n")),
            "cat-file" => reply(&format!("tree {new_tree}\n\n{V1_MARKER}\n")),
            "ls-tree" => reply(&format!("100644 blob {known_blob}\t{V1_BODY}\0")),
            "hash-object" => {
                assert_eq!(
                    wire::read(&fs::read(root.join(V2_BODY)).unwrap()).unwrap(),
                    snapshot
                );
                reply(&format!("{new_blob}\n"))
            }
            "update-index" => reply(""),
            "write-tree" => reply(&format!("{new_tree}\n")),
            "-c" => {
                assert!(args.iter().any(|arg| arg == V2_MARKER));
                assert!(
                    !args.iter().any(|arg| arg == "-p"),
                    "snapshots must be parentless"
                );
                reply(&format!("{new_commit}\n"))
            }
            "push" => {
                assert_eq!(&args[args.len() - 1], &format!("{new_commit}:{BRANCH}"));
                assert!(args.contains(&format!("--force-with-lease={BRANCH}:{fetched}")));
                assert!(!root.join(V2_BODY).exists());
                played.send(std::mem::take(&mut operations)).unwrap();
                reply("")
            }
            other => panic!("unexpected Git operation: {other}"),
        };
        Ok(result)
    });
    with_git(git, || {
        send("https://example.invalid/repo.git", &to_send, &false.into())
    })
    .unwrap();
    assert_eq!(
        completed.try_recv().unwrap(),
        [
            "ls-remote",
            "init",
            "fetch",
            "rev-parse",
            "cat-file",
            "ls-tree",
            "hash-object",
            "update-index",
            "write-tree",
            "-c",
            "push"
        ]
    );
}

#[test]
fn different_write_repository_is_rejected_without_upload() {
    let mut git = fixture(move |command, _, _, _| {
        let args = git_args(command);
        let result = match args[0].as_str() {
            "ls-remote" if args.iter().any(|arg| arg == "--get-url") => {
                reply("https://allowed.invalid/repo\n")
            }
            "-c" if args.iter().any(|arg| arg == "remote") => {
                let assignment = args[1].strip_prefix("remote.").unwrap();
                let (remote, _) = assignment.split_once(".url=").unwrap();
                reply(&format!("{remote}\thttps://allowed.invalid/repo (fetch)\n{remote}\thttps://other.invalid/repo (push)\n"))
            }
            "ls-remote" => output(2, b"", b"", false),
            "init" => reply(""),
            _ => panic!("未核实实际目标前不得准备或上传草稿"),
        };
        Ok(result)
    });
    git.custom_resolution = true;
    let result = with_git(git, || {
        send(
            "https://allowed.invalid/repo",
            &[Arc::new(Item::Text("本地草稿".into()))],
            &false.into(),
        )
    });
    assert!(result.unwrap_err().to_string().contains("读取与写入仓库地址不同"));
}

#[test]
fn sender_never_pushes_over_an_ordinary_branch() {
    let advertised = "a".repeat(40);
    let fetched = "b".repeat(40);
    let blob = "c".repeat(40);
    let tree = "d".repeat(40);
    let new_commit = "e".repeat(40);
    let (pushed, pushes) = std::sync::mpsc::channel();
    let git = fixture(move |command, _, _, _| {
        let args = git_args(command);
        Ok(match args[0].as_str() {
            "ls-remote" => reply(&format!("{advertised}\t{BRANCH}\n")),
            "init" | "fetch" => reply(""),
            "rev-parse" => reply(&format!("{fetched}\n")),
            // 广告里的版本曾是有效快照，但实际下载的是普通分支的新提交。
            "cat-file" if args[2] == advertised => reply(&format!("tree {tree}\n\n{V2_MARKER}\n")),
            "cat-file" if args[2] == fetched => {
                reply(&format!("tree {tree}\nparent {advertised}\n\n{V2_MARKER}\n"))
            }
            "ls-tree" => reply(&format!("100644 blob {blob}\t{V2_BODY}\0")),
            "hash-object" => reply(&format!("{blob}\n")),
            "update-index" => reply(""),
            "write-tree" => reply(&format!("{tree}\n")),
            "-c" => reply(&format!("{new_commit}\n")),
            "push" => {
                pushed.send(()).unwrap();
                reply("")
            }
            other => panic!("unexpected Git operation: {other}"),
        })
    });
    let result = with_git(git, || {
        send(
            "https://example.invalid/repo.git",
            &[Arc::new(Item::Text("正文".into()))],
            &false.into(),
        )
    });
    assert_eq!(pushes.try_iter().count(), 0, "普通分支不得被覆盖");
    assert_eq!(result.unwrap_err(), BAD_BRANCH);
}

#[test]
fn send_protects_a_branch_created_after_probe() {
    assert_push_conflict(None);
}

#[test]
fn send_protects_a_branch_replaced_after_validation() {
    assert_push_conflict(Some("a".repeat(40)));
}

fn assert_push_conflict(previous: Option<String>) {
    let ordinary = "b".repeat(40);
    let original = ordinary.clone();
    let blob = "c".repeat(40);
    let tree = "d".repeat(40);
    let commit = "e".repeat(40);
    let (pushed, pushes) = std::sync::mpsc::channel();
    let git = fixture(move |command, _, _, _| {
        let args = git_args(command);
        Ok(match args[0].as_str() {
            "ls-remote" => match &previous {
                Some(id) => reply(&format!("{id}\t{BRANCH}\n")),
                None => output(2, b"", b"", false),
            },
            "init" | "fetch" | "update-index" => reply(""),
            "rev-parse" => reply(previous.as_ref().unwrap()),
            "cat-file" => reply(&format!("tree {tree}\n\n{V2_MARKER}\n")),
            "ls-tree" => reply(&format!("100644 blob {blob}\t{V2_BODY}\0")),
            "hash-object" => reply(&blob),
            "write-tree" => reply(&tree),
            "-c" => reply(&commit),
            "push" => {
                // 推送时远端已变成普通分支。模拟 Git 对显式租约的检查。
                let lease = format!("--force-with-lease={BRANCH}:");
                let expected = args.iter().find_map(|arg| arg.strip_prefix(&lease));
                if !args.iter().any(|arg| arg == "--force")
                    && expected.is_some_and(|id| id != ordinary)
                {
                    assert_eq!(expected, Some(previous.as_deref().unwrap_or_default()));
                    pushed.send(ordinary.clone()).unwrap();
                    output(1, b"", b"! [rejected] HEAD -> jch-clipboard (stale info)", false)
                } else {
                    pushed.send(commit.clone()).unwrap();
                    reply("")
                }
            }
            other => panic!("unexpected Git operation: {other}"),
        })
    });
    let result = with_git(git, || {
        send(
            "https://example.invalid/repo.git",
            &[Arc::new(Item::Text("待发送正文".into()))],
            &false.into(),
        )
    });
    assert_eq!(pushes.try_recv().unwrap(), original, "不得覆盖普通分支");
    assert!(pushes.try_recv().is_err(), "冲突后不得自动重推");
    assert!(result.unwrap_err().contains("远端分支已变化"));
}

#[test]
fn send_reports_remote_size_rejection_without_replaying_or_leaving_its_cache() {
    let blob = "a".repeat(40);
    let tree = "b".repeat(40);
    let commit = "c".repeat(40);
    let (pushed, pushes) = std::sync::mpsc::channel();
    let git = fixture(move |command, _, _, _| {
        Ok(match git_args(command)[0].as_str() {
            "ls-remote" => output(2, b"", b"", false),
            "init" | "update-index" => reply(""),
            "hash-object" => reply(&format!("{blob}\n")),
            "write-tree" => reply(&format!("{tree}\n")),
            "-c" => reply(&format!("{commit}\n")),
            "push" => {
                pushed
                    .send(command.get_current_dir().unwrap().to_path_buf())
                    .unwrap();
                output(1, b"", b"error: 413 request entity too large", false)
            }
            other => panic!("unexpected Git operation: {other}"),
        })
    });

    let result = with_git(git, || {
        send(
            "https://example.invalid/repo.git",
            &[Arc::new(Item::Text("待发送正文".into()))],
            &AtomicBool::new(false),
        )
    });

    assert_eq!(
        result.unwrap_err(),
        "发送内容失败：远端拒绝过大的请求，请缩减内容后再发送。"
    );
    let cache = pushes.try_recv().expect("应尝试一次推送");
    assert!(pushes.try_recv().is_err(), "发送失败不得重复推送");
    assert!(!cache.exists(), "失败后不得留下保存原件的临时对象库");
}

#[test]
fn push_reports_stale_lease_from_porcelain_without_exposing_output() {
    let git = fixture(|_, _, _, _| {
        Ok(output(
            1,
            b"To https://private.invalid/repo\n!\tHEAD:refs/heads/jch-clipboard\t[rejected] (stale info)\r\nDone\n",
            b"error: failed to push some refs to 'https://private.invalid/repo'",
            false,
        ))
    });
    let result = with_git(git, || {
        let cancel = AtomicBool::new(false);
        session(&cancel, false).push_once(&mut Command::new("git"))
    });
    assert_eq!(
        result.unwrap_err(),
        "发送内容失败：远端分支已变化，本次未覆盖，请检查后重新发送。"
    );
}

#[test]
fn push_without_confirmation_is_not_retried_or_reported_as_rejected() {
    let git = fixture(|_, _, _, _| Err("已按超时处理".into()));
    let result = with_git(git, || {
        let cancel = AtomicBool::new(false);
        session(&cancel, false).push_once(&mut Command::new("git"))
    });
    let error = result.unwrap_err();
    assert!(error.starts_with(SEND_UNCONFIRMED));
    assert!(error.contains("保留草稿"));
}

#[test]
fn receiver_ignores_missing_and_already_received_snapshots() {
    let oid = "a".repeat(40);
    let url = "https://example.invalid/repo.git";
    let git = fixture(|command, timeout, _, _| {
        assert_eq!(git_args(command)[0], "ls-remote");
        if timeout == Duration::from_secs(120) {
            // The interactive check is a probe too, not an upload or a fetch.
            assert!(!args(command)
                .iter()
                .any(|arg| arg == "credential.interactive=false"));
        }
        Ok(output(2, b"", b"", false))
    });
    with_git(git, || {
        assert!(check(url, &false.into()).is_ok());
        assert_eq!(latest(url, &false.into()).unwrap(), None);
        assert_eq!(receive(url, |_| false, &false.into()).unwrap(), None);
    });

    let already_seen = oid.clone();
    let git = fixture(move |command, _, _, _| {
        assert_eq!(git_args(command)[0], "ls-remote");
        Ok(reply(&format!("{oid}\t{BRANCH}\n")))
    });
    with_git(git, || {
        assert_eq!(receive(url, |id| id == already_seen, &false.into()).unwrap(), None)
    });
}

#[test]
fn receive_uses_fetched_revision_and_bounds_the_blob_read() {
    let url = "https://example.invalid/repo.git";
    let advertised = "1".repeat(40);
    let fetched = "2".repeat(40);
    let blob = "3".repeat(40);
    let expected = fetched.clone();
    let text = "旧版\n保留空白  ";
    let git = fixture(move |command, timeout, _, limit| {
        let args = git_args(command);
        assert_eq!(timeout, Duration::from_secs(20));
        Ok(match args[0].as_str() {
            "ls-remote" => reply(&format!("{advertised}\t{BRANCH}\n")),
            "init" => {
                assert!(args.iter().any(|arg| arg == "--object-format=sha1"));
                reply("")
            }
            "fetch" => reply(""),
            "rev-parse" => reply(&format!("{fetched}\n")),
            "cat-file" if args[1] == "commit" => {
                assert_eq!(args[2], fetched);
                reply(&format!("tree {fetched}\n\n{V1_MARKER}\n"))
            }
            "ls-tree" => reply(&format!("100644 blob {blob}\t{V1_BODY}\0")),
            "cat-file" if args[1] == "-s" => {
                assert_eq!(args[2], blob);
                reply(&format!("{}\n", text.len()))
            }
            "cat-file" if args[1] == "blob" => {
                assert_eq!(limit, Some(4096));
                assert_eq!(args[2], blob);
                reply(text)
            }
            other => panic!("unexpected Git operation: {other}"),
        })
    });
    with_git(git, || {
        assert_eq!(
            receive(url, |_| false, &false.into()).unwrap(),
            Some((expected, Ok(vec![Item::Text(text.into())])))
        );
    });
}

#[test]
fn receive_does_not_replay_last_snapshot_after_branch_changes_during_fetch() {
    let last = "2".repeat(40);
    let fetched = last.clone();
    let git = fixture(move |command, _, _, _| {
        Ok(match git_args(command)[0].as_str() {
            "ls-remote" => reply(&format!("{}\t{BRANCH}\n", "1".repeat(40))),
            "init" | "fetch" => reply(""),
            "rev-parse" => reply(&format!("{fetched}\n")),
            other => panic!("already received; must not perform {other}"),
        })
    });
    with_git(git, || {
        assert_eq!(
            receive("https://example.invalid/repo.git", |id| id == last, &false.into()).unwrap(),
            None
        )
    });
}

#[test]
fn proxy_targets_use_git_rewrites_for_fetch_and_push_without_persisting_a_remote() {
    let mut git = fixture(|command, timeout, _, limit| {
        let args = git_args(command);
        if timeout == Duration::from_secs(8) {
            assert_eq!(limit, None);
            return Ok(if args[0] == "ls-remote" {
                reply("https://read.invalid/repo.git\n")
            } else {
                let root = command
                    .get_current_dir()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                reply(&format!(
                    "unrelated\thttps://other.invalid/repo.git (push)\n{root}\thttps://read.invalid/repo.git (fetch)\n{root}\tssh://write.invalid/repo.git (push)\n"
                ))
            });
        }
        assert_eq!(args[0], "ls-remote");
        assert_eq!(
            command.get_envs().find(|(key, _)| *key == "https_proxy"),
            None,
            "the rewritten read destination is a proxy exception"
        );
        Ok(output(2, b"", b"", false))
    });
    git.proxy =
        SystemProxy::from_registry_values(1, Some("proxy.invalid:8888"), Some("read.invalid"));
    with_git(git, || {
        let cancel = AtomicBool::new(false);
        let session = Session::new("https://example.invalid/repo.git", &cancel, false).unwrap();
        assert_eq!(
            session.network_url(false).unwrap(),
            "https://read.invalid/repo.git"
        );
        assert_eq!(
            session.network_url(true).unwrap(),
            "ssh://write.invalid/repo.git"
        );
        session.probe().unwrap();
        assert!(session.root.path().read_dir().unwrap().next().is_none());
    });
}

#[test]
fn proxy_rewrite_failures_do_not_use_unverified_repository_routes() {
    for outcome in [
        Err("raw host details".to_owned()),
        Ok(output(1, b"", b"raw host details", false)),
        Ok(output(0, b"unverified", b"", true)),
        Ok(output(0, &[0xff], b"", false)),
        Ok(reply("unrelated\thttps://other.invalid (push)\n")),
    ] {
        let mut outcome = Some(outcome);
        let mut git = fixture(move |_, timeout, _, _| {
            assert_eq!(timeout, Duration::from_secs(8));
            outcome
                .take()
                .expect("must not contact the repository after a bad route")
        });
        git.proxy = SystemProxy::from_registry_values(1, Some("proxy.invalid:8888"), None);
        with_git(git, || {
            let cancel = AtomicBool::new(false);
            let session = Session::new("https://example.invalid/repo.git", &cancel, false).unwrap();
            let error = session.push_command(&"a".repeat(40), None).unwrap_err();
            assert_eq!(error, "无法确定系统 Git 的目标地址。");
        });
    }

    let git = fixture(|_, _, cancel, _| {
        cancel.store(true, Ordering::Release);
        Err("unreported external failure".into())
    });
    let mut git = git;
    git.custom_resolution = true;
    with_git(git, || {
        let cancel = AtomicBool::new(false);
        let session = Session::new("https://example.invalid/repo.git", &cancel, false).unwrap();
        assert_eq!(session.network_url(false).unwrap_err(), CANCELLED);
    });
}

#[test]
fn transport_errors_distinguish_timeout_cancel_and_unavailable_capture() {
    let url = "https://example.invalid/repo.git";
    for (error, cancelled, expected) in [
        (
            "已按超时处理",
            false,
            "检查远端专用分支超时，请检查网络、代理或认证。",
        ),
        (
            "raw command with private token",
            false,
            "检查远端专用分支失败：无法完成系统 Git 命令。",
        ),
        ("raw command with private token", true, CANCELLED),
    ] {
        let git = fixture(move |_, _, flag, _| {
            flag.store(cancelled, Ordering::Release);
            Err(error.into())
        });
        assert_eq!(
            with_git(git, || check(url, &false.into())).unwrap_err(),
            expected
        );
    }
}

fn exit_status(code: i32) -> ExitStatus {
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(code as u32)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw(code << 8)
    }
}

fn output(code: i32, stdout: &[u8], stderr: &[u8], truncated: bool) -> CapturedOutput {
    CapturedOutput {
        status: exit_status(code),
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
        stdout_truncated: truncated,
        stderr_truncated: false,
    }
}

fn session<'a>(cancel: &'a AtomicBool, interactive: bool) -> Session<'a> {
    Session {
        exe: PathBuf::from("git"),
        root: tempfile::tempdir().unwrap(),
        url: "https://example.invalid/repo.git",
        cancel,
        interactive,
        read_url: OnceCell::new(),
        batch_ssh: OnceCell::new(),
    }
}

fn envs(command: &Command) -> Vec<(String, Option<String>)> {
    command
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

fn env_value<'a>(envs: &'a [(String, Option<String>)], key: &str) -> Option<&'a Option<String>> {
    envs.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn args(command: &Command) -> Vec<String> {
    command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn session_new_rejects_cancelled_blank_control_and_relative_urls() {
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        Session::new("https://example.invalid/repo.git", &cancelled, false)
            .err()
            .unwrap(),
        CANCELLED
    );
    let cancel = AtomicBool::new(false);
    for url in ["", "   "] {
        assert_eq!(
            Session::new(url, &cancel, false).err().unwrap(),
            "请填写仓库地址。"
        );
    }
    for url in [
        "https://exa\tmple.invalid/repo.git",
        "https://example.invalid/repo.git\npath",
        "origin",
        "repo.git",
        "relative/path/repo",
    ] {
        assert_eq!(
            Session::new(url, &cancel, false).err().unwrap(),
            "请输入 Git 仓库地址，而不是远端名称或相对路径。",
            "{url:?}"
        );
    }
}

#[test]
fn public_entry_points_validate_before_any_git_lookup() {
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        check("https://example.invalid/repo.git", &cancelled)
            .err()
            .unwrap(),
        CANCELLED
    );
    assert_eq!(
        latest("https://example.invalid/repo.git", &cancelled)
            .err()
            .unwrap(),
        CANCELLED
    );
    assert_eq!(
        receive("https://example.invalid/repo.git", |_| false, &cancelled)
            .err()
            .unwrap(),
        CANCELLED
    );

    let cancel = AtomicBool::new(false);
    let oversized = [Arc::new(Item::Text("x".repeat(LIMIT + 1)))];
    assert_eq!(send("", &oversized, &cancel).err().unwrap(), TOO_LARGE);
    assert_eq!(
        send("https://example.invalid/repo.git", &[], &cancel)
            .err()
            .unwrap(),
        "内容为空，请添加内容后再发送。"
    );
    let bad_name = [Arc::new(Item::File("../x.txt".into(), vec![1]))];
    assert_eq!(
        send("https://example.invalid/repo.git", &bad_name, &cancel)
            .err()
            .unwrap(),
        "文件名无效或过长。"
    );
}

#[test]
fn noninteractive_command_isolates_environment_and_disables_prompts() {
    let cancel = AtomicBool::new(false);
    let git = session(&cancel, false);
    let command = git.command();
    let root = git.root.path().to_owned();
    assert_eq!(command.get_current_dir(), Some(root.as_path()));
    assert_eq!(command.get_program(), std::ffi::OsStr::new("git"));

    let arguments = args(&command);
    assert_eq!(
        arguments.first().map(String::as_str),
        Some("--no-replace-objects")
    );
    assert!(arguments
        .windows(2)
        .any(|pair| pair == ["-c", "credential.interactive=false"]));

    let envs = envs(&command);
    let expect = |key: &str, value: &str| {
        assert_eq!(
            env_value(&envs, key),
            Some(&Some(value.to_string())),
            "{key}"
        );
    };
    expect("LC_ALL", "C");
    expect("LANGUAGE", "C");
    expect("GIT_AUTHOR_NAME", "JchTools Clipboard");
    expect("GIT_COMMITTER_EMAIL", "clipboard@jchtools.invalid");
    assert!(env_value(&envs, "GIT_ALLOW_PROTOCOL")
        .is_some_and(|value| value.as_deref().is_some_and(|v| v.contains("https"))));
    expect("GIT_TERMINAL_PROMPT", "0");
    expect("GCM_INTERACTIVE", "never");
    expect("GIT_ASKPASS", "");
    expect("SSH_ASKPASS_REQUIRE", "never");
    assert_eq!(env_value(&envs, "GIT_SSH_VARIANT"), None);
    assert_eq!(env_value(&envs, "GIT_SSH_COMMAND"), None);
    expect("GIT_TRACE2", "0");
    // 调用者环境中可改变仓库或凭据的变量必须被显式移除。
    for key in [
        "GIT_DIR",
        "GIT_CONFIG",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GCM_TRACE",
    ] {
        assert_eq!(env_value(&envs, key), Some(&None), "{key} must be removed");
    }
}

#[test]
fn batch_ssh_uses_the_existing_ssh_executable_and_identity() {
    let git = fixture(|command, _, _, _| {
        let args = git_args(command);
        match args[0].as_str() {
            "config" => Ok(reply("\"C:/Program Files/Git/ssh.exe\" -i \"C:/keys/team key\"\n")),
            "ls-remote" => {
                assert_eq!(
                    env_value(&envs(command), "GIT_SSH_COMMAND").and_then(Option::as_deref),
                    Some("\"C:/Program Files/Git/ssh.exe\" -oBatchMode=yes -i \"C:/keys/team key\"")
                );
                Ok(output(2, b"", b"", false))
            }
            _ => panic!("unexpected command"),
        }
    });
    assert_eq!(with_git(git, || latest("git@host:repo", &false.into())), Ok(None));
    assert_eq!(
        batch_ssh("ssh -i team-key").as_deref(),
        Ok("ssh -oBatchMode=yes -i team-key")
    );
}

#[test]
fn interactive_command_keeps_prompts_enabled() {
    let cancel = AtomicBool::new(false);
    let git = session(&cancel, true);
    let command = git.command();
    let arguments = args(&command);
    assert!(!arguments
        .iter()
        .any(|arg| arg.contains("credential.interactive")));
    let envs = envs(&command);
    assert_eq!(env_value(&envs, "GIT_TERMINAL_PROMPT"), None);
    assert_eq!(env_value(&envs, "GIT_ASKPASS"), None);
    assert_eq!(env_value(&envs, "GIT_DIR"), Some(&None));
}

#[test]
fn execution_command_appends_local_arguments_without_network_defaults() {
    let cancel = AtomicBool::new(false);
    let git = session(&cancel, false);
    let command = git
        .execution_command(&["rev-parse", "--verify", "FETCH_HEAD"])
        .unwrap();
    let arguments = args(&command);
    assert_eq!(
        arguments[arguments.len() - 3..],
        ["rev-parse", "--verify", "FETCH_HEAD"]
    );
}

#[test]
fn checked_stdout_classifies_failure_and_truncation_without_leaking_stderr() {
    assert_eq!(
        checked_stdout(output(0, b"payload", b"", false), "读取内容").unwrap(),
        b"payload"
    );
    assert_eq!(
        checked_stdout(output(0, b"partial", b"", true), "读取内容")
            .err()
            .unwrap(),
        "读取内容失败：Git 返回的信息过大或不完整。"
    );
    let error = checked_stdout(
        output(
            1,
            b"",
            b"fatal: secret-token-123 at C:\\private\\repo",
            false,
        ),
        "发送内容",
    )
    .err()
    .unwrap();
    assert_eq!(
        error,
        "发送内容失败：系统 Git 操作失败，请检查仓库地址、权限和网络。"
    );
    assert!(!error.contains("secret-token-123"));
}

#[test]
fn git_error_maps_each_diagnostic_family_to_a_stable_reason() {
    let cases: &[(&[u8], &str)] = &[
        (
            b"error: 413 request entity too large",
            "远端拒绝过大的请求，请缩减内容后再发送。",
        ),
        (
            b"Host key verification failed",
            "SSH 主机身份未确认或已变更，请在系统 Git 中核实。",
        ),
        (
            b"ssl connect error: certificate verify failed",
            "TLS 连接或证书校验失败，请检查系统 Git 和代理配置。",
        ),
        (
            b"HTTP 407 Proxy Authentication Required",
            "代理连接或认证失败，请检查系统 Git 的代理设置。",
        ),
        (
            b"fatal: Authentication failed for 'https://x/'",
            "认证失败或缺少凭据，请先主动测试连接并完成授权。",
        ),
        (
            b"Permission denied (publickey).",
            "认证失败或缺少凭据，请先主动测试连接并完成授权。",
        ),
        (
            b"remote: Repository not found.",
            "仓库或分支不存在，或没有访问权限；请检查地址和权限。",
        ),
        (
            b"Could not resolve host: example.invalid",
            "无法连接远端，请检查网络和仓库地址。",
        ),
        (
            b"fatal: transport 'foo' not allowed",
            "仓库地址使用的 Git 协议或对象格式不受支持。",
        ),
        (
            b"remote rejected: hook declined",
            "远端拒绝操作，请检查仓库权限及专用分支是否允许强推。",
        ),
        (
            b"fatal: something entirely different",
            "系统 Git 操作失败，请检查仓库地址、权限和网络。",
        ),
    ];
    for (stderr, reason) in cases {
        assert_eq!(
            git_error("发送内容", stderr),
            format!("发送内容失败：{reason}"),
            "{stderr:?}"
        );
    }
    // 认证类先于普通 permission denied，使带括号的 publickey 提示归入认证。
    assert!(git_error("检查", b"PERMISSION DENIED (PUBLICKEY)").contains("认证失败或缺少凭据"));
}

#[test]
fn oid_validation_accepts_only_40_or_64_hex() {
    let oid40 = "a".repeat(40);
    let oid64 = "F".repeat(64);
    assert!(is_oid(&oid40));
    assert!(is_oid(&oid64));
    assert!(!is_oid(&"a".repeat(39)));
    assert!(!is_oid(&"a".repeat(41)));
    assert!(!is_oid(&"a".repeat(63)));
    assert!(!is_oid(&"g".repeat(40)));
    assert!(!is_oid(""));
    assert_eq!(object_id(format!("{oid40}\n").into_bytes()).unwrap(), oid40);
    assert_eq!(
        object_id(format!("{oid64} \t\r\n").into_bytes()).unwrap(),
        oid64
    );
    assert_eq!(
        object_id(format!(" {oid40}").into_bytes()).err().unwrap(),
        BAD_REPLY
    );
    assert_eq!(object_id(vec![0xff, 0xfe]).err().unwrap(), BAD_REPLY);
    assert_eq!(object_id(b"short\n".to_vec()).err().unwrap(), BAD_REPLY);
}

#[test]
fn probe_output_parses_dedicated_branch_listing() {
    let oid = "b".repeat(40);
    assert_eq!(probe_output(output(2, b"", b"", false)).unwrap(), None);

    let line = format!("{oid}\t{BRANCH}\n");
    assert_eq!(
        probe_output(output(0, line.as_bytes(), b"", false)).unwrap(),
        Some(oid.clone())
    );
    let no_newline = format!("{oid}\t{BRANCH}");
    assert_eq!(
        probe_output(output(0, no_newline.as_bytes(), b"", false)).unwrap(),
        Some(oid.clone())
    );

    for stdout in [
        format!("{oid}\trefs/heads/main\n"),
        "xyz\t".to_owned() + BRANCH + "\n",
        format!("{}\t{BRANCH}\n", "b".repeat(41)),
        format!("{oid}{BRANCH}\n"),
    ] {
        assert_eq!(
            probe_output(output(0, stdout.as_bytes(), b"", false))
                .err()
                .unwrap(),
            BAD_REPLY,
            "{stdout:?}"
        );
    }
    assert_eq!(
        probe_output(output(0, &[0xff, b'\t'], b"", false))
            .err()
            .unwrap(),
        BAD_REPLY
    );
    assert_eq!(
        probe_output(output(0, line.as_bytes(), b"", true))
            .err()
            .unwrap(),
        "检查远端专用分支失败：Git 返回的信息过大或不完整。"
    );
    // exit-code 2 但带输出不是“无分支”，按失败分类且不回显远端文本。
    let error = probe_output(output(2, b"unexpected", b"repository not found", false))
        .err()
        .unwrap();
    assert!(error.contains("仓库或分支不存在"), "{error}");
    assert!(!error.contains("unexpected"));
}

fn oid40(seed: u8) -> String {
    (0..40)
        .map(|index| char::from_digit(u32::from((seed + index) % 16), 16).unwrap())
        .collect()
}

fn blob_result(
    commit: Result<Vec<u8>, String>,
    tree: Result<Vec<u8>, String>,
) -> (Result<(String, Version), String>, Vec<Vec<String>>) {
    let calls: RefCell<Vec<Vec<String>>> = RefCell::new(Vec::new());
    let mut replies: VecDeque<Result<Vec<u8>, String>> = VecDeque::from([commit, tree]);
    let result = clipboard_blob(&oid40(1), |_stage, arguments| {
        calls.borrow_mut().push(
            arguments
                .iter()
                .map(|arg| arg.to_string())
                .collect::<Vec<_>>(),
        );
        replies.pop_front().expect("scripted reply")
    });
    let calls = calls.into_inner();
    (result, calls)
}

fn commit_text(marker: &str, extra_header: &str) -> Vec<u8> {
    let mut headers = format!("tree {}", oid40(3));
    if !extra_header.is_empty() {
        headers.push('\n');
        headers.push_str(extra_header);
    }
    format!("{headers}\n\n{marker}\n").into_bytes()
}

fn tree_text(mode: &str, oid: &str, name: &str) -> Vec<u8> {
    format!("{mode} blob {oid}\t{name}\0").into_bytes()
}

#[test]
fn clipboard_blob_accepts_parentless_v1_and_v2_snapshots() {
    let (result, calls) = blob_result(
        Ok(commit_text(V2_MARKER, "author A <a@x> 0 +0000")),
        Ok(tree_text("100644", &oid40(5), V2_BODY)),
    );
    let (blob, version) = result.unwrap();
    assert_eq!(blob, oid40(5));
    assert!(matches!(version, Version::V2));
    assert_eq!(
        calls,
        [
            vec!["cat-file".into(), "commit".into(), oid40(1)],
            vec!["ls-tree".into(), "-z".into(), oid40(1),]
        ]
    );

    let (result, _) = blob_result(
        Ok(commit_text(V1_MARKER, "")),
        Ok(tree_text("100644", &oid40(6), V1_BODY)),
    );
    let (blob, version) = result.unwrap();
    assert_eq!(blob, oid40(6));
    assert!(matches!(version, Version::V1));
}

#[test]
fn clipboard_blob_rejects_parents_wrong_markers_and_bad_trees() {
    let good_tree = Ok(tree_text("100644", &oid40(5), V2_BODY));
    let rejects = [
        // 有父提交：普通分支不得被当作专用快照覆盖。
        Ok(commit_text(V2_MARKER, &format!("parent {}", oid40(9)))),
        Ok(commit_text("someone else", "")),
        Ok(format!("tree {}\n\n", oid40(3)).into_bytes()),
        Ok(b"no blank line separator".to_vec()),
        Ok(vec![0xff, 0xfe]),
    ];
    for commit in rejects {
        let (result, _) = blob_result(commit, good_tree.clone());
        assert_eq!(result.err().unwrap(), BAD_BRANCH);
    }

    let good_commit = Ok(commit_text(V2_MARKER, ""));
    for tree in [
        Ok(tree_text("100755", &oid40(5), V2_BODY)),
        Ok(tree_text("100644", &oid40(5), V1_BODY)),
        Ok(tree_text("100644", "not-an-oid", V2_BODY)),
        Ok(b"100644 blob abc".to_vec()),
        Ok(vec![0xff]),
        Err("ls failed".to_string()),
    ] {
        // 最后一个用例之后单独断言；前六个是 BAD_BRANCH。
        let (result, _) = blob_result(good_commit.clone(), tree.clone());
        match result {
            Err(error) => assert!(error == BAD_BRANCH || error == "ls failed", "{error}"),
            Ok(_) => panic!("expected rejection"),
        }
    }
    // 缺少结尾 NUL 的树输出同样被拒绝（单独构造以免与上表重复）。
    let (result, _) = blob_result(
        Ok(commit_text(V2_MARKER, "")),
        Ok(format!("100644 blob {}\t{}", oid40(5), V2_BODY).into_bytes()),
    );
    assert_eq!(result.err().unwrap(), BAD_BRANCH);

    let (result, _) = blob_result(Err("cat failed".into()), Ok(Vec::new()));
    assert_eq!(result.err().unwrap(), "cat failed");
}

fn read_items_result(
    version: Version,
    size_reply: Result<Vec<u8>, String>,
    data_reply: Result<Vec<u8>, String>,
) -> (Result<Vec<Item>, String>, Vec<(String, Option<usize>)>) {
    let calls: RefCell<Vec<(String, Vec<String>, Option<usize>)>> = RefCell::new(Vec::new());
    let mut replies: VecDeque<Result<Vec<u8>, String>> = VecDeque::from([size_reply, data_reply]);
    let blob = oid40(2);
    let result = read_items(&blob, version, |stage, arguments, limit| {
        calls.borrow_mut().push((
            stage.into(),
            arguments.iter().map(|arg| arg.to_string()).collect(),
            limit,
        ));
        replies.pop_front().expect("scripted reply")
    });
    let calls = calls
        .into_inner()
        .into_iter()
        .map(|(stage, arguments, limit)| (format!("{stage}:{}", arguments.join(" ")), limit))
        .collect();
    (result, calls)
}

#[test]
fn read_items_decodes_legacy_text_and_v2_frames() {
    let text = "旧版\r\n正文".to_string();
    let (result, calls) = read_items_result(
        Version::V1,
        Ok(format!("{}\n", text.len()).into_bytes()),
        Ok(text.as_bytes().to_vec()),
    );
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1, Some(text.len()));
    assert_eq!(result.unwrap(), [Item::Text(text)]);

    let items = vec![
        Item::Text("新版".into()),
        Item::File("a.bin".into(), vec![0, 9]),
    ];
    let mut raw = Vec::new();
    wire::write(
        &mut raw,
        &items.iter().cloned().map(Arc::new).collect::<Vec<_>>(),
    )
    .unwrap();
    let (result, _) = read_items_result(
        Version::V2,
        Ok(format!("{}\n", raw.len()).into_bytes()),
        Ok(raw),
    );
    assert_eq!(result.unwrap(), items);
}

#[test]
fn read_items_rejects_bad_sizes_and_mismatched_data() {
    for size_reply in [
        Ok(vec![0xff]),
        Ok(b"not-a-number\n".to_vec()),
        Ok(b"-1\n".to_vec()),
    ] {
        let (result, _) = read_items_result(Version::V1, size_reply, Ok(Vec::new()));
        assert_eq!(result.err().unwrap(), BAD_REPLY);
    }
    let (result, calls) = read_items_result(
        Version::V1,
        Ok(format!("{}\n", LIMIT + 1).into_bytes()),
        Ok(Vec::new()),
    );
    assert_eq!(result.err().unwrap(), REMOTE_TOO_LARGE);
    assert_eq!(calls.len(), 1);

    let (result, _) = read_items_result(Version::V1, Ok(b"0\n".to_vec()), Ok(Vec::new()));
    assert_eq!(result.err().unwrap(), "远端正文为空，未写入剪贴板。");

    let (result, _) = read_items_result(
        Version::V2,
        Ok(format!("{}\n", wire::MAX_BLOB + 1).into_bytes()),
        Ok(Vec::new()),
    );
    assert_eq!(result.err().unwrap(), wire::BAD_WIRE);

    let (result, _) = read_items_result(Version::V1, Ok(b"4\n".to_vec()), Ok(b"short".to_vec()));
    assert_eq!(result.err().unwrap(), BAD_REPLY);

    let (result, _) = read_items_result(Version::V1, Ok(b"1\n".to_vec()), Ok(vec![0xff]));
    assert_eq!(result.err().unwrap(), "远端正文不是有效的 UTF-8 文字。");

    let (result, _) = read_items_result(Version::V2, Ok(b"3\n".to_vec()), Ok(b"bad".to_vec()));
    assert_eq!(result.err().unwrap(), wire::BAD_WIRE);

    let (result, calls) = read_items_result(Version::V1, Err("size failed".into()), Ok(Vec::new()));
    assert_eq!(result.err().unwrap(), "size failed");
    assert_eq!(calls.len(), 1);

    let (result, _) =
        read_items_result(Version::V1, Ok(b"1\n".to_vec()), Err("blob failed".into()));
    assert_eq!(result.err().unwrap(), "blob failed");
}

#[test]
fn make_commit_writes_index_entry_and_removes_body_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(V2_BODY), b"frame").unwrap();
    let blob_oid = oid40(4);
    let tree_oid = oid40(5);
    let commit_oid = oid40(6);
    let calls: RefCell<Vec<Vec<String>>> = RefCell::new(Vec::new());
    let mut replies: VecDeque<Result<Vec<u8>, String>> = VecDeque::from([
        Ok(format!("{blob_oid}\n").into_bytes()),
        Ok(Vec::new()),
        Ok(format!("{tree_oid}\n").into_bytes()),
        Ok(format!("{commit_oid}\n").into_bytes()),
    ]);
    let result = make_commit(
        dir.path(),
        V2_BODY,
        V2_MARKER,
        "nonce-1",
        |_stage, arguments| {
            calls
                .borrow_mut()
                .push(arguments.iter().map(|arg| arg.to_string()).collect());
            replies.pop_front().expect("scripted reply")
        },
    );
    assert_eq!(result.unwrap(), commit_oid);
    assert!(!dir.path().join(V2_BODY).exists());
    let calls = calls.into_inner();
    assert_eq!(calls.len(), 4);
    assert!(calls[1]
        .iter()
        .any(|arg| arg == &format!("100644,{blob_oid},{V2_BODY}")));
    assert!(calls[3].iter().any(|arg| arg == V2_MARKER));
    assert!(calls[3].iter().any(|arg| arg == "nonce-1"));
    assert!(calls[3].iter().any(|arg| arg == &tree_oid));
}

#[test]
fn make_commit_propagates_each_git_stage_failure() {
    let dir = tempfile::tempdir().unwrap();
    let stage = |fail_at: usize, body_exists: bool| {
        let body = dir.path().join(V2_BODY);
        if body_exists {
            fs::write(&body, b"frame").unwrap();
        } else {
            let _ = fs::remove_file(&body);
        }
        let replies: Vec<Result<Vec<u8>, String>> = (0..4)
            .map(|index| {
                if index == fail_at {
                    Err(format!("stage {index} failed"))
                } else {
                    Ok(format!("{}\n", oid40(u8::try_from(4 + index).unwrap())).into_bytes())
                }
            })
            .collect();
        let mut replies: VecDeque<_> = replies.into_iter().collect();
        make_commit(dir.path(), V2_BODY, V2_MARKER, "nonce", |_stage, _args| {
            replies.pop_front().expect("scripted reply")
        })
    };
    assert_eq!(stage(0, true).err().unwrap(), "stage 0 failed");
    assert!(dir.path().join(V2_BODY).exists());
    assert_eq!(stage(1, true).err().unwrap(), "stage 1 failed");
    assert!(!dir.path().join(V2_BODY).exists());
    assert_eq!(stage(2, true).err().unwrap(), "stage 2 failed");
    assert_eq!(stage(3, true).err().unwrap(), "stage 3 failed");
    // 正文文件不存在时，哈希成功后删除失败被报告而不是继续写索引。
    assert_eq!(
        stage(usize::MAX, false).err().unwrap(),
        "无法清理跨机剪贴板的临时内容。"
    );
}

#[test]
fn write_body_round_trips_and_reports_temp_write_failures() {
    let dir = tempfile::tempdir().unwrap();
    let items = vec![
        Arc::new(Item::Text("正文".into())),
        Arc::new(Item::File("a.bin".into(), vec![1, 2])),
    ];
    write_body(dir.path(), &items).unwrap();
    let raw = fs::read(dir.path().join(V2_BODY)).unwrap();
    assert_eq!(wire::read(&raw).unwrap().len(), 2);

    assert_eq!(
        write_body(&dir.path().join("missing"), &items)
            .err()
            .unwrap(),
        TEMP_WRITE
    );
    let file_root = dir.path().join(V2_BODY);
    assert_eq!(write_body(&file_root, &items).err().unwrap(), TEMP_WRITE);
}
