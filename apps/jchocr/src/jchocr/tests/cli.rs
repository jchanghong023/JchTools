#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::cli::{local_bytes, local_bytes_with, parse, Command, Failure, Input};
use super::{args, capture_logs, temp_dir, FailingReader};
use std::ffi::OsString;
use std::io::Cursor;
#[cfg(windows)]
use std::path::PathBuf;

fn parse_err(values: &[&str]) -> Failure {
    match parse(&args(values)) {
        Ok(command) => panic!("expected parse error, got {command:?}"),
        Err(error) => error,
    }
}

fn assert_error(values: &[&str], code: i32, kind: &str, fragment: &str) {
    let error = parse_err(values);
    assert_eq!((error.code, error.kind), (code, kind), "{values:?}");
    assert!(
        error.message.contains(fragment),
        "{values:?}: {}",
        error.message
    );
}

#[test]
fn parse_help_and_version_forms() {
    assert!(matches!(parse(&args(&["--help"])), Ok(Command::Help)));
    assert!(matches!(parse(&args(&["help"])), Ok(Command::Help)));
    assert!(matches!(parse(&args(&["--version"])), Ok(Command::Version)));
    assert!(matches!(
        parse(&args(&["--json", "--help"])),
        Ok(Command::Help)
    ));
    assert!(matches!(
        parse(&args(&["--version", "--json"])),
        Ok(Command::Version)
    ));
}

#[test]
fn parse_input_modes_and_json_combination() {
    assert!(matches!(
        parse(&args(&["--stdin"])),
        Ok(Command::Recognize(Input::Stdin))
    ));
    assert!(matches!(
        parse(&args(&["--json", "--stdin"])),
        Ok(Command::Recognize(Input::Stdin))
    ));
    assert!(matches!(
        parse(&args(&["--base64", "AA=="])),
        Ok(Command::Recognize(Input::Base64(value))) if value == "AA=="
    ));
    assert!(matches!(
        parse(&args(&["--json", "--base64", "-"])),
        Ok(Command::Recognize(Input::Base64(value))) if value == "-"
    ));
}

#[test]
fn parse_base64_consumes_next_token_even_if_it_looks_like_a_flag() {
    assert!(matches!(
        parse(&args(&["--base64", "--json"])),
        Ok(Command::Recognize(Input::Base64(value))) if value == "--json"
    ));
    assert!(matches!(
        parse(&args(&["--base64", "--stdin"])),
        Ok(Command::Recognize(Input::Base64(value))) if value == "--stdin"
    ));
}

#[test]
fn parse_url_modes_normalize_through_url_parser() {
    assert!(matches!(
        parse(&args(&["https://example.com"])),
        Ok(Command::Recognize(Input::Url(url))) if url == "https://example.com/"
    ));
    assert!(matches!(
        parse(&args(&["http://127.0.0.1:8080/a%20b.png?x=1"])),
        Ok(Command::Recognize(Input::Url(url))) if url == "http://127.0.0.1:8080/a%20b.png?x=1"
    ));
    assert!(matches!(
        parse(&args(&["--json", "https://example.com/a.png"])),
        Ok(Command::Recognize(Input::Url(_)))
    ));
}

#[cfg(windows)]
#[test]
fn parse_absolute_windows_file_path() {
    assert!(matches!(
        parse(&args(&[r"C:\images\a.png"])),
        Ok(Command::Recognize(Input::File(path))) if path == PathBuf::from(r"C:\images\a.png")
    ));
}

#[test]
fn parse_rejects_duplicate_flags_and_information() {
    assert_error(&["--json", "--json", "--stdin"], 2, "usage", "只需指定一次");
    assert_error(&["--help", "--version"], 2, "usage", "只能选一个");
    assert_error(&["help", "help"], 2, "usage", "只能选一个");
    assert_error(&["--help", "--help"], 2, "usage", "只能选一个");
    assert_error(&["--version", "--version"], 2, "usage", "只能选一个");
}

#[test]
fn parse_rejects_information_with_input() {
    assert_error(&["--help", "--stdin"], 2, "usage", "移除图片输入");
    assert_error(&["--stdin", "--help"], 2, "usage", "移除图片输入");
    assert_error(
        &["--version", "https://example.com/a.png"],
        2,
        "usage",
        "移除图片输入",
    );
    assert_error(&["--base64", "-", "--version"], 2, "usage", "移除图片输入");
}

#[test]
fn parse_rejects_multiple_inputs() {
    for values in [
        &["--stdin", "--stdin"][..],
        &["--stdin", "--base64", "-"][..],
        &["--base64", "-", "--stdin"][..],
        &["--stdin", "https://example.com/a.png"][..],
        &["https://example.com/a.png", "https://example.com/b.png"][..],
        &["--base64", "AA==", "--base64", "AA=="][..],
    ] {
        assert_error(values, 2, "usage", "多个输入");
    }
}

