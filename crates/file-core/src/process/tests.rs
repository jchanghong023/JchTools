//! 进程纯逻辑 UT：只用内存 reader/writer/channel 与进程边界替身验证分行、
//! 摘要、限读、等待、取消、超时与终态回收时序。真实子进程启停、真实 Job
//! 系统调用不在单元测试中执行。公共入口的预取消用例传入带 NUL 的
//! 无效程序名，即使取消检查回归也不会启动任何程序。
//!
//! 生产路径经 `run_capture_core` / `run_stream_core` 注入真实 `Child` 与
//! Windows Job 守卫；这里注入 `FakeChild` / `FakeGuard`，断言的是同一份
//! 核心逻辑对事件序列（kill/wait/guard_drop 先后）与错误文本的承诺。

use super::capture::{
    capture_truncation_note, join_with_deadline, read_all_capped, read_all_capped_ext, reap,
    run_capture_core, run_capture_logged, wait_child_with_deadline, CancelSource, CaptureSpec,
    CapturedCore, ChildProcess, ChildStatus,
};
use super::pipe::{executable_kind, is_metadata_line, pump, summarize_failure, PipeMessage};
use super::stream::{run_stream_core, run_stream_logged};
use super::{
    run, run_with_idle_timeout, run_with_timeout_cancel, run_with_timeout_control_limit,
    CapturedOutput,
};
use crate::control::Control;
use anyhow::anyhow;
use proptest::{collection, prelude::*};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// 关闭失败持久化：默认会在源码旁写 proptest-regressions 文件，违反仓库的 .tmp/ 规则；
/// 失败用例由 panic 消息里的 minimal failing input 直接给出，无需落盘重放。
fn config() -> ProptestConfig {
    let mut config = ProptestConfig::with_cases(256);
    config.failure_persistence = None;
    config
}

/// 行内容字符：允许任意非 CR/LF 字符（含中文、控制字符、等号等），
/// 只排除会改变分行语义的两个字符本身。
fn any_line() -> impl Strategy<Value = String> {
    collection::vec(
        any::<char>().prop_filter("排除 CR/LF", |c| *c != '\r' && *c != '\n'),
        0..16,
    )
    .prop_map(|chars| chars.into_iter().collect())
}
/// 生成无歧义的（行内容, 行结束符种子）组合：最后一段非空（「末尾空行」与
/// 「结尾终止符」在字节上不可区分），且排除「\r 分隔 + 空行 + \n 分隔」——
/// 该组合会拼接成一个 CRLF（单终止符，这是正确语义），留着会把正确合并当吞行。
/// 策略提到命名函数：proptest 语句糖的参数列表里出现闭包管道符会解析失败。
fn unambiguous_lines_and_seps() -> impl Strategy<Value = (Vec<String>, Vec<u8>)> {
    (
        collection::vec(any_line(), 1..12).prop_filter("最后一段非空", |v| {
            v.last().is_some_and(|l| !l.is_empty())
        }),
        collection::vec(any::<u8>(), 12),
    )
        .prop_filter("排除跨空行合并歧义", |(lines, seps)| {
            (1..lines.len().saturating_sub(1)).all(|j| {
                !(seps[j % seps.len()] % 3 == 2
                    && lines[j].is_empty()
                    && seps[(j + 1) % seps.len()] % 3 == 1)
            })
        })
}

// 属性化回归（2026-09-11 CRLF 缺陷）：任意 \r\n / \n / \r 混排分隔下，
// 行内容与顺序必须原样保留，不得多出空行或吞行。
proptest! {
    #![proptest_config(config())]
    #[test]
    fn pump_splits_on_any_line_ending_combination(combined in unambiguous_lines_and_seps()) {
        let (lines, seps) = combined;
        let mut data = String::new();
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                data.push_str(match seps[index % seps.len()] % 3 { 0 => "\r\n", 1 => "\n", _ => "\r" });
            }
            data.push_str(line);
        }
        let (send, recv) = mpsc::sync_channel(1024);
        let handle = pump(std::io::Cursor::new(data.clone().into_bytes()), false, send);
        handle.join().unwrap();
        let mut seen = Vec::new();
        while let Ok(message) = recv.try_recv() {
            match message {
                PipeMessage::Line(err, text) => { assert!(!err); seen.push(text); }
                PipeMessage::Error(error) => panic!("合法 UTF-8 输入不应报错：{error}"),
            }
        }
        prop_assert_eq!(seen, lines, "输入：{:?}", data);
    }

    // 健壮性下界：任意字节序列（含非法 UTF-8、NUL、超长无换行）都不得让 pump panic。
    #[test]
    fn pump_never_panics_on_arbitrary_bytes(data in collection::vec(any::<u8>(), 0..4096)) {
        let (send, recv) = mpsc::sync_channel(1024);
        let handle = pump(std::io::Cursor::new(data.clone()), false, send);
        handle.join().unwrap(); // 线程内 panic 会在此暴露
        while recv.try_recv().is_ok() {}
    }
}

/// is_metadata_line：空行/普通错误行不是元数据；-slt 的 Path/Type/… 字段是元数据。
#[test]
fn is_metadata_line_classifies_common_lines() {
    assert!(!is_metadata_line(""));
    assert!(!is_metadata_line("   "));
    assert!(!is_metadata_line("ERROR: Cannot open the file as archive"));
    assert!(!is_metadata_line(
        "7-Zip [64] 23.01: Copyright (c) 1999-2023 Igor Pavlov"
    ));
    assert!(!is_metadata_line("foo = bar"), "非白名单键不得当成元数据");
    assert!(is_metadata_line("Path = archive.7z"));
    assert!(is_metadata_line("Type = 7z"));
    assert!(is_metadata_line("Physical Size = 12345"));
    assert!(is_metadata_line("Method = LZMA2:19"));
    assert!(
        is_metadata_line(" Path = leading-space-key"),
        "键两侧空白应被 trim"
    );
    // 超长行：只做键匹配，不得 panic，也不得把普通长行误判为元数据
    let long_meta = format!("Path = {}", "a".repeat(100_000));
    assert!(is_metadata_line(&long_meta));
    let long_plain = format!("{} = value", "x".repeat(10_000));
    assert!(!is_metadata_line(&long_plain));
}

/// summarize_failure：优先 stderr、过滤元数据、单行/总长截断、空输入返回空串。
#[test]
fn summarize_failure_prefers_stderr_and_truncates() {
    let mut stderr = VecDeque::new();
    let mut stdout = VecDeque::new();
    stdout.push_back("stdout only error".into());
    stderr.push_back("Path = x".into()); // 元数据必须被过滤
    stderr.push_back("ERROR: Cannot open file".into());
    let summary = summarize_failure(&stderr, &stdout);
    assert!(summary.contains("ERROR: Cannot open file"));
    assert!(
        !summary.contains("stdout only error"),
        "stderr 有可用行时不回退 stdout"
    );
    assert!(!summary.contains("Path ="), "元数据行不应进入用户可见摘要");

    // stderr 全是元数据时才回退 stdout
    let mut stderr = VecDeque::new();
    stderr.push_back("Type = 7z".into());
    let mut stdout = VecDeque::new();
    stdout.push_back("Open ERROR: invalid archive".into());
    let summary = summarize_failure(&stderr, &stdout);
    assert!(summary.contains("Open ERROR: invalid archive"));

    // 空输入
    assert_eq!(summarize_failure(&VecDeque::new(), &VecDeque::new()), "");

    // 总长截断：多行拼接超过 400 字符时截断并加省略号（单行已在 pick 阶段截到 240）
    let mut stderr = VecDeque::new();
    stderr.push_back("A".repeat(240));
    stderr.push_back("B".repeat(240));
    let summary = summarize_failure(&stderr, &VecDeque::new());
    assert_eq!(summary.chars().count(), 401, "400 字符 + 省略号");
    assert!(summary.ends_with('…'));

    // 单行截断到 240 字符
    let mut stderr = VecDeque::new();
    stderr.push_back("W".repeat(300));
    let summary = summarize_failure(&stderr, &VecDeque::new());
    assert_eq!(summary.chars().count(), 240);
}

/// pump：CRLF/LF 混排、无结尾换行、非 UTF-8 行的错误上报。
#[test]
fn pump_handles_crlf_lf_and_trailing_line() {
    let (send, recv) = mpsc::sync_channel(64);
    let data = b"line1\r\nline2\nline3".to_vec();
    let handle = pump(std::io::Cursor::new(data), false, send);
    handle.join().unwrap();
    let mut lines = Vec::new();
    while let Ok(message) = recv.try_recv() {
        match message {
            PipeMessage::Line(err, text) => {
                assert!(!err);
                lines.push(text);
            }
            PipeMessage::Error(error) => panic!("不应出现错误：{error}"),
        }
    }
    assert_eq!(lines, vec!["line1", "line2", "line3"]);
}

