#![allow(clippy::unwrap_used, clippy::expect_used)]

mod cli;
mod download;
mod xberg;

use super::cli::{Failure, Input};
use super::run_inner;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

thread_local! {
    static CAPTURED_LOGS: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURED_LOGS.with_borrow_mut(|logs| {
            if let Some(buffer) = logs {
                buffer.extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_logs<T>(run: impl FnOnce() -> T) -> (T, String) {
    // 同一个事件也会在未采集的测试中首次触发；整个测试进程共用订阅者，仅本线程保存日志。
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(|| LogWriter)
                .finish(),
        )
        .expect("注册内存日志");
    });
    CAPTURED_LOGS.set(Some(Vec::new()));
    let result = run();
    let bytes = CAPTURED_LOGS.take().expect("当前测试的日志缓冲");
    (
        result,
        String::from_utf8(bytes).expect("UTF-8 diagnostic log"),
    )
}

pub(super) fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

pub(super) struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "read boom"))
    }
}

pub(super) fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("jchocr-ut-{}-{label}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temporary test directory");
    dir
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(109))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FlushFailWriter;

impl Write for FlushFailWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush boom"))
    }
}

fn run_with(
    values: &[&str],
    recognize: &dyn Fn(Input) -> Result<String, Failure>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let argv = args(values);
    let init = || jchtools_foundation::logging::FlushOnDrop;
    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let code = run_inner(&argv, recognize, &init, &mut stdout, &mut stderr);
    (code, stdout, stderr)
}

fn ok_recognize(text: &'static str) -> impl Fn(Input) -> Result<String, Failure> {
    move |_input: Input| Ok(text.to_string())
}

#[test]
fn help_plain_contains_usage_without_engine() {
    let recognize = ok_recognize("");
    let (code, stdout, stderr) = run_with(&["--help"], &recognize);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let text = String::from_utf8(stdout).expect("help is UTF-8");
    for required in [
        "jchocr <图片绝对路径或HTTP(S) URL>",
        "jchocr --stdin",
        "jchocr --base64",
        "PNG、JPEG、BMP、GIF、TIFF、WebP",
        "--json stdout",
        "error_kind",
        "退出码：0 成功",
    ] {
        assert!(text.contains(required), "help missing {required}: {text}");
    }
    assert!(text.starts_with("jchocr - "));
}

#[test]
fn help_word_and_json_flag_still_print_plain_help() {
    let recognize = ok_recognize("");
    for argv in [
        &["help"][..],
        &["--help", "--json"][..],
        &["--json", "help"][..],
    ] {
        let (code, stdout, stderr) = run_with(argv, &recognize);
        assert_eq!(code, 0, "{argv:?}");
        assert!(stderr.is_empty());
        assert!(String::from_utf8(stdout)
            .expect("help")
            .starts_with("jchocr - "));
    }
}

#[test]
fn version_prints_package_version() {
    let recognize = ok_recognize("");
    for argv in [&["--version"][..], &["--version", "--json"][..]] {
        let (code, stdout, stderr) = run_with(argv, &recognize);
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            String::from_utf8(stdout).expect("version"),
            format!("jchocr {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn missing_input_is_usage_error_plain_and_json() {
    let recognize = ok_recognize("");
    let (code, stdout, stderr) = run_with(&[], &recognize);
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    let text = String::from_utf8(stderr).expect("stderr");
    assert!(text.starts_with("jchocr: "), "{text}");
    assert!(text.contains("缺少图片"), "{text}");

    let (code, _stdout, stderr) = run_with(&["--json"], &recognize);
    assert_eq!(code, 2);
    let value: serde_json::Value = serde_json::from_slice(&stderr).expect("json error");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error_kind"], "usage");
    assert!(value["error"].as_str().expect("error").contains("缺少图片"));
}

#[test]
fn unknown_option_is_usage_error_and_never_echoes_the_value() {
    let recognize = ok_recognize("");
    let ((code, stdout, stderr), logs) =
        capture_logs(|| run_with(&["--bogus-secret-value", "--json"], &recognize));
    assert!(stdout.is_empty());
    assert!(!logs.contains("secret-value"), "{logs}");
    let failure = logs
        .lines()
        .find(|line| line.contains("ocr_cli_failed"))
        .expect("argument failure diagnostic");
    assert!(
        failure.contains("argument_parse") && failure.contains("usage"),
        "{failure}"
    );
    assert_eq!(code, 2);
    let text = String::from_utf8(stderr).expect("stderr");
    assert!(!text.contains("secret-value"), "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json error");
    assert_eq!(value["error_kind"], "usage");
    assert!(text.contains("未知选项"), "{text}");
}

#[test]
fn recognize_success_plain_writes_text_verbatim_and_passes_input() {
    let captured: RefCell<Option<Input>> = RefCell::new(None);
    let recognize = |input: Input| {
        *captured.borrow_mut() = Some(input);
        Ok("  first line\nsecond  ".to_string())
    };
    let (code, stdout, stderr) = run_with(&["--stdin"], &recognize);
    let _ = recognize;
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"  first line\nsecond  ");
    assert!(matches!(captured.into_inner(), Some(Input::Stdin)));
}

#[test]
fn recognize_success_json_wraps_text() {
    let recognize = ok_recognize("hello \"quoted\"\n");
    let (code, stdout, stderr) = run_with(&["--stdin", "--json"], &recognize);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&stdout).expect("json success");
    assert_eq!(
        value,
        serde_json::json!({"ok": true, "text": "hello \"quoted\"\n"})
    );
    assert!(stdout.ends_with(b"\n"));
}

