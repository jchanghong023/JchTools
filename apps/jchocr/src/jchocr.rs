//! O-33～O-37：通过应用共享截图运行时识别单张图片的控制台客户端。
mod cancel;
mod cli;
mod download;
mod xberg;

#[cfg(test)]
mod tests;

use cli::{parse, Command, Failure, Input};
use jchtools_foundation::logging;
use serde_json::json;
use std::ffi::OsString;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use xberg::recognize;

// 共享协议为请求元数据预留 256 KiB，每 3 字节图片需 4 字节 Base64。
const MAX_IMAGE_BYTES: u64 =
    ((jchtools_xberg::xberg_runtime::MAX_MESSAGE_BYTES - 256 * 1024) / 4) * 3;

const HELP: &str = r#"jchocr - 从单张图片提取文字

用法（每次只选一种输入）
  jchocr <图片绝对路径或HTTP(S) URL> [--json]
  jchocr --stdin [--json]
  jchocr --base64 <值或-> [--json]
  jchocr --help | help | --version

输入
  本地文件只接受绝对路径。网络图片只接受 HTTP(S) URL。
  --stdin       从标准输入读取原始图片字节。
  --base64 值   使用标准 Base64，忽略空白，不接受 data: URL。
  --base64 -    从标准输入读取 Base64 文本，适合长输入。
  使用标准输入时，写完后关闭输入流（EOF）。
  常见格式：PNG、JPEG、BMP、GIF、TIFF、WebP（以引擎支持为准）。

成功（退出码 0，读取 stdout）
  默认 stdout：UTF-8 原文，保留空格和换行。
  --json stdout：{"ok":true,"text":"..."}
  未识别到文字也算成功：默认无输出，JSON 中 text 为空字符串。

失败（退出码非 0，只读取 stderr）
  默认 stderr：jchocr: 错误说明
  --json stderr：{"ok":false,"error_kind":"...","error":"..."}

退出码：0 成功。失败时按 error_kind 处理：
  1  network / inference / runtime  下载、识别或运行失败
  2  usage / input                  检查参数或图片输入
  3  xberg                          检查 OCR 引擎和所需文件

中断
  Ctrl+C 或 Ctrl+Break 可取消输入、下载、启动等待、识别或尚未完成的输出。
  可返回时退出码为 1，error_kind 为 runtime；不会重做识别或取消其他调用。
  仅在退出码为 0 且收到完整结果时判成功。强制终止或管道已关闭时，
  不保证收到退出码或错误文字；无输出或输出不完整不代表没有识别到文字。
"#;

trait ErrorOutput {
    fn write_line(&mut self, line: String) -> io::Result<()>;
}

struct ConsoleStderr;

impl ErrorOutput for ConsoleStderr {
    fn write_line(&mut self, line: String) -> io::Result<()> {
        write_stderr_with(line, std::time::Duration::from_secs(1), |line| {
            #[cfg(windows)]
            check_standard_output(windows_sys::Win32::System::Console::STD_ERROR_HANDLE)?;
            let mut stderr = io::stderr().lock();
            stderr.write_all(line.as_bytes())?;
            stderr.flush()
        })
    }
}

fn write_stderr_with(
    line: String,
    timeout: std::time::Duration,
    write: impl FnOnce(String) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let (done, result) = std::sync::mpsc::channel();
    // stdout 和 stderr 可能共享一个填满的管道。错误回写不能阻止失败退出；
    // 到期后不等待阻塞线程，命令进程退出时关闭它持有的输出。
    let _writer = std::thread::Builder::new()
        .name("jchocr-stderr".into())
        .spawn(move || {
            let _ = done.send(write(line));
        })?;
    result.recv_timeout(timeout).map_err(|error| match error {
        std::sync::mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
        std::sync::mpsc::RecvTimeoutError::Disconnected => io::Error::other(error),
    })?
}

#[cfg(windows)]
struct CheckedStdout<W, C> {
    output: W,
    check: C,
}

#[cfg(windows)]
impl<W: Write, C: Fn() -> io::Result<()>> Write for CheckedStdout<W, C> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (self.check)()?;
        self.output.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (self.check)()?;
        self.output.flush()
    }
}