// 覆盖 X-08（无法解码的文件名必须报错，不得静默落盘）
#[test]
fn pump_reports_non_utf8_as_error() {
    let (send, recv) = mpsc::sync_channel(64);
    let data = vec![0xff, 0xfe, b'\n'];
    let handle = pump(std::io::Cursor::new(data), true, send);
    handle.join().unwrap();
    let mut saw_error = false;
    while let Ok(message) = recv.try_recv() {
        if let PipeMessage::Error(error) = message {
            assert!(error.contains("UTF-8"), "{error}");
            saw_error = true;
        }
    }
    assert!(saw_error, "非 UTF-8 行必须上报错误，不得静默丢弃");
}

/// read_all_capped：未超限完整读取；超限截断并标记；读错误传播。
#[test]
fn read_all_capped_truncates_and_reports_errors() {
    // 未超限
    let capture = read_all_capped(std::io::Cursor::new(b"hello".to_vec()), 64);
    assert_eq!(capture.data, b"hello");
    assert!(!capture.truncated);
    assert!(capture.error.is_none());

    // 超限：只保留前 limit 字节并标记 truncated，继续 drain 不报错
    let capture = read_all_capped(std::io::Cursor::new(vec![b'x'; 100]), 10);
    assert_eq!(capture.data.len(), 10);
    assert!(capture.truncated);
    assert!(capture.error.is_none());

    // 恰好等于 limit：不算截断
    let capture = read_all_capped(std::io::Cursor::new(vec![b'y'; 10]), 10);
    assert_eq!(capture.data.len(), 10);
    assert!(!capture.truncated);

    // 读错误必须记录，不得吞掉
    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("模拟读错误"))
        }
    }
    let capture = read_all_capped(FailingReader, 64);
    assert!(capture
        .error
        .as_deref()
        .is_some_and(|e| e.contains("模拟读错误")));
    assert!(capture.data.is_empty());
}

/// 只按文件名首段分类已知程序；自定义/私有程序名必须落到 "other"，不得把
/// 用户路径或程序名原样写进诊断。大小写不敏感是表格契约本身。
#[test]
fn subprocess_summary_keeps_only_safe_git_subcommands() {
    let mut fetch = Command::new("git.exe");
    fetch.args([
        "-c",
        "credential.interactive=false",
        "fetch",
        "https://user:secret@example.test/repo",
    ]);
    assert_eq!(super::capture::subcommand(&fetch), Some("fetch"));

    let mut remote = Command::new("git");
    remote.args([
        "-c",
        "remote.cache.url=https://user:secret@example.test/repo",
        "remote",
        "--verbose",
    ]);
    assert_eq!(super::capture::subcommand(&remote), Some("remote"));

    let mut bare = Command::new("git");
    bare.arg("https://user:secret@example.test/repo");
    assert_eq!(super::capture::subcommand(&bare), None);

    let mut other = Command::new("7z.exe");
    other.args(["x", "archive.7z"]);
    assert_eq!(super::capture::subcommand(&other), None);
}

#[test]
fn executable_kind_classifies_known_programs_and_hides_others() {
    for (program, kind) in [
        ("git", "git"),
        ("git.exe", "git"),
        ("GIT.EXE", "git"),
        ("7z", "7zip"),
        ("7z.exe", "7zip"),
        ("powershell.exe", "powershell"),
        ("pandoc.exe", "pandoc"),
        ("cmd.exe", "cmd"),
        ("powershell", "other"),
        ("pwsh.exe", "other"),
    ] {
        assert_eq!(executable_kind(&Command::new(program)), kind, "{program}");
    }
    assert_eq!(executable_kind(&Command::new("C:/tools/7z.exe")), "7zip");
    let secret = executable_kind(&Command::new("/tmp/private-secret-tool.bin"));
    assert_eq!(secret, "other");
    assert!(!secret.contains("private"));
}

/// 截断提示四组合：无流截断无提示；单流/双流截断必须点名对应流，
/// 调用方据此拒绝把半截输出当完整结果。
#[test]
fn capture_truncation_note_names_only_truncated_streams() {
    assert!(capture_truncation_note(false, false).is_none());
    let stdout_only = capture_truncation_note(true, false).unwrap();
    assert!(stdout_only.contains("stdout"), "{stdout_only}");
    assert!(!stdout_only.contains("stderr"), "{stdout_only}");
    let stderr_only = capture_truncation_note(false, true).unwrap();
    assert!(stderr_only.contains("stderr"), "{stderr_only}");
    assert!(!stderr_only.contains("stdout"), "{stderr_only}");
    let both = capture_truncation_note(true, true).unwrap();
    assert!(both.contains("stdout 与 stderr"), "{both}");
}
#[cfg(any(windows, unix))]
#[test]
fn public_capture_preserves_native_exit_and_reports_only_incomplete_stream() {
    use std::process::ExitStatus;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;

    #[cfg(unix)]
    let status = ExitStatus::from_raw(7 << 8);
    #[cfg(windows)]
    let status = ExitStatus::from_raw(7);

    let output = CapturedOutput::from(CapturedCore {
        status,
        stdout: b"complete".to_vec(),
        stderr: b"part".to_vec(),
        stdout_truncated: false,
        stderr_truncated: true,
    });
    assert!(!ChildStatus::is_success(&output.status));
    assert_eq!(ChildStatus::exit_code(&output.status), Some(7));
    assert_eq!(output.stdout, b"complete");
    assert_eq!(output.stderr, b"part");
    assert!(output.stderr_truncated && !output.stdout_truncated);
    let note = output.truncation_note().unwrap();
    assert!(note.contains("stderr") && !note.contains("stdout"), "{note}");
}


/// summarize_failure 补充契约：空白行过滤与两侧 trim、Windows 扩展路径前缀
/// 剥离、多字节字符按字符数（非字节数）截断且不切碎 UTF-8 边界。
#[test]
fn summarize_failure_trims_filters_prefix_and_truncates_by_chars() {
    let stderr: VecDeque<String> = ["  ", "  ERROR: x  "]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(summarize_failure(&stderr, &VecDeque::new()), "ERROR: x");

    let prefix: String = ['\\', '\\', '?', '\\'].iter().collect();
    let path_line = format!("{prefix}C:\\bad.zip: cannot open");
    let stderr: VecDeque<String> = [path_line].into_iter().collect();
    let summary = summarize_failure(&stderr, &VecDeque::new());
    assert!(!summary.contains(&prefix), "{summary}");
    assert!(summary.contains("C:\\bad.zip: cannot open"), "{summary}");

    let stderr: VecDeque<String> = ["界".repeat(300)].into_iter().collect();
    let summary = summarize_failure(&stderr, &VecDeque::new());
    assert_eq!(summary.chars().count(), 240);
    assert_eq!(summary.len(), 240 * 3, "按字符截断，字节数随字符宽度增长");

    let stderr: VecDeque<String> = ["界".repeat(240), "界".repeat(240)].into_iter().collect();
    let summary = summarize_failure(&stderr, &VecDeque::new());
    assert_eq!(summary.chars().count(), 401);
    assert!(summary.ends_with('…'));
}

/// is_metadata_line 只认精确大写键：无分隔符、空键与大小写变体都不是元数据，
/// 否则普通错误行会被摘要静默过滤掉。
#[test]
fn is_metadata_line_requires_exact_whitelisted_key() {
    assert!(!is_metadata_line("no separator here"));
    assert!(!is_metadata_line("= value"));
    assert!(!is_metadata_line("PATH = x"));
    assert!(!is_metadata_line("path = x"));
    assert!(is_metadata_line("Offset = 123"));
}

/// 分块 reader：每次只产出至多 `max_chunk` 字节，用于跨读边界的分行语义。
struct ChunkedReader {
    data: Vec<u8>,
    pos: usize,
    max_chunk: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = self
            .max_chunk
            .min(buf.len())
            .min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

struct ImmediateFailReader;

impl Read for ImmediateFailReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("模拟读错误"))
    }
}

/// 先产出一段数据、再读失败的 reader：已读前缀必须保留，错误必须上报，
/// 而不是整流丢弃或静默当完整输出。
struct DataThenErrorReader {
    sent: bool,
}

impl Read for DataThenErrorReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.sent {
            return Err(io::Error::other("模拟尾读错误"));
        }
        self.sent = true;
        let n = 3.min(buf.len());
        buf[..n].copy_from_slice(&b"abc"[..n]);
        Ok(n)
    }
}

