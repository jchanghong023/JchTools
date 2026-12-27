use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder as _};
use jchtools_markdown::{markdown, markdown_document};
use jchtools_xberg::xberg_runtime;

use super::Item;

#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::engine;
#[cfg(not(test))]
mod engine {
    pub(super) type RuntimeLease = std::fs::File;
    pub(super) use jchtools_foundation::xberg_settings::runtime_work_lease;
    pub(super) use jchtools_assets::runtime_assets::{
        ensure_document_notice, runtime_dir, validate_runtime_dir,
    };
    pub(super) use jchtools_markdown::{
        markdown::supported_document_formats, markdown_document::convert_text,
    };
    pub(super) use jchtools_xberg::xberg_runtime::{request, validate_assets};
}

const CONVERSION_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const SCENE_BUSY: &str = "共享推理正在处理其他任务，稍后重试本次接收";
pub(super) const TEMPORARY_CONVERSION: &str = "本地转换资源暂不可用，稍后重试本次接收";

#[cfg(test)]
#[test]
fn busy_inference_defers_the_entire_batch_without_partial_text() {
    for item in [
        Item::Image(b"\x89PNG\r\n\x1a\n".to_vec()),
        Item::File("scan.pdf".into(), b"%PDF".to_vec()),
    ] {
        let fixture = engine::Fixture {
            formats: ["pdf".into()].into(),
            replies: [Ok(serde_json::json!({"ok": false, "error_kind": "scene_busy"}))].into(),
            documents: [Err("Xberg scene_busy：正在处理".into())].into(),
            ..engine::Fixture::default()
        };
        engine::using(fixture, || {
            assert_eq!(
                render(
                    vec![Item::Text("同一批文字".into()), item],
                    &AtomicBool::new(false)
                ),
                Err(SCENE_BUSY.into())
            );
        });
    }
}

type DocumentRuntime = (PathBuf, BTreeSet<String>);

pub fn render(items: Vec<Item>, cancel: &AtomicBool) -> Result<(String, Vec<String>), String> {
    let multiple_files = items
        .iter()
        .filter(|item| matches!(item, Item::File(..)))
        .take(2)
        .count()
        == 2;
    let mut text = String::new();
    let mut errors = Vec::new();
    let mut document_runtime = None;
    let mut runtime_lease = None;
    for item in items {
        ensure_running(cancel)?;
        match item {
            Item::Text(body) => append_body(&mut text, body, None),
            Item::Image(bytes) => {
                let result = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    ocr_bytes(&bytes, cancel, &mut runtime_lease)
                } else {
                    Err("不是有效的 PNG 图片".into())
                };
                ensure_running(cancel)?;
                match result {
                    Ok(body) => append_body(&mut text, body, None),
                    Err(error) if error == SCENE_BUSY || error == TEMPORARY_CONVERSION => return Err(error),
                    Err(error) => errors.push(format!("剪贴板图片：{error}")),
                }
            }
            Item::File(name, bytes) => {
                if !Item::valid_name(&name) {
                    errors.push(format!("{}：文件名无效", name.escape_debug()));
                    continue;
                }
                let result = convert_file(&name, bytes, &mut document_runtime, &mut runtime_lease, cancel);
                ensure_running(cancel)?;
                match result {
                    Ok((body, warnings)) => {
                        append_body(&mut text, body, multiple_files.then_some(name.as_str()));
                        errors.extend(
                            warnings
                                .into_iter()
                                .map(|warning| format!("{name}：{warning}")),
                        );
                    }
                    Err(error) if error == SCENE_BUSY || error == TEMPORARY_CONVERSION => return Err(error),
                    Err(error) => errors.push(format!("{name}：{error}")),
                }
            }
        }
    }
    ensure_running(cancel)?;
    Ok((text, errors))
}

fn ensure_running(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("已取消剪贴板转换".into());
    }
    Ok(())
}