#[cfg(windows)]
fn check_output_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<()> {
    // Windows 上无控制台且未重定向时，Rust 的标准输出流会把写入静默视为成功。
    if handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(io::ErrorKind::NotConnected.into());
    }
    Ok(())
}

#[cfg(windows)]
fn check_standard_output(slot: u32) -> io::Result<()> {
    // SAFETY: 此调用只查询当前进程的标准流槽位，不接管返回句柄。
    let handle = unsafe { windows_sys::Win32::System::Console::GetStdHandle(slot) };
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    check_output_handle(handle)
}

fn report(stderr: &mut dyn ErrorOutput, error: &Failure, json_output: bool) -> i32 {
    let line = if json_output {
        format!(
            "{}\n",
            json!({"ok":false,"error_kind":error.kind,"error":error.message})
        )
    } else {
        format!("jchocr: {}\n", error.message)
    };
    if let Err(write_error) = stderr.write_line(line) {
        tracing::error!(
            component = "jchocr",
            event = "ocr_cli_stderr_failed",
            stage = "stderr_write",
            error_type = ?write_error.kind(),
            error_code = write_error.raw_os_error(),
            exit_code = error.code,
            "无法向标准错误输出返回命令错误"
        );
    }
    error.code
}

#[cfg(any(windows, test))]
fn stdout_target<'a>(
    terminal: bool,
    console: &'a mut dyn Write,
    redirected: &'a mut dyn Write,
) -> &'a mut dyn Write {
    if terminal {
        console
    } else {
        redirected
    }
}

// 不经过全局行缓冲，避免取消后进程退出时再次尝试写入未完成的短文本。
#[cfg(windows)]
struct RedirectedStdout;

#[cfg(windows)]
impl Write for RedirectedStdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        use std::os::windows::io::AsHandle;

        let handle = io::stdout().as_handle().try_clone_to_owned()?;
        std::fs::File::from(handle).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        // 直接写入系统句柄，没有待刷新的用户态数据。
        Ok(())
    }
}

/// 执行公开控制台合同；参数不包含程序名。
pub fn run(args: &[OsString]) -> i32 {
    let mut stdout = io::stdout().lock();
    #[cfg(windows)]
    let mut redirected = RedirectedStdout;
    #[cfg(windows)]
    let mut stdout = CheckedStdout {
        output: stdout_target(
            io::IsTerminal::is_terminal(&stdout),
            &mut stdout,
            &mut redirected,
        ),
        check: || check_standard_output(windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE),
    };
    #[cfg(windows)]
    let ready = || require_recognition_ready(jchtools_foundation::app_exit::exiting);
    #[cfg(not(windows))]
    let ready = || Ok(());
    run_inner(
        args,
        &|input, cancel| recognize_when_ready(input, cancel, ready, recognize),
        cancel::install,
        &logging::init_for_process,
        &mut stdout,
        &mut ConsoleStderr,
    )
}

#[cfg(any(windows, test))]
fn require_recognition_ready(exiting: impl FnOnce() -> Result<bool, String>) -> Result<(), String> {
    if exiting()? {
        return Err("秒启工具箱正在退出，请等待退出完成后重试".into());
    }
    Ok(())
}

fn recognize_when_ready(
    input: Input,
    cancelled: &AtomicBool,
    ready: impl FnOnce() -> Result<(), String>,
    recognize: impl FnOnce(Input, &AtomicBool) -> Result<String, Failure>,
) -> Result<String, Failure> {
    let readiness = ready();
    cancel::check(cancelled, "exit_readiness")?;
    readiness.map_err(|error| {
        Failure::new(1, "runtime", error).at("exit_readiness", "application_exiting")
    })?;
    recognize(input, cancelled)
}