/// 计数 reader：记录实际被排空的字节总数，验证超限后仍持续 drain 到 EOF。
struct CountingReader {
    remaining: usize,
    produced: Arc<AtomicUsize>,
}

impl Read for CountingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = 7usize.min(buf.len()).min(self.remaining);
        buf[..n].fill(b'x');
        self.remaining -= n;
        self.produced.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}

fn pump_collect<R: Read + Send + 'static>(reader: R, err: bool) -> Vec<PipeMessage> {
    let (send, recv) = mpsc::sync_channel(128);
    pump(reader, err, send).join().unwrap();
    let mut messages = Vec::new();
    while let Ok(message) = recv.try_recv() {
        messages.push(message);
    }
    messages
}

fn pump_lines(messages: Vec<PipeMessage>) -> Vec<(bool, String)> {
    messages
        .into_iter()
        .map(|message| match message {
            PipeMessage::Line(err, text) => (err, text),
            PipeMessage::Error(error) => panic!("unexpected pipe error: {error}"),
        })
        .collect()
}

/// CRLF 被切在两次底层 read 之间时，紧跟的 LF 必须被吃掉，
/// 不能多出空行；单独 CR 结尾同样正确分行。
#[test]
fn pump_handles_crlf_split_across_read_chunks() {
    let reader = ChunkedReader {
        data: b"a\r\nb\rc\n".to_vec(),
        pos: 0,
        max_chunk: 2,
    };
    let lines = pump_lines(pump_collect(reader, false));
    assert_eq!(
        lines,
        vec![
            (false, "a".to_string()),
            (false, "b".to_string()),
            (false, "c".to_string())
        ]
    );
}

#[test]
fn pump_edge_inputs_do_not_invent_or_swallow_lines() {
    // 空输入：零消息。
    assert!(pump_collect(io::Cursor::new(Vec::new()), false).is_empty());
    // 只有一个终止符：恰好一行空行（行存在性不被吞）。
    let lines = pump_lines(pump_collect(io::Cursor::new(b"\n".to_vec()), false));
    assert_eq!(lines, vec![(false, String::new())]);
    // 末尾 CR（无后续 LF、EOF）：条件行必须收尾发出。
    let lines = pump_lines(pump_collect(io::Cursor::new(b"tail\r".to_vec()), true));
    assert_eq!(lines, vec![(true, "tail".to_string())]);
    // 非 UTF-8 且无终止符、EOF 收尾：同样必须报错，不得静默落盘。
    let messages = pump_collect(io::Cursor::new(vec![0xff]), false);
    assert!(
        messages
            .iter()
            .any(|m| matches!(m, PipeMessage::Error(e) if e.contains("UTF-8"))),
        "{messages:?}"
    );
}

/// 超长无换行行（>64 KiB）必须以错误收场且不发出半截行；底层读错误同样
/// 原样上报而非静默结束。接收端先关闭时 pump 应自行收尾、不 panic。
#[test]
fn pump_rejects_overlong_line_and_reports_read_errors() {
    let messages = pump_collect(io::Cursor::new(vec![b'x'; 70_000]), false);
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        matches!(&messages[0], PipeMessage::Error(e) if e.contains("64 KiB")),
        "{messages:?}"
    );

    let messages = pump_collect(ImmediateFailReader, false);
    assert!(
        messages
            .iter()
            .any(|m| matches!(m, PipeMessage::Error(e) if e.contains("模拟读错误"))),
        "{messages:?}"
    );

    let (send, recv) = mpsc::sync_channel(4);
    drop(recv);
    pump(io::Cursor::new(b"x\ny\nz\n".to_vec()), false, send)
        .join()
        .unwrap();
}

/// read_all_capped_ext 的 exceeded 信号只在真正越过上限时置位；
/// 超限后仍排空到 EOF（CountingReader 总量），前缀数据保留，尾读错误保留
/// 已读字节并上报错误；limit=0 时空存储但仍标记截断。
#[test]
fn read_all_capped_ext_signals_exceed_and_drains_to_eof() {
    let exceeded = AtomicBool::new(false);
    let capture = read_all_capped_ext(io::Cursor::new(vec![b'x'; 100]), 10, Some(&exceeded));
    assert!(exceeded.load(Ordering::Relaxed));
    assert!(capture.truncated && capture.error.is_none());
    assert_eq!(capture.data.len(), 10);

    let exceeded = AtomicBool::new(false);
    let capture = read_all_capped_ext(io::Cursor::new(vec![b'y'; 10]), 10, Some(&exceeded));
    assert!(!exceeded.load(Ordering::Relaxed));
    assert!(!capture.truncated);

    let produced = Arc::new(AtomicUsize::new(0));
    let reader = CountingReader {
        remaining: 100,
        produced: produced.clone(),
    };
    let capture = read_all_capped(reader, 10);
    assert!(capture.truncated);
    assert_eq!(capture.data.len(), 10);
    assert_eq!(
        produced.load(Ordering::Relaxed),
        100,
        "超限后必须 drain 到 EOF"
    );

    let capture = read_all_capped(DataThenErrorReader { sent: false }, 64);
    assert_eq!(capture.data, b"abc");
    assert!(!capture.truncated);
    assert!(capture
        .error
        .as_deref()
        .is_some_and(|e| e.contains("模拟尾读错误")));

    let capture = read_all_capped(io::Cursor::new(b"hi".to_vec()), 0);
    assert!(capture.data.is_empty() && capture.truncated && capture.error.is_none());
}

/// join_with_deadline 三态：已完成取回值；阻塞线程在宽限内放弃（返回 None
/// 且不无限等）；线程 panic 同样返回 None 而非传播 panic。
#[test]
fn join_with_deadline_returns_value_abandons_blocked_and_swallows_panic() {
    let value = join_with_deadline(std::thread::spawn(|| 42), Duration::from_secs(5));
    assert_eq!(value, Some(42));

    let (sender, receiver) = mpsc::channel::<()>();
    let blocked = std::thread::spawn(move || {
        let _ = receiver.recv();
        7
    });
    let started = Instant::now();
    let value = join_with_deadline(blocked, Duration::from_millis(20));
    assert_eq!(value, None);
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(sender);

    let panicked = std::thread::spawn(|| panic!("模拟收尾线程 panic"));
    assert_eq!(join_with_deadline(panicked, Duration::from_secs(5)), None);
}

// ---------- 进程边界替身（内存 FakeChild / FakeGuard） ----------

const TEST_DRAIN_GRACE: Duration = Duration::from_millis(250);
const SENTINEL_PROGRAM: &str = "unlaunchable\0program.exe";

#[derive(Clone, Debug)]
struct FakeStatus {
    success: bool,
    code: Option<i32>,
}

impl ChildStatus for FakeStatus {
    fn is_success(&self) -> bool {
        self.success
    }
    fn exit_code(&self) -> Option<i32> {
        self.code
    }
}

#[derive(Default)]
struct FakeShared {
    events: Mutex<Vec<&'static str>>,
    kill_calls: AtomicUsize,
    wait_calls: AtomicUsize,
    try_wait_calls: AtomicUsize,
}

impl FakeShared {
    fn event(&self, name: &'static str) {
        self.events.lock().unwrap().push(name);
    }
    fn snapshot(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
    fn assert_before(&self, before: &str, after: &str) {
        let events = self.snapshot();
        let at = |name: &str| {
            events
                .iter()
                .position(|e| *e == name)
                .unwrap_or_else(|| panic!("缺少事件 {name}：{events:?}"))
        };
        assert!(
            at(before) < at(after),
            "事件顺序应为 {before} 先于 {after}：{events:?}"
        );
    }
}

struct FakeChild {
    shared: Arc<FakeShared>,
    stdout: Option<Box<dyn Read + Send>>,
    stderr: Option<Box<dyn Read + Send>>,
    stdin: Option<Box<dyn Write + Send>>,
    status: FakeStatus,
    finish_on_try_wait: usize,
    try_wait_error_on: Option<usize>,
    kill_error: bool,
    wait_error: bool,
    on_try_wait: Option<Box<dyn FnMut() + Send>>,
}

impl FakeChild {
    fn new(shared: Arc<FakeShared>, stdout: Vec<u8>, stderr: Vec<u8>) -> Self {
        Self {
            shared,
            stdout: Some(Box::new(io::Cursor::new(stdout))),
            stderr: Some(Box::new(io::Cursor::new(stderr))),
            stdin: None,
            status: FakeStatus {
                success: true,
                code: Some(0),
            },
            finish_on_try_wait: 1,
            try_wait_error_on: None,
            kill_error: false,
            wait_error: false,
            on_try_wait: None,
        }
    }
}

impl ChildProcess for FakeChild {
    type Status = FakeStatus;
    type Stdout = Box<dyn Read + Send>;
    type Stderr = Box<dyn Read + Send>;
    type Stdin = Box<dyn Write + Send>;

