//! O-33～O-37：通过应用共享截图运行时识别单张图片的控制台客户端。
mod cli;
mod download;
mod xberg;

#[cfg(test)]
mod tests;

use cli::{parse, Command, Failure};
use serde_json::json;
use std::ffi::OsString;
use std::io::Write;
use xberg::recognize;

#[cfg(test)]
use cli::Input;
#[cfg(all(test, windows, feature = "test-hooks"))]
use download::fetch_image;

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

fn report(error: &Failure, json_output: bool) -> i32 {
    let mut stderr = std::io::stderr().lock();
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
    // 即使其他参数无效，也按 --json 格式输出错误。
    let json_output = args.iter().any(|arg| arg == "--json");
    let command = match parse(args) {
        Ok(command) => command,
        Err(error) => return report(&error, json_output),
    };
    let input = match command {
        Command::Help => return print_stdout(HELP.as_bytes(), json_output),
        Command::Version => {
            return print_stdout(
                concat!("jchocr ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
                json_output,
            )
        }
        Command::Recognize(input) => input,
    };
    if let Some(guard) = jchtools_foundation::xberg_settings::state_dir()
        .ok()
        .as_deref()
        .and_then(jchtools_foundation::logging::init)
    {
        jchtools_foundation::logging::hold_for_process(guard);
    }
    let _flush_on_unwind = jchtools_foundation::logging::FlushOnDrop;
    let span = jchtools_foundation::logging::operation_span("jchocr", "ocr");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(
        component = "jchocr",
        event = "ocr_cli_started",
        "图片 OCR 命令开始"
    );
    let result = recognize(input);
    let code = match result {
        Ok(text) if json_output => print_stdout(
            format!("{}\n", json!({"ok":true,"text":text})).as_bytes(),
            true,
        ),
        Ok(text) => print_stdout(text.as_bytes(), false),
        Err(error) => {
            tracing::error!(
                component = "jchocr",
                event = "ocr_cli_failed",
                error_type = error.kind,
                exit_code = error.code,
                "图片 OCR 命令失败"
            );
            report(&error, json_output)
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

fn print_stdout(bytes: &[u8], json_output: bool) -> i32 {
    let mut stdout = std::io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => 0,
        Err(_) => report(
            &Failure::new(1, "runtime", "无法写入标准输出，请检查输出管道或重定向目标"),
            json_output,
        ),
    }
}