fn run_inner<C: AsRef<AtomicBool>>(
    args: &[OsString],
    recognize: &dyn Fn(Input, &AtomicBool) -> Result<String, Failure>,
    start_cancel: impl FnOnce() -> Result<C, Failure>,
    init_diagnostics: &dyn Fn() -> logging::FlushOnDrop,
    stdout: &mut dyn Write,
    stderr: &mut dyn ErrorOutput,
) -> i32 {
    // 即使其他参数无效，也按 --json 格式输出错误。
    let json_output = args.iter().any(|arg| arg == "--json");
    let command = match parse(args) {
        Ok(command) => command,
        Err(error) => {
            let _diagnostics = init_diagnostics();
            let span = logging::operation_span("jchocr", "parse_arguments");
            let _entered = span.enter();
            // 解析错误提示均由本地常量产生，不能记录原始参数、路径或图片数据。
            tracing::error!(
                component = "jchocr",
                event = "ocr_cli_failed",
                stage = "argument_parse",
                error_type = error.kind,
                reason = %error.message,
                exit_code = error.code,
                "图片 OCR 参数未通过检查"
            );
            return report(stderr, &error, json_output);
        }
    };
    let input = match command {
        Command::Help => {
            return print_stdout_to(
                stdout,
                stderr,
                init_diagnostics,
                HELP.as_bytes(),
                json_output,
                None,
            );
        }
        Command::Version => {
            return print_stdout_to(
                stdout,
                stderr,
                init_diagnostics,
                concat!("jchocr ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
                json_output,
                None,
            );
        }
        Command::Recognize(input) => input,
    };
    let signal = start_cancel();
    let _flush_on_unwind = init_diagnostics();
    let span = logging::operation_span("jchocr", "ocr");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(
        component = "jchocr",
        event = "ocr_cli_started",
        "图片 OCR 命令开始"
    );
    let code = match signal {
        Ok(signal) => {
            let cancel = signal.as_ref();
            match cancel::check(cancel, "input_read").and_then(|()| recognize(input, cancel)) {
                Ok(text) => {
                    let output = if json_output {
                        format!("{}\n", json!({"ok":true,"text":text}))
                    } else {
                        text
                    };
                    print_stdout_to(
                        stdout,
                        stderr,
                        init_diagnostics,
                        output.as_bytes(),
                        json_output,
                        Some(cancel),
                    )
                }
                Err(error) => report_ocr_failure(stderr, &error, json_output),
            }
        }
        Err(error) => report_ocr_failure(stderr, &error, json_output),
    };
    tracing::info!(
        component = "jchocr",
        event = "ocr_cli_completed",
        exit_code = code,
        elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
        "图片 OCR 命令结束"
    );
    jchtools_foundation::logging::flush_before_exit();
    code
}

fn print_stdout_to(
    stdout: &mut dyn Write,
    stderr: &mut dyn ErrorOutput,
    init_diagnostics: &dyn Fn() -> logging::FlushOnDrop,
    bytes: &[u8],
    json_output: bool,
    cancel: Option<&AtomicBool>,
) -> i32 {
    let mut write = || {
        write_output(stdout, bytes, cancel)
            .map_err(|error| ("stdout_write", error))
            .and_then(|()| stdout.flush().map_err(|error| ("stdout_flush", error)))
    };
    let (stage, error) = match cancel {
        Some(cancel) => match cancel::with_io(cancel, "stdout", write) {
            Ok(Ok(())) => return 0,
            Ok(Err(error)) => error,
            Err(error) => return report_ocr_failure(stderr, &error, json_output),
        },
        None => match write() {
            Ok(()) => return 0,
            Err(error) => error,
        },
    };
    // 正常的帮助/版本不初始化日志；只有输出失败才接入。
    let _diagnostics = cancel.is_none().then(init_diagnostics);
    let span = logging::operation_span("jchocr", "stdout");
    let _entered = span.enter();
    tracing::error!(
        component = "jchocr",
        event = "ocr_cli_failed",
        stage,
        error_type = ?error.kind(),
        error_code = error.raw_os_error(),
        exit_code = 1,
        "无法写入标准输出，请检查输出管道或重定向目标"
    );
    report(
        stderr,
        &Failure::new(1, "runtime", "无法写入标准输出，请检查输出管道或重定向目标"),
        json_output,
    )
}

fn report_ocr_failure(stderr: &mut dyn ErrorOutput, error: &Failure, json_output: bool) -> i32 {
    tracing::error!(
        component = "jchocr",
        event = "ocr_cli_failed",
        stage = error.stage,
        reason = error.diagnostic_reason,
        error_type = error.kind,
        exit_code = error.code,
        "图片 OCR 命令失败"
    );
    report(stderr, error, json_output)
}

fn write_output(
    stdout: &mut dyn Write,
    mut bytes: &[u8],
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    if let Some(cancel) = cancel {
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if bytes.is_empty() {
                return Ok(());
            }
            match stdout.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    stdout.write_all(bytes)
}
