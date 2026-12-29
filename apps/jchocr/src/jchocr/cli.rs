use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use super::cancel;

#[derive(Debug)]
pub(super) enum Input {
    File(PathBuf),
    Url(String),
    Stdin,
    Base64(OsString),
}

#[derive(Debug)]
pub(super) enum Command {
    Help,
    Version,
    Recognize(Input),
}

#[derive(Debug)]
pub(super) struct Failure {
    pub(super) code: i32,
    pub(super) kind: &'static str,
    pub(super) message: String,
    pub(super) stage: &'static str,
    pub(super) diagnostic_reason: Option<&'static str>,
}

impl Failure {
    pub(super) fn new(code: i32, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            kind,
            message: message.into(),
            stage: "recognize",
            diagnostic_reason: None,
        }
    }

    pub(super) fn at(mut self, stage: &'static str, reason: &'static str) -> Self {
        self.stage = stage;
        self.diagnostic_reason = Some(reason);
        self
    }
    fn usage(message: &str) -> Self {
        Self::new(2, "usage", format!("{message}。查看用法：jchocr --help"))
    }
    pub(super) fn input(message: &str) -> Self {
        Self::new(2, "input", message)
    }
}

pub(super) fn parse(args: &[OsString]) -> Result<Command, Failure> {
    let mut input = None;
    let mut information = None;
    let mut json_seen = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let next_input = match arg.to_str() {
            Some("--json") if !json_seen => {
                json_seen = true;
                continue;
            }
            Some("--help" | "help" | "--version") => {
                if information.is_some() {
                    return Err(Failure::usage(
                        "--help、help 和 --version 只能选一个，不能重复",
                    ));
                }
                information = Some(if arg == "--version" {
                    Command::Version
                } else {
                    Command::Help
                });
                continue;
            }
            Some("--stdin") => Input::Stdin,
            Some("--base64") => Input::Base64(args.next().cloned().ok_or_else(|| {
                Failure::usage("--base64 后需要一个值；从标准输入读取请用 --base64 -")
            })?),
            Some("--json") => return Err(Failure::usage("--json 只需指定一次")),
            Some(value) if value.starts_with('-') => {
                return Err(Failure::usage("未知选项，请检查选项名称"))
            }
            Some(value) if value.contains("://") => {
                let url = url::Url::parse(value)
                    .map_err(|_| Failure::input("图片 URL 无效，请提供完整的 HTTP(S) 地址"))?;
                if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                    return Err(Failure::input("请使用包含主机名的 HTTP 或 HTTPS 图片地址"));
                }
                Input::Url(url.to_string())
            }
            _ => {
                let path = PathBuf::from(arg);
                if !path.is_absolute() {
                    return Err(Failure::input(
                        "不接受相对路径，请提供图片的绝对路径，或用 --stdin 传入图片字节",
                    ));
                }
                Input::File(path)
            }
        };
        if input.replace(next_input).is_some() {
            return Err(Failure::usage(
                "检测到多个输入，每次只能识别一张图片，请分开调用",
            ));
        }
    }
    if let Some(command) = information {
        if input.is_some() {
            return Err(Failure::usage("查看帮助或版本时请移除图片输入"));
        }
        return Ok(command);
    }
    input.map(Command::Recognize).ok_or_else(|| {
        Failure::usage("缺少图片，请提供绝对路径、HTTP(S) URL、--stdin 或 --base64 值")
    })
}

fn check_size(size: u64, limit: u64, source: &'static str) -> Result<(), Failure> {
    if size <= limit {
        return Ok(());
    }
    tracing::warn!(
        component = "jchocr",
        event = "ocr_input_rejected",
        stage = "input_read",
        source,
        bytes = size,
        limit,
        reason = "message_budget_exceeded",
        "图片超过共享协议容量预算"
    );
    Err(Failure::new(
        2,
        "input",
        format!("图片超过共享引擎通信上限（{limit} 字节），请压缩图片后重试"),
    )
    .at("input_read", "message_budget_exceeded"))
}

fn read_stdin(reader: impl Read, limit: u64, source: &'static str) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<base64::DecodeError>())
            {
                return Failure::input(
                    "Base64 无效，请传入完整的标准 Base64 文本，不要包含 data: URL 前缀",
                )
                .at("input_decode", "invalid_base64");
            }
            tracing::error!(
                event = "ocr_stdin_read_failed",
                stage = "input_read",
                error_type = ?error.kind(),
                error_code = error.raw_os_error(),
                "无法从标准输入读取图片"
            );
            Failure::input("无法从标准输入读取图片").at("input_read", "stdin")
        })?;
    check_size(bytes.len() as u64, limit, source)?;
    Ok(bytes)
}

