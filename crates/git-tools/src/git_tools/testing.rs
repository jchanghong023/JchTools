//! 离线 UT 的脚本化 Git 执行替身：按顺序回放预置应答并记录调用参数，
//! 不启动任何子进程、不访问网络。`on_call` 钩子在回放前触发，用于在
//! 调用边界模拟用户停止（如 fetch 刚完成时取消）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::command::{GitOutput, GitRunner};
use anyhow::Result;
use jchtools_file_core::control::Control;
use std::{
    cell::{OnceCell, RefCell}, collections::VecDeque, path::{Path, PathBuf}, rc::Rc,
};

pub(super) enum Resp {
    Out(GitOutput),
    Err(String),
    Push(String, Box<Entry>),
}

pub(super) type Entry = (Option<Vec<String>>, Resp);

pub(super) struct FakeGit {
    queue: RefCell<VecDeque<Entry>>,
    calls: RefCell<Vec<Vec<String>>>,
    hook: RefCell<Option<Rc<dyn Fn(&[String])>>>,
    state: OnceCell<tempfile::TempDir>,
}

impl FakeGit {
    pub(super) fn new(entries: Vec<Entry>) -> Self {
        let mut queue = VecDeque::with_capacity(entries.len());
        for entry in entries {
            match entry {
                (_, Resp::Push(head, reply)) => {
                    queue.extend(push_probe(&head));
                    queue.push_back(*reply);
                }
                entry => queue.push_back(entry),
            }
        }
        Self {
            queue: RefCell::new(queue),
            calls: RefCell::new(Vec::new()),
            hook: RefCell::new(None),
            state: OnceCell::new(),
        }
    }

    pub(super) fn on_call(&self, hook: impl Fn(&[String]) + 'static) {
        *self.hook.borrow_mut() = Some(Rc::new(hook));
    }

    /// Simulate Stop while the matching Git command returns.
    pub(super) fn stop_on_argument(&self, argument: &'static str) -> Rc<Control> {
        let control = Rc::new(Control::default());
        let cancel = Rc::clone(&control);
        self.on_call(move |args| {
            if args.iter().any(|arg| arg == argument) {
                cancel.cancel();
            }
        });
        control
    }

    pub(super) fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }

    pub(super) fn assert_exhausted(&self) {
        let queue = self.queue.borrow();
        assert!(
            queue.is_empty(),
            "仍有未消费的脚本应答（第 1 条参数期望：{:?}）",
            queue.front().map(|(args, _)| args)
        );
    }
}

impl GitRunner for FakeGit {
    fn recovery_file(&self, _cwd: &Path) -> Result<PathBuf> {
        Ok(self.state.get_or_init(|| tempfile::tempdir().unwrap()).path().join(super::recovery::STATE_FILE))
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput> {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.calls.borrow_mut().push(owned.clone());
        if let Some(hook) = self.hook.borrow().as_ref() {
            hook(&owned);
        }
        // 异常/覆盖用例显式提供探测结果；常规场景默认配置未设置、索引干净。
        if self.queue.borrow().front().and_then(|(expected, _)| expected.as_ref()) != Some(&owned) {
            let standard = match args {
                ["config", "--bool", "--get", "push.followTags"] => Some(output(false, Some(1), "", "")),
                ["diff", "--cached", "--quiet", "--exit-code"]
                | ["ls-files", "--others", "--ignored", "--exclude-standard", "-z"] => Some(output(true, Some(0), "", "")),
                ["merge-base", "--is-ancestor", "FETCH_HEAD", "HEAD"] => {
                    let after_merge = self.calls.borrow().iter().rev().find_map(|call| match call.first().map(String::as_str) {
                        Some("merge") => Some(true),
                        Some("fetch") => Some(false),
                        _ => None,
                    }).unwrap_or(false);
                    Some(output(after_merge, Some(i32::from(u8::from(!after_merge))), "", ""))
                }
                _ => None,
            };
            if let Some(out) = standard {
                return Ok(out);
            }
        }
        let (expected, resp) = self
            .queue
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| panic!("未脚本化的 Git 调用：{owned:?}（cwd={cwd:?}）"));
        if let Some(expected) = &expected {
            assert_eq!(&owned, expected, "Git 调用参数与脚本期望不符");
        }
        match resp {
            Resp::Out(out) => Ok(out),
            Resp::Err(message) => Err(anyhow::anyhow!(message)),
            Resp::Push(..) => panic!("推送脚本不能嵌套"),
        }
    }
}