fn append_body(output: &mut String, body: String, heading: Option<&str>) {
    if heading.is_none() {
        if body.is_empty() {
            return;
        }
        if output.is_empty() {
            *output = body;
            return;
        }
    }
    if !output.is_empty() {
        output.push_str("\n\n");
    }
    if let Some(name) = heading {
        append_heading(output, name);
    }
    output.push_str(&body);
}

fn append_heading(output: &mut String, name: &str) {
    output.push_str("## ");
    for ch in name.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '&' | '!'
        ) {
            output.push('\\');
        }
        output.push(if ch.is_control() { ' ' } else { ch });
    }
    output.push_str("\n\n");
}

fn convert_file(
    name: &str,
    bytes: Vec<u8>,
    document_runtime: &mut Option<Result<DocumentRuntime, String>>,
    runtime_lease: &mut Option<engine::RuntimeLease>,
    cancel: &AtomicBool,
) -> Result<(String, Vec<String>), String> {
    let extension = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp"
    ) {
        return Ok((ocr_bytes(&bytes, cancel, runtime_lease)?, Vec::new()));
    }

    let common_document = markdown::is_common_document_format(&extension);
    let bytes = if common_document {
        bytes
    } else {
        match decode_text(bytes) {
            Ok(text) => return Ok((text, Vec::new())),
            Err(_) if matches!(extension.as_str(), "md" | "markdown" | "txt") => {
                return Err("不是可读取的 UTF-8 或带字节顺序标记的 UTF-16 文本".into());
            }
            Err(bytes) => bytes,
        }
    };
    // 临时路径仅使用本机生成的目录和固定文件名，扩展名也不能引入路径语法。
    if extension.is_empty() || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err("不支持此文件格式".into());
    }
    ensure_running(cancel)?;
    acquire_runtime(runtime_lease)?;
    let (root, formats) = document_runtime
        .get_or_insert_with(|| document_runtime_for_batch(cancel))
        .as_ref()
        .map_err(|error| {
            if common_document {
                format!("文档转换不可用：{error}")
            } else {
                format!("无法确认是否支持此文件格式：{error}")
            }
        })?;
    if !formats.contains(&extension) {
        return Err("不支持此文件格式".into());
    }

    ensure_running(cancel)?;
    let (temp, path) = stage_document(&extension, &bytes).map_err(|_| TEMPORARY_CONVERSION)?;
    drop(bytes);
    let result = engine::convert_text(
        &path,
        root,
        &markdown_document::Deadline::new(CONVERSION_TIMEOUT),
        cancel,
    )
    .map_err(|error| {
        if error.starts_with("Xberg scene_busy：") {
            SCENE_BUSY.into()
        } else {
            format!("文档转换失败：{error}")
        }
    });
    if let Err(error) = temp.close() {
        tracing::warn!(
            event = "cross_clipboard_document_cleanup_failed",
            path = %path.display(),
            error_code = error.raw_os_error(),
            error_kind = ?error.kind(),
            "无法清理接收文档临时文件"
        );
    }
    result
}

fn stage_document(extension: &str, bytes: &[u8]) -> Result<(tempfile::TempDir, PathBuf), String> {
    let temp = tempfile::Builder::new()
        .prefix("jch-clipboard-document-")
        .rand_bytes(16)
        .tempdir()
        .map_err(|error| format!("无法建立文档转换临时目录：{error}"))?;
    let path = std::path::absolute(temp.path().join(format!("input.{extension}")))
        .map_err(|error| format!("无法解析临时文件路径：{error}"))?;
    tracing::debug!(
        event = "cross_clipboard_document_stage_started",
        path = %path.display(),
        bytes = bytes.len(),
        "暂存接收文档以供本地转换"
    );
    fs::write(&path, bytes).map_err(|error| {
        tracing::warn!(
            event = "cross_clipboard_document_stage_failed",
            path = %path.display(),
            error_code = error.raw_os_error(),
            error_kind = ?error.kind(),
            "暂存接收文档失败"
        );
        format!("无法写入文档转换临时文件：{error}")
    })?;
    tracing::debug!(
        event = "cross_clipboard_document_stage_completed",
        path = %path.display(),
        bytes = bytes.len(),
        "已暂存接收文档"
    );
    Ok((temp, path))
}