    fn id(&self) -> u32 {
        4242
    }
    fn kill(&mut self) -> io::Result<()> {
        self.shared.event("kill");
        self.shared.kill_calls.fetch_add(1, Ordering::SeqCst);
        if self.kill_error {
            Err(io::Error::other("模拟 kill 失败"))
        } else {
            Ok(())
        }
    }
    fn wait(&mut self) -> io::Result<Self::Status> {
        self.shared.event("wait");
        self.shared.wait_calls.fetch_add(1, Ordering::SeqCst);
        if self.wait_error {
            Err(io::Error::other("模拟 wait 失败"))
        } else {
            Ok(self.status.clone())
        }
    }
    fn try_wait(&mut self) -> io::Result<Option<Self::Status>> {
        self.shared.event("try_wait");
        if let Some(hook) = self.on_try_wait.as_mut() {
            hook();
        }
        let calls = self.shared.try_wait_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.try_wait_error_on == Some(calls) {
            return Err(io::Error::other("模拟 try_wait 失败"));
        }
        if calls >= self.finish_on_try_wait {
            Ok(Some(self.status.clone()))
        } else {
            Ok(None)
        }
    }
    fn take_stdout(&mut self) -> Option<Self::Stdout> {
        self.shared.event("take_stdout");
        self.stdout.take()
    }
    fn take_stderr(&mut self) -> Option<Self::Stderr> {
        self.shared.event("take_stderr");
        self.stderr.take()
    }
    fn take_stdin(&mut self) -> Option<Self::Stdin> {
        self.shared.event("take_stdin");
        self.stdin.take()
    }
}

struct FakeGuard {
    shared: Arc<FakeShared>,
    on_drop: Option<Box<dyn FnMut() + Send>>,
}

impl FakeGuard {
    fn new(shared: Arc<FakeShared>) -> Self {
        Self {
            shared,
            on_drop: None,
        }
    }
}

impl Drop for FakeGuard {
    fn drop(&mut self) {
        self.shared.event("guard_drop");
        if let Some(hook) = self.on_drop.as_mut() {
            hook();
        }
    }
}

struct RecordingWriter {
    sink: Arc<Mutex<Vec<u8>>>,
    fail: bool,
}

impl Write for RecordingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "模拟输入管道关闭",
            ));
        }
        self.sink.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 阻塞 reader：release 置位前每次 read 都短睡等待；置位后返回 EOF。
/// 用于排空放弃、空闲超时与根退出释放守卫等时序场景。
struct BlockingReader {
    released: Arc<AtomicBool>,
}

impl Read for BlockingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        while !self.released.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(0)
    }
}

fn spawn_once(
    child: FakeChild,
    shared: Arc<FakeShared>,
) -> impl FnOnce() -> anyhow::Result<FakeChild> {
    move || {
        shared.event("spawn");
        Ok(child)
    }
}

fn recording_attach(
    shared: Arc<FakeShared>,
) -> impl FnMut(&mut FakeChild) -> anyhow::Result<FakeGuard> {
    move |_child: &mut FakeChild| {
        shared.event("attach");
        Ok(FakeGuard::new(shared.clone()))
    }
}

fn test_spec<'a>(
    cancel: Option<&'a CancelSource<'a>>,
    timeout: Option<Duration>,
) -> CaptureSpec<'a> {
    CaptureSpec {
        stdin_data: None,
        timeout,
        cancel,
        capture_limit: 1024,
        reject_truncation: false,
        drain_grace: TEST_DRAIN_GRACE,
        report: None,
    }
}

fn run_fake_capture(
    child: FakeChild,
    spec: CaptureSpec<'_>,
) -> anyhow::Result<super::capture::CapturedCore<FakeStatus>> {
    let shared = child.shared.clone();
    run_capture_core(
        spawn_once(child, shared.clone()),
        recording_attach(shared),
        spec,
    )
}

fn failed_status(code: i32) -> FakeStatus {
    FakeStatus {
        success: false,
        code: Some(code),
    }
}

// ---------- wait_child_with_deadline / reap 纯边界 ----------

#[test]
fn wait_child_polls_until_finish_and_propagates_status() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.status = failed_status(5);
    child.finish_on_try_wait = 3;
    let status = wait_child_with_deadline(&mut child, Duration::from_secs(5), None, None).unwrap();
    assert!(!status.is_success());
    assert_eq!(status.exit_code(), Some(5));
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 3);
}

/// 信号终止等“无退出码”状态必须原样透出：exit_code=None 且不成功。
#[test]
fn wait_child_propagates_codeless_failure_status() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.status = FakeStatus {
        success: false,
        code: None,
    };
    let status = wait_child_with_deadline(&mut child, Duration::from_secs(5), None, None).unwrap();
    assert!(!status.is_success());
    assert_eq!(status.exit_code(), None);
}

/// 两种取消来源（Atomic / Control）在预置取消时都必须先于第一次
/// try_wait 返回，等待循环不得碰子进程状态。
#[test]
fn wait_child_pre_cancelled_sources_never_poll() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    let flag = AtomicBool::new(true);
    let source = CancelSource::Atomic(&flag);
    let error = wait_child_with_deadline(&mut child, Duration::from_secs(5), Some(&source), None)
        .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 0);

    let control = Control::default();
    control.cancel();
    let source = CancelSource::Control(&control);
    let error = wait_child_with_deadline(&mut child, Duration::from_secs(5), Some(&source), None)
        .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 0);
}

/// 等待期间翻转取消：第一次 poll 后置位，下一轮检查即以取消错误返回，
/// 不得继续等到总超时。
#[test]
fn wait_child_cancel_during_poll_stops_promptly() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.finish_on_try_wait = usize::MAX;
    let flag = Arc::new(AtomicBool::new(false));
    let hook_flag = flag.clone();
    child.on_try_wait = Some(Box::new(move || hook_flag.store(true, Ordering::Relaxed)));
    let source = CancelSource::Atomic(&flag);
    let started = Instant::now();
    let error = wait_child_with_deadline(&mut child, Duration::from_secs(60), Some(&source), None)
        .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 1);
}

/// 输出超上限信号（exceeded）与总超时、try_wait 错误三条等待失败路径：
/// exceeded 预置时不 poll；零超时在第一次未退出 poll 后到期；状态查询
/// 错误原样透传。三者都不得伪装成功。
#[test]
fn wait_child_exceeded_timeout_and_poll_error_fail() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.finish_on_try_wait = usize::MAX;
    let exceeded = AtomicBool::new(true);
    let error = wait_child_with_deadline(&mut child, Duration::from_secs(5), None, Some(&exceeded))
        .unwrap_err();
    assert!(error.to_string().contains("捕获上限"), "{error}");
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 0);

    let error = wait_child_with_deadline(&mut child, Duration::ZERO, None, None).unwrap_err();
    assert!(error.to_string().contains("毫秒"), "{error}");
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 1);

    child.try_wait_error_on = Some(2);
    let error =
        wait_child_with_deadline(&mut child, Duration::from_secs(5), None, None).unwrap_err();
    assert!(error.to_string().contains("等待子进程状态失败"), "{error}");
    assert!(error.to_string().contains("模拟 try_wait 失败"), "{error}");
}

/// reap 成对不变量：无论 kill 是否失败都必须接着 wait；wait 失败被
/// 记录后吞掉（reap 本身不返回错误），但 kill 尝试不能被跳过。
#[test]
fn reap_always_waits_even_when_kill_or_wait_fails() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.kill_error = true;
    reap(&mut child);
    assert_eq!(shared.snapshot(), vec!["kill", "wait"]);

    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.wait_error = true;
    reap(&mut child);
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

// ---------- run_capture_core 替身流程 ----------

#[test]
fn capture_success_returns_both_streams_and_never_kills() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"hello".to_vec(), b"warn".to_vec());
    child.finish_on_try_wait = 2;
    let output = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap();
    assert!(output.status.is_success());
    assert_eq!(output.status.exit_code(), Some(0));
    assert_eq!(output.stdout, b"hello");
    assert_eq!(output.stderr, b"warn");
    assert!(!output.stdout_truncated && !output.stderr_truncated);
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        shared.wait_calls.load(Ordering::SeqCst),
        0,
        "成功路径由 try_wait 收尾"
    );
    assert!(shared.snapshot().contains(&"spawn"));
    assert!(shared.snapshot().contains(&"attach"));
    assert!(shared.snapshot().contains(&"guard_drop"));
}