#[test]
fn parse_rejects_missing_and_unknown_arguments() {
    assert_error(&[], 2, "usage", "缺少图片");
    assert_error(&["--json"], 2, "usage", "缺少图片");
    assert_error(&["--base64"], 2, "usage", "--base64 后需要一个值");
    assert_error(&["--bogus"], 2, "usage", "未知选项");
    assert_error(&["-x"], 2, "usage", "未知选项");
    assert_error(&["--stdin", "--bogus"], 2, "usage", "未知选项");
}

#[test]
fn parse_rejects_relative_and_invalid_inputs() {
    assert_error(&["relative.png"], 2, "input", "不接受相对路径");
    assert_error(&["./a.png"], 2, "input", "不接受相对路径");
    assert_error(&["a/b.png"], 2, "input", "不接受相对路径");
    assert_error(
        &["ftp://example.com/a.png"],
        2,
        "input",
        "包含主机名的 HTTP 或 HTTPS",
    );
    assert!(matches!(
        parse(&args(&["http:///image.png"])),
        Ok(Command::Recognize(Input::Url(url))) if url == "http://image.png/"
    ));
    assert_error(&["http://[::1"], 2, "input", "图片 URL 无效");
    assert_error(&["://example.com/a.png"], 2, "input", "图片 URL 无效");
}

#[cfg(windows)]
#[test]
fn parse_non_utf8_argument_is_treated_as_relative_path() {
    use std::os::windows::ffi::OsStringExt;
    let argv = vec![OsString::from_wide(&[0xD800])];
    let error = parse(&argv).err().expect("non-UTF8 relative path rejected");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert!(error.message.contains("不接受相对路径"));
}

#[test]
fn local_inputs_stop_at_the_shared_image_budget() {
    use super::super::cli::local_bytes_from;
    let dir = temp_dir("large-image");
    let path = dir.join("large.png");
    std::fs::write(&path, b"abcd").expect("写入图片夹具");
    for input in [
        Input::File(path),
        Input::Stdin,
        Input::Base64("YWJjZA==".into()),
        Input::Base64("-".into()),
    ] {
        let mut stdin = Cursor::new(b"YWJjZA==");
        let error = local_bytes_from(input, &mut stdin, std::fs::File::open, 3)
            .expect_err("超过预算必须拒绝");
        assert_eq!((error.code, error.kind), (2, "input"));
        assert_eq!(error.diagnostic_reason, Some("message_budget_exceeded"));
        assert!(error.message.contains("3 字节"));
    }
    std::fs::remove_dir_all(dir).expect("清理图片夹具");
    let mut stream = Cursor::new(b"abcdefghi");
    assert!(local_bytes_from(Input::Stdin, &mut stream, std::fs::File::open, 3).is_err());
    assert_eq!(stream.position(), 4);
    let mut text = Cursor::new(b" YW\nJj  ");
    let image = local_bytes_from(Input::Base64("-".into()), &mut text, std::fs::File::open, 3)
        .expect("忽略空白后恰好符合预算");
    assert_eq!(image, b"abc");
}

#[test]
fn local_file_reads_exact_bytes() {
    let dir = temp_dir("file-ok");
    let path = dir.join("image.bin");
    std::fs::write(&path, [0_u8, 1, 2, 255]).expect("fixture");
    let mut stdin = Cursor::new(Vec::new());
    let result = local_bytes_with(Input::File(path), &mut stdin);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(result.expect("read fixture"), vec![0_u8, 1, 2, 255]);
}

#[test]
fn local_bytes_entry_reads_file_via_stdin_lock_wrapper() {
    let dir = temp_dir("file-entry");
    let path = dir.join("image.bin");
    std::fs::write(&path, b"entry").expect("fixture");
    let result = local_bytes(Input::File(path), &std::sync::atomic::AtomicBool::new(false));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(result.expect("read via entry"), b"entry");
}

#[test]
fn local_missing_file_is_input_error_with_local_stage() {
    let dir = temp_dir("file-missing");
    let path = dir.join("nope.png");
    let mut stdin = Cursor::new(Vec::new());
    let result = local_bytes_with(Input::File(path), &mut stdin);
    let _ = std::fs::remove_dir_all(&dir);
    let error = result.err().expect("missing file rejected");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_read");
    assert_eq!(error.diagnostic_reason, Some("local_image"));
    assert!(
        error.message.contains("找不到图片文件"),
        "{}",
        error.message
    );
}

#[test]
fn local_permission_denial_is_actionable_and_does_not_fall_back_to_stdin() {
    use super::super::cli::local_bytes_from;
    use std::io;

    let path = std::env::temp_dir().join("jchocr-unreadable-image");
    let failure = local_bytes_from(
        Input::File(path),
        &mut FailingReader,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
        3,
    )
    .expect_err("unreadable image");
    assert_eq!((failure.code, failure.kind), (2, "input"));
    assert_eq!(failure.diagnostic_reason, Some("local_image"));
    assert!(failure.message.contains("有读取权限"));
}

#[test]
fn local_directory_path_is_input_error() {
    let dir = temp_dir("file-directory");
    let mut stdin = Cursor::new(Vec::new());
    let result = local_bytes_with(Input::File(dir.clone()), &mut stdin);
    let _ = std::fs::remove_dir_all(&dir);
    let error = result.err().expect("directory rejected");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_read");
    assert_eq!(error.diagnostic_reason, Some("local_image"));
}