fn document_runtime_for_batch(cancel: &AtomicBool) -> Result<DocumentRuntime, String> {
    let root = engine::runtime_dir()?;
    engine::validate_runtime_dir(&root)?;
    engine::ensure_document_notice()?;
    ensure_running(cancel)?;
    let formats = engine::supported_document_formats(&root, cancel)?;
    Ok((root, formats))
}

fn binary_byte(byte: u8) -> bool {
    byte.is_ascii_control() && !matches!(byte, b'\t' | b'\n' | b'\r' | 0x0c)
}

fn decode_text(bytes: Vec<u8>) -> Result<String, Vec<u8>> {
    if let [first, second, rest @ ..] = bytes.as_slice() {
        if matches!((*first, *second), (0xff, 0xfe) | (0xfe, 0xff)) {
            let little_endian = *first == 0xff;
            let (units, remainder) = rest.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(bytes);
            }
            let text: Option<String> = char::decode_utf16(units.iter().map(|&pair| {
                if little_endian {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            }))
            .map(|ch| {
                ch.ok()
                    .filter(|ch| !ch.is_ascii() || !binary_byte(*ch as u8))
            })
            .collect();
            return text.ok_or(bytes);
        }
    }
    if bytes.iter().copied().any(binary_byte) {
        return Err(bytes);
    }
    let mut text = String::from_utf8(bytes).map_err(std::string::FromUtf8Error::into_bytes)?;
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(text)
}

pub fn clipboard_png(pixels: &arboard::ImageData<'_>) -> Result<Vec<u8>, String> {
    let invalid = || "剪贴板图片的尺寸或像素数据无效".to_string();
    let width = u32::try_from(pixels.width).map_err(|_| invalid())?;
    let height = u32::try_from(pixels.height).map_err(|_| invalid())?;
    let expected = pixels
        .width
        .checked_mul(pixels.height)
        .and_then(|n| n.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(pixels.bytes.len()) {
        return Err(invalid());
    }
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels.bytes, width, height, ExtendedColorType::Rgba8)
        .map_err(|error| format!("无法读取剪贴板图片：{error}"))?;
    Ok(png)
}

fn acquire_runtime(lease: &mut Option<engine::RuntimeLease>) -> Result<(), String> {
    if lease.is_none() {
        *lease = Some(engine::runtime_work_lease().map_err(|_| TEMPORARY_CONVERSION)?);
    }
    Ok(())
}

fn ocr_bytes(
    bytes: &[u8],
    cancel: &AtomicBool,
    lease: &mut Option<engine::RuntimeLease>,
) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("图片为空".into());
    }
    acquire_runtime(lease)?;
    let root = engine::runtime_dir()?;
    engine::validate_assets(&root, "snapshot")
        .map_err(|error| format!("图片 OCR 不可用，请在设置中检查 Xberg 截图资产：{error}"))?;
    ensure_running(cancel)?;
    let request =
        serde_json::json!({"command": "ocr_snapshot", "image_base64": STANDARD.encode(bytes)});
    let response = engine::request(&root, request, CONVERSION_TIMEOUT, cancel)
        .map_err(|error| format!("图片 OCR 失败：{error}"))?;
    if response["error_kind"] == "scene_busy" {
        return Err(SCENE_BUSY.into());
    }
    let mut response = xberg_runtime::checked(response)
        .map_err(|error| format!("图片 OCR 失败：{error}"))?;
    if response["error_kind"] == "no_text" {
        return Ok(String::new());
    }
    match response.get_mut("text").map(serde_json::Value::take) {
        Some(serde_json::Value::String(text)) => Ok(text),
        _ => Err("Xberg 图片 OCR 响应缺少正文".into()),
    }
}