// 流式去除空白，避免在解码前保留整份 Base64 文本。
struct Base64Text<'a>(&'a mut dyn Read);

impl Read for Base64Text<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let count = self.0.read(buf)?;
            if count == 0 {
                return Ok(0);
            }
            let mut kept = 0;
            for index in 0..count {
                if !buf[index].is_ascii_whitespace() {
                    buf[kept] = buf[index];
                    kept += 1;
                }
            }
            if kept != 0 {
                return Ok(kept);
            }
        }
    }
}

fn decode_base64(reader: &mut dyn Read, limit: u64) -> Result<Vec<u8>, Failure> {
    read_stdin(
        DecoderReader::new(Base64Text(reader), &STANDARD),
        limit,
        "base64",
    )
}

pub(super) fn local_bytes(input: Input, cancel: &AtomicBool) -> Result<Vec<u8>, Failure> {
    match &input {
        Input::Stdin => read_input_stream(input, &mut std::io::stdin().lock(), cancel),
        Input::Base64(value) if value == "-" => {
            read_input_stream(input, &mut std::io::stdin().lock(), cancel)
        }
        Input::File(_) => cancel::with_io(cancel, "input_read", || {
            local_bytes_with(input, &mut std::io::empty())
        })?,
        _ => local_bytes_with(input, &mut std::io::empty()),
    }
}

pub(super) fn read_input_stream(
    input: Input,
    stdin: &mut dyn Read,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, Failure> {
    cancel::with_io(cancel, "input_read", || {
        local_bytes_with(input, &mut cancel::reader(stdin, cancel))
    })?
}

pub(super) fn local_bytes_with(input: Input, stdin: &mut dyn Read) -> Result<Vec<u8>, Failure> {
    local_bytes_from(input, stdin, std::fs::File::open, super::MAX_IMAGE_BYTES)
}

pub(super) fn local_bytes_from(
    input: Input,
    stdin: &mut dyn Read,
    open_file: impl FnOnce(PathBuf) -> std::io::Result<std::fs::File>,
    limit: u64,
) -> Result<Vec<u8>, Failure> {
    match input {
        Input::File(path) => {
            let started = std::time::Instant::now();
            let operation_id = jchtools_foundation::logging::new_operation_id();
            tracing::debug!(component = "jchocr", event = "image_file_read_started", %operation_id, "读取本地图片");
            let file_error = |error: std::io::Error| {
                tracing::warn!(component = "jchocr", event = "image_file_read_failed", %operation_id, error_type = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "本地图片读取失败");
                Failure::input(match error.kind() {
                    std::io::ErrorKind::NotFound => "找不到图片文件，请检查路径和文件名",
                    std::io::ErrorKind::PermissionDenied => {
                        "无法访问图片，请确认路径指向文件且有读取权限"
                    }
                    _ => "无法读取图片文件，请检查文件是否可访问",
                })
                .at("input_read", "local_image")
            };
            let file = open_file(path).map_err(file_error)?;
            let size = file.metadata().map_err(file_error)?.len();
            check_size(size, limit, "file")?;
            let mut bytes = Vec::with_capacity(usize::try_from(size + 1).unwrap_or_default());
            file.take(limit + 1)
                .read_to_end(&mut bytes)
                .map_err(file_error)?;
            check_size(bytes.len() as u64, limit, "file")?;
            tracing::debug!(component = "jchocr", event = "image_file_read_completed", %operation_id, bytes = bytes.len(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "本地图片读取完成");
            Ok(bytes)
        }
        Input::Stdin => read_stdin(stdin, limit, "stdin"),
        Input::Base64(value) if value == "-" => decode_base64(stdin, limit),
        Input::Base64(value) => {
            let text = value.to_str().ok_or_else(|| {
                Failure::input("Base64 输入必须使用 ASCII 字符")
                    .at("input_decode", "base64_encoding")
            })?;
            decode_base64(&mut text.as_bytes(), limit)
        }
        Input::Url(_) => unreachable!("URL 输入在 Xberg 预检后下载"),
    }
}