/// 非零退出对捕获入口是正常结果透出（Ok + success=false），不是 Err；
/// 失败归因留给调用方，本层不得擅自改判或回收已退出的子进程。
#[test]
fn capture_nonzero_exit_is_returned_not_error() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"out".to_vec(), vec![]);
    child.status = failed_status(7);
    let output = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap();
    assert!(!output.status.is_success());
    assert_eq!(output.status.exit_code(), Some(7));
    assert_eq!(output.stdout, b"out");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 0);
}

/// 无总超时分支必须走 wait() 而非 try_wait 轮询，避免忙轮询且能取到状态。
#[test]
fn capture_without_timeout_waits_directly() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"done".to_vec(), vec![]);
    child.finish_on_try_wait = usize::MAX;
    let output = run_fake_capture(child, test_spec(None, None)).unwrap();
    assert_eq!(output.stdout, b"done");
    assert_eq!(shared.try_wait_calls.load(Ordering::SeqCst), 0);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// 预取消：spawn 闭包绝不能被调用（哨兵法等价验证经替身事件序列断言）。
#[test]
fn capture_pre_cancelled_never_spawns_or_attaches() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let flag = AtomicBool::new(true);
    let source = CancelSource::Atomic(&flag);
    let error = run_fake_capture(
        child,
        test_spec(Some(&source), Some(Duration::from_secs(5))),
    )
    .unwrap_err();
    assert!(error.to_string().contains("未启动子进程"), "{error}");
    let events = shared.snapshot();
    assert!(!events.contains(&"spawn"), "{events:?}");
    assert!(!events.contains(&"attach"), "{events:?}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 0);
}

/// 创建期间收到取消：不挂接守卫、不取管道，直接 reap 并返回取消错误。
#[test]
fn capture_cancel_during_spawn_reaps_without_attach_or_pipes() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let flag = Arc::new(AtomicBool::new(false));
    let source = CancelSource::Atomic(&flag);
    let spawn_flag = flag.clone();
    let spawn = move || {
        spawn_flag.store(true, Ordering::Relaxed);
        Ok(child)
    };
    let error = run_capture_core(
        spawn,
        recording_attach(shared.clone()),
        test_spec(Some(&source), Some(Duration::from_secs(5))),
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    let events = shared.snapshot();
    assert!(!events.contains(&"attach"), "{events:?}");
    assert!(!events.contains(&"take_stdout"), "{events:?}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
    shared.assert_before("kill", "wait");
}

/// 挂接失败：错误原样透传，挂接点自身的回收契约（先 reap）被执行，
/// 核心不得在失败后继续取管道或等待。
#[test]
fn capture_attach_failure_propagates_after_attach_reap() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let attach = |child: &mut FakeChild| -> anyhow::Result<FakeGuard> {
        reap(child);
        Err(anyhow!("模拟挂接失败"))
    };
    let error = run_capture_core(
        spawn_once(child, shared.clone()),
        attach,
        test_spec(None, Some(Duration::from_secs(5))),
    )
    .unwrap_err();
    assert!(error.to_string().contains("模拟挂接失败"), "{error}");
    let events = shared.snapshot();
    assert!(!events.contains(&"take_stdout"), "{events:?}");
    assert!(!events.contains(&"guard_drop"), "{events:?}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// 恢复期间收到取消：守卫必须先释放（关进程树）再 reap 根进程，
/// 且不得启动任何管道线程。
#[test]
fn capture_cancel_after_resume_drops_guard_before_reap() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let flag = Arc::new(AtomicBool::new(false));
    let source = CancelSource::Atomic(&flag);
    let attach_flag = flag.clone();
    let attach_shared = shared.clone();
    let attach = move |_child: &mut FakeChild| -> anyhow::Result<FakeGuard> {
        attach_flag.store(true, Ordering::Relaxed);
        attach_shared.event("attach");
        Ok(FakeGuard::new(attach_shared.clone()))
    };
    let error = run_capture_core(
        spawn_once(child, shared.clone()),
        attach,
        test_spec(Some(&source), Some(Duration::from_secs(5))),
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    let events = shared.snapshot();
    assert!(!events.contains(&"take_stdout"), "{events:?}");
    shared.assert_before("guard_drop", "kill");
    shared.assert_before("kill", "wait");
}

/// 管道装配失败（任一流缺失）必须 reap 已创建的子进程并以缺失流报错，
/// 不得把未回收的进程留在原地继续。
#[test]
fn capture_missing_pipe_reaps_and_bails() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = None;
    let error = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap_err();
    assert!(error.to_string().contains("缺少 stdout"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);

    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"x".to_vec(), vec![]);
    child.stderr = None;
    let error = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap_err();
    assert!(error.to_string().contains("缺少 stderr"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// 有 stdin 数据但缺少输入管道：保持无写入继续执行并返回正常输出，
/// 不能因为装配缺口误判整条命令失败。
#[test]
fn capture_missing_stdin_pipe_still_succeeds() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), b"hello".to_vec(), vec![]);
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.stdin_data = Some(b"input");
    let output = run_fake_capture(child, spec).unwrap();
    assert_eq!(output.stdout, b"hello");
}

/// stdin 全量写入替身管道：字节必须原样（含 NUL）送达，写入线程在
/// 核心返回前被收尾（join 宽限内完成），调用方读到完整写入结果。
#[test]
fn capture_stdin_bytes_reach_writer_before_return() {
    let shared = Arc::new(FakeShared::default());
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut child = FakeChild::new(shared.clone(), b"ok".to_vec(), vec![]);
    child.stdin = Some(Box::new(RecordingWriter {
        sink: sink.clone(),
        fail: false,
    }));
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.stdin_data = Some(b"payload\0bytes");
    let output = run_fake_capture(child, spec).unwrap();
    assert_eq!(output.stdout, b"ok");
    assert_eq!(sink.lock().unwrap().as_slice(), b"payload\0bytes");
}

/// stdin 写入失败的归因规则：子进程成功时多为提前关 stdin（EPIPE），
/// 忽略并返回成功结果；子进程失败时写入错误必须上报为失败原因之一，
/// 不得被退出码掩盖。
#[test]
fn capture_stdin_failure_ignored_on_success_reported_on_failure() {
    let shared = Arc::new(FakeShared::default());
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut child = FakeChild::new(shared.clone(), b"ok".to_vec(), vec![]);
    child.stdin = Some(Box::new(RecordingWriter {
        sink: sink.clone(),
        fail: true,
    }));
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.stdin_data = Some(b"data");
    let output = run_fake_capture(child, spec).unwrap();
    assert_eq!(output.stdout, b"ok");

    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.status = failed_status(3);
    child.stdin = Some(Box::new(RecordingWriter { sink, fail: true }));
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.stdin_data = Some(b"data");
    let error = run_fake_capture(child, spec).unwrap_err();
    assert!(
        error.to_string().contains("向子进程写入 stdin 失败"),
        "{error}"
    );
    assert!(error.to_string().contains("模拟输入管道关闭"), "{error}");
}

/// 双流独立限读：超限流只留上限字节并标 truncated，另一流完整保留；
/// 截断提示只点名真正截断的流。
#[test]
fn capture_truncates_each_stream_independently() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![b'x'; 100], b"short".to_vec());
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.capture_limit = 10;
    let output = run_fake_capture(child, spec).unwrap();
    assert_eq!(output.stdout, vec![b'x'; 10]);
    assert_eq!(output.stderr, b"short");
    assert!(output.stdout_truncated && !output.stderr_truncated);
    let note = capture_truncation_note(output.stdout_truncated, output.stderr_truncated).unwrap();
    assert!(
        note.contains("stdout") && !note.contains("stderr"),
        "{note}"
    );

    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![b'x'; 20], vec![b'y'; 20]);
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.capture_limit = 10;
    let output = run_fake_capture(child, spec).unwrap();
    assert!(output.stdout_truncated && output.stderr_truncated);
    assert_eq!(output.stdout.len(), 10);
    assert_eq!(output.stderr.len(), 10);
}

/// reject_truncation 的判型入口语义：截断输出必须整体失败，
/// 绝不以 Ok 把半截结果交回调用方误当完整数据解析。
#[test]
fn capture_reject_truncation_fails_instead_of_partial_ok() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![b'x'; 100], vec![]);
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.capture_limit = 10;
    spec.reject_truncation = true;
    let error = run_fake_capture(child, spec).unwrap_err();
    assert!(error.to_string().contains("捕获上限"), "{error}");
}