pub(super) fn output(success: bool, code: Option<i32>, stdout: &str, stderr: &str) -> GitOutput {
    GitOutput {
        success,
        code,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

pub(super) fn expect(args: &[&str]) -> Option<Vec<String>> {
    Some(args.iter().map(|s| s.to_string()).collect())
}

/// 命令成功（退出码 0）且参数与期望一致的条目。
pub(super) fn ok(args: &[&str], stdout: &str) -> Entry {
    (expect(args), Resp::Out(output(true, Some(0), stdout, "")))
}

/// 不校验参数的成功条目（仍记录于 calls 供事后断言）。
pub(super) fn any_ok(stdout: &str) -> Entry {
    (None, Resp::Out(output(true, Some(0), stdout, "")))
}

/// 命令以非零码失败且参数与期望一致的条目。
pub(super) fn fail(args: &[&str], code: i32, stderr: &str) -> Entry {
    (
        expect(args),
        Resp::Out(output(false, Some(code), "", stderr)),
    )
}

pub(super) const URL: &str = "https://upstream.example/repo.git";

pub(super) fn push_probe(head: &str) -> Vec<Entry> {
    vec![
        ok(&["symbolic-ref", "HEAD"], "refs/heads/main\n"),
        ok(&["config", "--get", "branch.main.remote"], "origin\n"),
        ok(
            &["config", "--get", "branch.main.merge"],
            "refs/heads/main\n",
        ),
        any_fail(1, "", ""),
        any_fail(1, "", ""),
        any_fail(1, "", ""),
        any_ok("false\n"),
        ok(&["remote", "get-url", "origin"], URL),
        ok(&["remote", "get-url", "--push", "--all", "origin"], URL),
        any_fail(1, "", ""),
        ok(&["rev-parse", "HEAD"], head),
    ]
}

pub(super) fn push_reply(head: &str, reply: Entry) -> Entry {
    let push = (expect(super::push::PUSH_ARGS), reply.1);
    (None, Resp::Push(head.into(), Box::new(push)))
}

pub(super) fn pushed(head: &str) -> Entry {
    push_reply(
        head,
        any_ok("=\trefs/heads/main:refs/heads/main\t[up to date]\n"),
    )
}

pub(super) fn rejected_push() -> Entry {
    push_reply(
        "a1",
        any_fail(
            1,
            "!\trefs/heads/main:refs/heads/main\t[rejected] (fetch first)\n",
            "",
        ),
    )
}

pub(super) fn checked_message(path: &str) -> Entry {
    ok(&["log", "-1", "--format=format:%H%x00%B", "HEAD", "--"], &format!("a1\0update: {path}\n"))
}

pub(super) fn any_fail(code: i32, stdout: &str, stderr: &str) -> Entry {
    (None, Resp::Out(output(false, Some(code), stdout, stderr)))
}

/// 命令执行本身失败（子进程层错误）的条目。
pub(super) fn err(args: &[&str], message: &str) -> Entry {
    (expect(args), Resp::Err(message.to_owned()))
}

pub(super) fn any_err(message: &str) -> Entry {
    (None, Resp::Err(message.to_owned()))
}

/// 自定义输出（截断/无退出码等）条目。
pub(super) fn any_out(out: GitOutput) -> Entry {
    (None, Resp::Out(out))
}

pub(super) fn truncated_stdout(stdout: &str) -> GitOutput {
    GitOutput {
        stdout_truncated: true,
        ..output(true, Some(0), stdout, "")
    }
}

pub(super) fn collect_logs() -> Rc<RefCell<Vec<String>>> {
    Rc::new(RefCell::new(Vec::new()))
}

pub(super) fn logs_fn(buf: &Rc<RefCell<Vec<String>>>) -> impl Fn(&str) {
    let buf = buf.clone();
    move |line: &str| buf.borrow_mut().push(line.to_owned())
}

pub(super) fn joined(buf: &Rc<RefCell<Vec<String>>>) -> String {
    buf.borrow().join("\n")
}
