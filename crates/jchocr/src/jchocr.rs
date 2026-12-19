//! O-33～O-37：通过应用共享截图运行时识别单张图片的控制台客户端。
mod cli;
mod download;
mod xberg;

#[cfg(test)]
mod tests;

use cli::{parse, Command, Failure, Input};
use jchtools_foundation::logging;
use serde_json::json;
use std::ffi::OsString;
use std::io::Write;
use xberg::recognize;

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
"#;

fn report(stderr: &mut dyn Write, error: &Failure, json_output: bool) -> i32 {
    if json_output {
        let _ = writeln!(
            stderr,
            "{}",
            json!({"ok":false,"error_kind":error.kind,"error":error.message})
        );
    } else {
        let _ = writeln!(stderr, "jchocr: {}", error.message);
    }
    error.code
}

/// 执行公开控制台合同；参数不包含程序名。
pub fn run(args: &[OsString]) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_inner(
        args,
        &recognize,
        &logging::init_for_process,
        &mut stdout,
        &mut stderr,
    )
}

fn run_inner(
    args: &[OsString],
    recognize: &dyn Fn(Input) -> Result<String, Failure>,
    init_diagnostics: &dyn Fn() -> logging::FlushOnDrop,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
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
                false,
            );
        }
        Command::Version => {
            return print_stdout_to(
                stdout,
                stderr,
                init_diagnostics,
                concat!("jchocr ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
                json_output,
                false,
            );
        }
        Command::Recognize(input) => input,
    };
    let _flush_on_unwind = init_diagnostics();
    let span = logging::operation_span("jchocr", "ocr");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(
        component = "jchocr",
        event = "ocr_cli_started",
        "图片 OCR 命令开始"
    );
    let result = recognize(input);
    let code = match result {
        Ok(text) if json_output => print_stdout_to(
            stdout,
            stderr,
            init_diagnostics,
            format!("{}\n", json!({"ok":true,"text":text})).as_bytes(),
            true,
            true,
        ),
        Ok(text) => print_stdout_to(
            stdout,
            stderr,
            init_diagnostics,
            text.as_bytes(),
            false,
            true,
        ),
        Err(error) => {
            tracing::error!(
                component = "jchocr",
                event = "ocr_cli_failed",
                stage = error.stage,
                reason = error.diagnostic_reason,
                error_type = error.kind,
                exit_code = error.code,
                "图片 OCR 命令失败"
            );
            report(stderr, &error, json_output)
        }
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
    stderr: &mut dyn Write,
    init_diagnostics: &dyn Fn() -> logging::FlushOnDrop,
    bytes: &[u8],
    json_output: bool,
    diagnostics_started: bool,
) -> i32 {
    let result = stdout
        .write_all(bytes)
        .map_err(|error| ("stdout_write", error))
        .and_then(|()| stdout.flush().map_err(|error| ("stdout_flush", error)));
    let Err((stage, error)) = result else {
        return 0;
    };
    // 正常的帮助/版本不初始化日志；只有输出失败才接入。
    let _diagnostics = (!diagnostics_started).then(|| init_diagnostics());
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