/// 任一流读错误都必须整体失败（上抛原始错误文本），另一流已读到的
/// 数据不得被当作完整结果返回。
#[test]
fn capture_read_errors_fail_whole_result() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], b"e".to_vec());
    child.stdout = Some(Box::new(ImmediateFailReader));
    let error = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap_err();
    assert!(
        error.to_string().contains("读取子进程 stdout 失败"),
        "{error}"
    );
    assert!(error.to_string().contains("模拟读错误"), "{error}");

    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"o".to_vec(), vec![]);
    child.stderr = Some(Box::new(ImmediateFailReader));
    let error = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap_err();
    assert!(
        error.to_string().contains("读取子进程 stderr 失败"),
        "{error}"
    );
}

/// 总超时：等待失败先释放守卫、再 kill+wait 根进程，错误说明超时，
/// 且必须在远小于命令自身时长的界内返回。
#[test]
fn capture_timeout_releases_guard_then_reaps() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.finish_on_try_wait = usize::MAX;
    let started = Instant::now();
    let error =
        run_fake_capture(child, test_spec(None, Some(Duration::from_millis(30)))).unwrap_err();
    assert!(error.to_string().contains("超时"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    shared.assert_before("guard_drop", "kill");
    shared.assert_before("kill", "wait");
}

/// 等待期间取消：与超时同终态（释放守卫再回收），错误必须是取消而非超时，
/// 且在取消置位后尽快返回。
#[test]
fn capture_cancel_during_wait_releases_guard_then_reaps() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.finish_on_try_wait = usize::MAX;
    let flag = Arc::new(AtomicBool::new(false));
    let hook_flag = flag.clone();
    child.on_try_wait = Some(Box::new(move || hook_flag.store(true, Ordering::Relaxed)));
    let source = CancelSource::Atomic(&flag);
    let started = Instant::now();
    let error = run_fake_capture(
        child,
        test_spec(Some(&source), Some(Duration::from_secs(60))),
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    shared.assert_before("guard_drop", "kill");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
}

/// 判型等待期间输出越上限：exceeded 信号必须中断等待并回收进程树，
/// 错误点名捕获上限，不得等命令自然结束后再交半截数据。
#[test]
fn capture_exceeded_during_wait_reaps_tree_on_either_stream() {
    for (stdout, stderr) in [(vec![b'x'; 65], vec![]), (vec![], vec![b'y'; 65])] {
        let shared = Arc::new(FakeShared::default());
        let mut child = FakeChild::new(shared.clone(), stdout, stderr);
        child.finish_on_try_wait = usize::MAX;
        let mut spec = test_spec(None, Some(Duration::from_secs(1)));
        spec.capture_limit = 64;
        spec.reject_truncation = true;
        let error = run_fake_capture(child, spec).unwrap_err();
        assert!(error.to_string().contains("捕获上限"), "{error}");
        shared.assert_before("guard_drop", "kill");
        shared.assert_before("kill", "wait");
    }
}

/// 子进程已退出但某流管道永不 EOF（后代持写端）：宽限内放弃读线程，
/// 该流以“截断 + 空数据”如实标记，另一流完整返回——不把放弃伪装成完整。
#[test]
fn capture_drain_abandoned_marks_stream_truncated() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], b"err!".to_vec());
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let output = run_fake_capture(child, test_spec(None, Some(Duration::from_secs(5)))).unwrap();
    assert!(output.stdout_truncated, "被放弃的流必须标记截断");
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"err!");
    assert!(!output.stderr_truncated);
    released.store(true, Ordering::Relaxed);
}

/// 排空被放弃且为判型入口（reject）：同样必须整体失败而不是 Ok。
#[test]
fn capture_drain_abandoned_reject_fails() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let mut spec = test_spec(None, Some(Duration::from_secs(5)));
    spec.reject_truncation = true;
    let error = run_fake_capture(child, spec).unwrap_err();
    assert!(error.to_string().contains("拒绝解析"), "{error}");
    released.store(true, Ordering::Relaxed);
}

// ---------- run_stream_core 替身流程 ----------

fn run_fake_stream(
    child: FakeChild,
    control: &Control,
    idle_timeout: Duration,
    line: impl FnMut(bool, &str) -> anyhow::Result<()>,
    tick: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let shared = child.shared.clone();
    run_stream_core(
        spawn_once(child, shared.clone()),
        recording_attach(shared),
        control,
        idle_timeout,
        TEST_DRAIN_GRACE,
        line,
        tick,
    )
}

/// 成功流：双管道行都回调（含 stderr 标记与无终止符尾行），空回报不触发
/// line 回调的断言以收集集合为准；终态不 kill，守卫在收尾释放。
#[test]
fn stream_success_streams_both_pipes_without_reap() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(
        shared.clone(),
        b"one\r\ntwo\nthree".to_vec(),
        b"warn\n".to_vec(),
    );
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        move |err, text| {
            sink.lock().unwrap().push((err, text.to_string()));
            Ok(())
        },
        || Ok(()),
    )
    .unwrap();
    let lines = lines.lock().unwrap();
    for expected in [
        (false, "one".to_string()),
        (false, "two".to_string()),
        (false, "three".to_string()),
        (true, "warn".to_string()),
    ] {
        assert!(lines.contains(&expected), "缺少行 {expected:?}：{lines:?}");
    }
    drop(lines);
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 0);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 0);
    assert!(shared.snapshot().contains(&"guard_drop"));
}

/// 非零退出：错误消息含退出码与 stderr 摘要（元数据行被滤、stdout 不回退），
/// 且失败终态必须回收子进程（kill+wait 各一次）。
#[test]
fn stream_nonzero_exit_summarizes_stderr_and_reaps() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(
        shared.clone(),
        b"Path = x\nstdout fallback line\n".to_vec(),
        b"ERROR: broken archive\nType = 7z\n".to_vec(),
    );
    child.status = failed_status(7);
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("7-Zip 退出码 7"), "{message}");
    assert!(message.contains("ERROR: broken archive"), "{message}");
    assert!(!message.contains("Path ="), "{message}");
    assert!(!message.contains("stdout fallback"), "{message}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// 非零退出且无可用错误行：消息必须明确说明无可读错误行与退出码，
/// 调用方据此提示压缩包可能损坏，而不是空白错误。
#[test]
fn stream_nonzero_without_error_lines_explains_empty_summary() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.status = failed_status(2);
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("退出码 2"), "{error}");
    assert!(
        error.to_string().contains("没有输出可读的错误行"),
        "{error}"
    );
}

/// 失败摘要尾部窗口只保留最近 12 行：更早行不得出现在错误消息里，
/// 最近行必须在（窗口滑动与 pop_front 契约）。
#[test]
fn stream_failure_summary_keeps_only_last_12_lines() {
    let shared = Arc::new(FakeShared::default());
    let stderr: Vec<u8> = (0..15)
        .map(|i| format!("e{i:02}\n"))
        .collect::<String>()
        .into_bytes();
    let mut child = FakeChild::new(shared.clone(), vec![], stderr);
    child.status = failed_status(9);
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("e14"), "{message}");
    assert!(message.contains("e03"), "{message}");
    assert!(!message.contains("e02"), "{message}");
    assert!(!message.contains("e00"), "{message}");
}