#[test]
fn recognize_failure_plain_and_json_report_code_and_kind() {
    let recognize = |_input: Input| -> Result<String, Failure> {
        Err(Failure::new(1, "inference", "cannot read text")
            .at("engine_response", "inference_rejected"))
    };
    let (code, stdout, stderr) = run_with(&["--stdin"], &recognize);
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    assert_eq!(
        String::from_utf8(stderr).expect("stderr"),
        "jchocr: cannot read text\n"
    );

    let (code, _stdout, stderr) = run_with(&["--stdin", "--json"], &recognize);
    assert_eq!(code, 1);
    let value: serde_json::Value = serde_json::from_slice(&stderr).expect("json error");
    assert_eq!(
        value,
        serde_json::json!({"ok": false, "error_kind": "inference", "error": "cannot read text"})
    );
}

#[test]
fn stdout_write_failure_after_recognize_reports_runtime_without_reinitializing() {
    let calls = Cell::new(0_usize);
    let init = || {
        calls.set(calls.get() + 1);
        jchtools_foundation::logging::FlushOnDrop
    };
    let recognize = ok_recognize("text");
    let argv = args(&["--stdin"]);
    let mut stdout = FailingWriter;
    let mut stderr: Vec<u8> = Vec::new();
    let (code, logs) =
        capture_logs(|| run_inner(&argv, &recognize, &init, &mut stdout, &mut stderr));
    assert_eq!(code, 1);
    assert_eq!(
        calls.get(),
        1,
        "recognize path initializes diagnostics once"
    );
    let failure = logs
        .lines()
        .find(|line| line.contains("ocr_cli_failed"))
        .expect("stdout failure diagnostic");
    assert!(
        failure.contains("stdout_write") && failure.contains("error_code=109"),
        "{failure}"
    );
    let completion = logs
        .lines()
        .find(|line| line.contains("ocr_cli_completed"))
        .expect("completion diagnostic");
    assert!(
        completion.contains("exit_code=1") && completion.contains("elapsed_ms="),
        "{completion}"
    );
    let text = String::from_utf8(stderr).expect("stderr");
    assert!(text.contains("无法写入标准输出"), "{text}");
}

#[test]
fn stdout_flush_failure_on_help_initializes_diagnostics() {
    let calls = Cell::new(0_usize);
    let init = || {
        calls.set(calls.get() + 1);
        jchtools_foundation::logging::FlushOnDrop
    };
    let recognize = ok_recognize("");
    let argv = args(&["--help"]);
    let mut stdout = FlushFailWriter;
    let mut stderr: Vec<u8> = Vec::new();
    let code = run_inner(&argv, &recognize, &init, &mut stdout, &mut stderr);
    assert_eq!(code, 1);
    assert_eq!(calls.get(), 1);
    let text = String::from_utf8(stderr).expect("stderr");
    assert!(text.contains("无法写入标准输出"), "{text}");
}

#[test]
fn public_run_help_returns_zero_without_engine() {
    assert_eq!(super::run(&args(&["--help"])), 0);
}

#[test]
fn public_recognize_missing_file_is_input_error_before_engine_selection() {
    let dir = temp_dir("recognize-missing");
    let result = super::xberg::recognize(Input::File(dir.join("missing.png")));
    let _ = std::fs::remove_dir_all(&dir);
    let error = result.err().expect("missing file rejected");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_read");
    assert_eq!(error.diagnostic_reason, Some("local_image"));
}

#[test]
fn stdout_failure_json_mode_reports_json_error() {
    let recognize = ok_recognize("text");
    let argv = args(&["--stdin", "--json"]);
    let init = || jchtools_foundation::logging::FlushOnDrop;
    let mut stdout = FailingWriter;
    let mut stderr: Vec<u8> = Vec::new();
    let code = run_inner(&argv, &recognize, &init, &mut stdout, &mut stderr);
    assert_eq!(code, 1);
    let value: serde_json::Value = serde_json::from_slice(&stderr).expect("json error");
    assert_eq!(value["error_kind"], "runtime");
    assert_eq!(value["ok"], false);
}