#[test]
fn local_stdin_reads_cursor_and_reports_read_failure() {
    let mut stdin = Cursor::new(b"raw bytes".to_vec());
    let result = local_bytes_with(Input::Stdin, &mut stdin);
    assert_eq!(result.expect("stdin bytes"), b"raw bytes");

    let mut failing = FailingReader;
    let (result, logs) = capture_logs(|| local_bytes_with(Input::Stdin, &mut failing));
    let error = result.expect_err("stdin failure");
    let failed = logs
        .lines()
        .find(|line| line.contains("ocr_stdin_read_failed"))
        .expect("stdin failure diagnostic");
    assert!(
        failed.contains("input_read") && failed.contains("BrokenPipe"),
        "{failed}"
    );
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_read");
    assert_eq!(error.diagnostic_reason, Some("stdin"));
    assert!(
        error.message.contains("无法从标准输入读取"),
        "{}",
        error.message
    );
}

#[test]
#[cfg(windows)]
fn interruptible_stdin_does_not_wait_for_eof_when_cancelled() {
    use super::super::cli::read_input_stream;
    use std::io::{self, Read};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::time::Duration;

    struct NotifyingReader(io::PipeReader, Option<Sender<()>>);
    impl Read for NotifyingReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if let Some(started) = self.1.take() {
                let _ = started.send(());
            }
            self.0.read(bytes)
        }
    }

    for input in [Input::Stdin, Input::Base64("-".into())] {
        let cancel = AtomicBool::new(false);
        let (reader, writer) = io::pipe().expect("isolated stdin pipe");
        let (started, reading) = mpsc::channel();
        let (done, result) = mpsc::channel();
        std::thread::scope(|scope| {
            let cancel = &cancel;
            let _reader = scope.spawn(move || {
                let _ = done.send(read_input_stream(
                    input,
                    &mut NotifyingReader(reader, Some(started)),
                    cancel,
                ));
            });
            let entered = reading.recv_timeout(Duration::from_secs(1));
            cancel.store(true, Ordering::Release);
            let observed = result.recv_timeout(Duration::from_secs(1));
            drop(writer);
            entered.expect("started reading");
            let error = observed
                .expect("cancellation must return before the writer closes")
                .expect_err("cancelled input");
            assert_eq!(
                (error.code, error.kind, error.stage),
                (1, "runtime", "input_read")
            );
        });
    }
}

#[test]
fn local_base64_value_ignores_ascii_whitespace() {
    let mut stdin = Cursor::new(Vec::new());
    let result = local_bytes_with(
        Input::Base64(OsString::from(" aGVs\nbG8=\t\r\n")),
        &mut stdin,
    );
    assert_eq!(result.expect("decode"), b"hello");
}

#[test]
fn local_base64_dash_reads_stdin_text() {
    let mut stdin = Cursor::new(b"aGk=\n".to_vec());
    let result = local_bytes_with(Input::Base64(OsString::from("-")), &mut stdin);
    assert_eq!(result.expect("decode stdin"), b"hi");
}

#[test]
fn local_base64_dash_propagates_stdin_read_failure() {
    let mut failing = FailingReader;
    let error = local_bytes_with(Input::Base64(OsString::from("-")), &mut failing)
        .err()
        .expect("stdin failure");
    assert_eq!(error.stage, "input_read");
    assert_eq!(error.diagnostic_reason, Some("stdin"));
}

#[test]
fn local_base64_invalid_and_empty_values() {
    let mut stdin = Cursor::new(Vec::new());
    let error = local_bytes_with(Input::Base64(OsString::from("%%%")), &mut stdin)
        .err()
        .expect("invalid base64");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_decode");
    assert_eq!(error.diagnostic_reason, Some("invalid_base64"));
    assert!(error.message.contains("Base64 无效"), "{}", error.message);

    let mut stdin = Cursor::new(Vec::new());
    let result = local_bytes_with(Input::Base64(OsString::from("")), &mut stdin);
    assert_eq!(
        result.expect("empty base64 decodes empty"),
        Vec::<u8>::new()
    );
}

#[cfg(windows)]
#[test]
fn local_base64_non_ascii_value_is_rejected() {
    use std::os::windows::ffi::OsStringExt;
    let mut stdin = Cursor::new(Vec::new());
    let error = local_bytes_with(Input::Base64(OsString::from_wide(&[0xD800])), &mut stdin)
        .err()
        .expect("non-ASCII base64 rejected");
    assert_eq!((error.code, error.kind), (2, "input"));
    assert_eq!(error.stage, "input_decode");
    assert_eq!(error.diagnostic_reason, Some("base64_encoding"));
}

#[test]
#[should_panic(expected = "URL 输入在 Xberg 预检后下载")]
fn local_url_input_is_unreachable() {
    let mut stdin = Cursor::new(Vec::new());
    let _ = local_bytes_with(
        Input::Url("https://example.com/a.png".to_string()),
        &mut stdin,
    );
}