/// line 回调失败：原始回调错误透传为终态错误，子进程被回收。
#[test]
fn stream_line_callback_error_propagates_and_reaps() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), b"boom\n".to_vec(), vec![]);
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Err(anyhow!("模拟行回调失败")),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("模拟行回调失败"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// tick 回调失败：错误透传且回收，不吞成继续运行。
#[test]
fn stream_tick_callback_error_propagates_and_reaps() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Err(anyhow!("模拟 tick 失败")),
    )
    .unwrap_err();
    assert!(error.to_string().contains("模拟 tick 失败"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    released.store(true, Ordering::Relaxed);
}

/// 连续无输出超过空闲上限：以无输出错误终态并回收，且在上限附近尽快
/// 返回（不得等总时长或永久阻塞在管道上）。
#[test]
fn stream_idle_timeout_reaps_silent_child() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    child.stderr = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let started = Instant::now();
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_millis(200),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("无输出"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    released.store(true, Ordering::Relaxed);
}

/// 运行期取消（经 tick 钩子置位）：以取消错误终态回收，
/// 不得被空闲超时或管道静默掩盖成其它错误。
#[test]
fn stream_cancel_during_silence_reaps_with_cancel_error() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let control = Arc::new(Control::default());
    let tick_control = control.clone();
    let error = run_fake_stream(
        child,
        &control,
        Duration::from_secs(30),
        |_, _| Ok(()),
        move || {
            tick_control.cancel();
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    released.store(true, Ordering::Relaxed);
}

/// 预取消：checkpoint 在 spawn 之前失败，spawn/attach/回调都不发生。
#[test]
fn stream_pre_cancelled_never_spawns_or_callbacks() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let control = Control::default();
    control.cancel();
    let called = Arc::new(AtomicUsize::new(0));
    let line_called = called.clone();
    let tick_called = called.clone();
    let error = run_fake_stream(
        child,
        &control,
        Duration::from_secs(5),
        move |_, _| {
            line_called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        move || {
            tick_called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert_eq!(called.load(Ordering::SeqCst), 0);
    let events = shared.snapshot();
    assert!(!events.contains(&"spawn"), "{events:?}");
    assert!(!events.contains(&"attach"), "{events:?}");
}

/// spawn 后检查点取消：不挂接守卫、不启动泵线程，直接 reap 返回取消错误。
#[test]
fn stream_cancel_after_spawn_reaps_without_attach() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], vec![]);
    let control = Arc::new(Control::default());
    let spawn_control = control.clone();
    let spawn_shared = shared.clone();
    let spawn = move || {
        spawn_shared.event("spawn");
        spawn_control.cancel();
        Ok(child)
    };
    let error = run_stream_core(
        spawn,
        recording_attach(shared.clone()),
        &control,
        Duration::from_secs(5),
        TEST_DRAIN_GRACE,
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    let events = shared.snapshot();
    assert!(events.contains(&"spawn"), "{events:?}");
    assert!(!events.contains(&"attach"), "{events:?}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.wait_calls.load(Ordering::SeqCst), 1);
}

/// 管道错误消息（读失败 / 非 UTF-8）必须终止流式运行并透传为错误，
/// 不得静默当作正常 EOF 成功收尾。
#[test]
fn stream_pipe_errors_fail_instead_of_success() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(ImmediateFailReader));
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("模拟读错误"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);

    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![0xff, b'\n'], vec![]);
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("UTF-8"), "{error}");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
}

/// 流式管道装配失败：先释放守卫再 reap，错误点名缺失流。
#[test]
fn stream_missing_pipe_releases_guard_then_reaps() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = None;
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("缺少 stdout"), "{error}");
    shared.assert_before("guard_drop", "kill");

    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), b"x\n".to_vec(), vec![]);
    child.stderr = None;
    let error = run_fake_stream(
        child,
        &Control::default(),
        Duration::from_secs(5),
        |_, _| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("缺少 stderr"), "{error}");
    shared.assert_before("guard_drop", "kill");
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 1);
}

/// Windows 根退出释放（tick 分支轮询到根已退 → 释放守卫）：
/// 守卫 drop 必须发生在管道排空之前；替身守卫在 drop 时放开阻塞 reader,
/// 模拟 Job close 杀掉持管道后代后的 EOF，主流程随后正常成功收尾、
/// 不误报空闲超时、且不 kill 已退出的根进程。非 Windows 无此分支，
/// 该时序由核心 tick 分支 cfg 门控，故仅 Windows 断言。
#[cfg(windows)]
#[test]
fn stream_root_exit_releases_guard_and_unblocks_pipes() {
    let shared = Arc::new(FakeShared::default());
    let released = Arc::new(AtomicBool::new(false));
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.stdout = Some(Box::new(BlockingReader {
        released: released.clone(),
    }));
    let attach_shared = shared.clone();
    let drop_shared = shared.clone();
    let drop_released = released.clone();
    let attach = move |_child: &mut FakeChild| -> anyhow::Result<FakeGuard> {
        attach_shared.event("attach");
        Ok(FakeGuard {
            shared: drop_shared.clone(),
            on_drop: Some(Box::new(move || {
                drop_released.store(true, Ordering::Relaxed);
            })),
        })
    };
    let ticks = Arc::new(AtomicUsize::new(0));
    let tick_count = ticks.clone();
    run_stream_core(
        spawn_once(child, shared.clone()),
        attach,
        &Control::default(),
        Duration::from_secs(5),
        TEST_DRAIN_GRACE,
        |_, _| Ok(()),
        move || {
            tick_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert!(
        ticks.load(Ordering::SeqCst) >= 1,
        "tick 分支必须先轮询到根退出"
    );
    assert!(shared.snapshot().contains(&"guard_drop"));
    assert_eq!(shared.kill_calls.load(Ordering::SeqCst), 0);
}

// ---------- 公共入口预取消哨兵（仅证明未 spawn，不启动任何真实程序） ----------

/// 全部公共入口在预取消时都必须先于 spawn 返回取消错误：
/// 哨兵程序若被真的启动只会得到“无法启动”错误，断言里排除它，
/// 并校验回调计数为零（流式入口不产生任何行回调）。
#[test]
fn public_pre_cancelled_paths_never_spawn() {
    let flag = AtomicBool::new(true);
    let error = run_with_timeout_cancel(
        &mut Command::new(SENTINEL_PROGRAM),
        Duration::from_secs(60),
        &flag,
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert!(!error.to_string().contains("无法启动"), "{error}");

    let control = Control::default();
    control.cancel();
    let error = run_with_timeout_control_limit(
        &mut Command::new(SENTINEL_PROGRAM),
        Duration::from_secs(10),
        &control,
        1024,
    )
    .unwrap_err();
    assert!(error.to_string().contains("取消"), "{error}");
    assert!(!error.to_string().contains("无法启动"), "{error}");

    for streaming in [true, false] {
        let called = Arc::new(AtomicUsize::new(0));
        let line_called = called.clone();
        let line = move |_: bool, _: &str| {
            line_called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let tick_called = called.clone();
        let tick = move || {
            tick_called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let error = if streaming {
            run_with_idle_timeout(
                &mut Command::new(SENTINEL_PROGRAM),
                &control,
                Duration::from_secs(5),
                line,
                tick,
            )
            .unwrap_err()
        } else {
            run(&mut Command::new(SENTINEL_PROGRAM), &control, line, tick).unwrap_err()
        };
        assert!(error.to_string().contains("取消"), "{error}");
        assert!(!error.to_string().contains("无法启动"), "{error}");
        assert_eq!(called.load(Ordering::SeqCst), 0, "预取消不得产生任何回调");
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn with_process_log(run: impl FnOnce()) -> String {
    // 其他并发测试也会首次触发相同日志。注册进程级订阅者，只采集当前操作及其管道线程。
    // 订阅者晚于部分 callsite 首次使用时才安装，必须重建 interest，否则这些事件会被永久判定为禁用。
    static CAPTURE: std::sync::LazyLock<Mutex<LogBuffer>> = std::sync::LazyLock::new(|| {
        use tracing_subscriber::{filter::dynamic_filter_fn, layer::SubscriberExt, Layer};
        let buffer = LogBuffer::default();
        let writer = buffer.clone();
        let logs = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .with_filter(dynamic_filter_fn(|metadata, context: &tracing_subscriber::layer::Context<'_, tracing_subscriber::Registry>| {
                metadata.is_span() || context.lookup_current().is_some_and(|span| {
                    span.scope().any(|ancestor| ancestor.name() == "process_test_capture")
                })
            }));
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(logs))
            .expect("注册内存日志");
        tracing::callsite::rebuild_interest_cache();
        Mutex::new(buffer)
    });
    let capture = CAPTURE.lock().unwrap();
    tracing::info_span!("process_test_capture").in_scope(run);
    let bytes = std::mem::take(&mut *capture.0.lock().unwrap());
    String::from_utf8(bytes).unwrap()
}

#[test]
fn capture_logs_status_and_correlates_truncation_without_exposing_payloads() {
    let log = with_process_log(|| {
        let shared = Arc::new(FakeShared::default());
        let mut child = FakeChild::new(
            shared.clone(),
            b"private-stdout".to_vec(),
            b"private-stderr".to_vec(),
        );
        child.status = failed_status(7);
        child.stdin = Some(Box::new(io::sink()));
        #[cfg(windows)]
        let program = r"C:\fixture\probe.exe";
        #[cfg(not(windows))]
        let program = "/fixture/probe.exe";
        let mut command = Command::new(program);
        command
            .arg("private-argument")
            .current_dir("fixture")
            .env("PROBE_SECRET", "private-environment");
        let mut spec = test_spec(None, Some(Duration::from_secs(5)));
        spec.stdin_data = Some(b"private-stdin");
        spec.capture_limit = 3;
        let output = run_capture_logged(&mut command, |_| Ok(child), recording_attach(shared), spec)
            .unwrap();
        assert_eq!(output.status.exit_code(), Some(7));
        assert_eq!(output.stdout, b"pri");
        assert_eq!(output.stderr, b"pri");
        assert!(output.stdout_truncated && output.stderr_truncated);
    });

    assert!(log.lines().any(|line| {
        line.contains("event=\"spawn_started\"") && line.contains("capture_limit=3")
            && line.contains("stdin_present=true") && line.contains("stdin_bytes=13")
            && line.contains("argument_count=1") && line.contains("environment_override_count=1")
    }), "{log}");
    assert!(log.lines().any(|line| {
        line.contains("event=\"subprocess_completed\"") && line.contains("peer_pid=4242")
            && line.contains("exit_code=7") && line.contains("success=false")
            && line.contains("stdout_bytes=3") && line.contains("stderr_bytes=3")
            && line.contains("stdout_truncated=true") && line.contains("stderr_truncated=true")
    }), "{log}");
    for stream in ["stdout", "stderr"] {
        assert!(log.lines().any(|line| {
            line.contains("event=\"pipe_capture_truncated\"") && line.contains("peer_pid=4242")
                && line.contains(&format!("stream=\"{stream}\""))
        }), "{log}");
    }
    assert!(!log.contains("private-") && !log.contains("PROBE_SECRET"), "{log}");
}

#[test]
fn spawn_failure_is_actionable_without_leaking_the_program_in_diagnostics() {
    let log = with_process_log(|| {
        let mut command = Command::new("private-program.exe");
        let error = run_capture_logged(
            &mut command,
            |_| Err::<FakeChild, _>(io::Error::new(io::ErrorKind::NotFound, "private-os-error")),
            |_| -> anyhow::Result<FakeGuard> { panic!("must not attach after failed spawn"); },
            test_spec(None, Some(Duration::from_secs(5))),
        )
        .unwrap_err();
        assert!(error.to_string().contains("无法启动 private-program.exe：private-os-error"), "{error}");
    });
    assert!(log.lines().any(|line| {
        line.contains("event=\"spawn_failed\"") && line.contains("error_type=NotFound")
    }), "{log}");
    assert!(log.contains("event=\"subprocess_failed\""), "{log}");
    assert!(!log.contains("private-"), "{log}");
}

#[test]
fn stream_logs_success_cancel_and_failure_without_exposing_callback_payloads() {
    for (outcome, terminal) in [
        ("success", "subprocess_completed"),
        ("cancel", "subprocess_cancelled"),
        ("failure", "subprocess_failed"),
    ] {
        let log = with_process_log(|| {
            let shared = Arc::new(FakeShared::default());
            let mut child = FakeChild::new(shared.clone(), vec![], b"private-stderr\n".to_vec());
            if outcome == "failure" {
                child.status = FakeStatus { success: false, code: None };
            }
            let control = Control::default();
            let mut command = Command::new("probe.exe");
            command.current_dir("fixture");
            let result = run_stream_logged(
                &mut command,
                |_| Ok(child),
                recording_attach(shared.clone()),
                &control,
                Duration::from_secs(5),
                |err, text| {
                    assert!(err);
                    assert_eq!(text, "private-stderr");
                    if outcome == "cancel" {
                        control.cancel();
                    }
                    Ok(())
                },
                || Ok(()),
            );
            match outcome {
                "success" => result.unwrap(),
                "cancel" => {
                    assert!(result.unwrap_err().to_string().contains("取消"));
                    shared.assert_before("guard_drop", "kill");
                }
                _ => {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains("退出码 未知") && error.contains("private-stderr"), "{error}");
                }
            }
        });
        assert!(log.contains(&format!("event=\"{terminal}\"")), "{log}");
        assert!(log.contains("peer_pid=4242"), "{log}");
        assert!(!log.contains("private-stderr"), "{log}");
    }
}

#[test]
fn natural_wait_error_releases_job_before_reaping_and_preserves_error_for_caller() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.wait_error = true;
    child.stdin = Some(Box::new(io::sink()));
    let mut spec = test_spec(None, None);
    spec.stdin_data = Some(b"input");
    let error = run_fake_capture(child, spec).unwrap_err();
    assert!(error.to_string().contains("等待子进程自然结束失败：模拟 wait 失败"), "{error}");
    assert_eq!(shared.snapshot().into_iter()
        .filter(|step| matches!(*step, "wait" | "kill" | "guard_drop"))
        .collect::<Vec<_>>(), ["wait", "guard_drop", "kill", "wait"]);
}

#[test]
fn missing_output_reaps_and_reports_the_missing_pipe_even_if_stdin_panics() {
    struct PanicWriter;
    impl Write for PanicWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("writer failed");
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for (stdout, missing) in [(true, "stdout"), (false, "stderr")] {
        let shared = Arc::new(FakeShared::default());
        let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
        if stdout {
            child.stdout = None;
        } else {
            child.stderr = None;
        }
        child.stdin = Some(Box::new(PanicWriter));
        let mut spec = test_spec(None, None);
        spec.stdin_data = Some(b"input");
        let error = run_fake_capture(child, spec).unwrap_err();
        assert_eq!(error.to_string(), format!("缺少 {missing}"));
        shared.assert_before("kill", "wait");
    }
}

#[test]
fn closed_stream_pipes_do_not_let_a_running_child_escape_the_deadline() {
    let shared = Arc::new(FakeShared::default());
    let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
    child.finish_on_try_wait = usize::MAX;
    let error = run_fake_stream(child, &Control::default(), Duration::from_millis(100), |_, _| Ok(()), || Ok(()))
        .unwrap_err();
    assert!(error.to_string().contains("超过 100 毫秒未结束"), "{error}");
    shared.assert_before("guard_drop", "kill");
    shared.assert_before("kill", "wait");
}

#[test]
fn stderr_callback_failure_reaps_before_it_can_consume_later_error_lines() {
    let shared = Arc::new(FakeShared::default());
    let child = FakeChild::new(shared.clone(), vec![], b"bad entry\nmust not handle\n".to_vec());
    let mut callbacks = Vec::new();
    let error = run_fake_stream(child, &Control::default(), Duration::from_secs(5), |err, text| {
        callbacks.push((err, text.to_string()));
        Err(anyhow!("invalid entry"))
    }, || Ok(())).unwrap_err();
    assert_eq!(error.to_string(), "invalid entry");
    assert_eq!(callbacks, [(true, "bad entry".to_string())]);
    shared.assert_before("guard_drop", "kill");
}

#[test]
fn pump_reports_invalid_utf8_in_an_unterminated_stderr_line() {
    let output = pump_collect(io::Cursor::new(b"ok\n\xff"), true);
    assert!(matches!(
        output.as_slice(),
        [PipeMessage::Line(true, text), PipeMessage::Error(error)]
            if text == "ok" && error.contains("UTF-8")
    ), "{output:?}");
}

#[cfg(windows)]
#[test]
fn job_attach_error_is_preserved_and_reaps_even_when_logging_is_suppressed() {
    for report_failure in [true, false] {
        let log = with_process_log(|| {
            let shared = Arc::new(FakeShared::default());
            let mut child = FakeChild::new(shared.clone(), vec![], vec![]);
            let error = super::job::attach_or_reap(&mut child, report_failure, |_| {
                Err::<FakeGuard, _>(io::Error::from_raw_os_error(5).into())
            }).err().expect("attach failed");
            assert_eq!(error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error), Some(5));
            assert_eq!(shared.snapshot(), ["kill", "wait"]);
        });
        assert_eq!(log.contains("stage=\"job_attach_resume\""), report_failure, "{log}");
    }
}

#[test]
fn capture_cancelled_during_resume_has_no_success_diagnostic_and_reaps() {
    let log = with_process_log(|| {
        let shared = Arc::new(FakeShared::default());
        let child = FakeChild::new(shared.clone(), b"unsafe-to-return".to_vec(), vec![]);
        let flag = AtomicBool::new(false);
        let source = CancelSource::Atomic(&flag);
        let error = run_capture_logged(
            &mut Command::new("probe.exe"),
            |_| Ok(child),
            |_| {
                flag.store(true, Ordering::Relaxed);
                Ok(FakeGuard::new(shared.clone()))
            },
            test_spec(Some(&source), Some(Duration::from_secs(5))),
        )
        .unwrap_err();
        assert!(error.to_string().contains("取消"), "{error}");
        shared.assert_before("guard_drop", "kill");
        shared.assert_before("kill", "wait");
    });
    assert!(log.lines().any(|line| {
        line.contains("event=\"subprocess_cancelled\"") && line.contains("stage=\"terminal\"")
            && line.contains("peer_pid=4242")
    }), "{log}");
    assert!(log.contains("event=\"subprocess_reap_completed\""), "{log}");
    assert!(!log.contains("event=\"subprocess_completed\""), "{log}");
    assert!(!log.contains("unsafe-to-return"), "{log}");
}
