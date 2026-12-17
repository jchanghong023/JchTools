use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder as _};
use jchtools_markdown::{markdown, markdown_assets, markdown_document};
use jchtools_xberg::xberg_runtime;

#[cfg(test)]
mod tests;

const CONVERSION_TIMEOUT: Duration = Duration::from_secs(600);

type DocumentRuntime = (PathBuf, BTreeSet<String>);

pub(super) fn files(paths: Vec<PathBuf>) -> (String, Vec<String>) {
    let multiple = paths.len() > 1;
    let mut text = String::new();
    let mut errors = Vec::new();
    let mut document_runtime = None;
    for path in paths {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        match convert_file(&path, &mut document_runtime) {
            Ok((body, warnings)) => {
                if multiple {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    append_heading(&mut text, &name);
                    text.push_str(&body);
                } else {
                    text = body;
                }
                errors.extend(
                    warnings
                        .into_iter()
                        .map(|warning| format!("{name}：{warning}")),
                );
            }
            Err(error) => errors.push(format!("{name}：{error}")),
        }
    }
    (text, errors)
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
    path: &Path,
    document_runtime: &mut Option<Result<DocumentRuntime, String>>,
) -> Result<(String, Vec<String>), String> {
    let metadata = fs::metadata(path).map_err(|error| format!("无法读取文件：{error}"))?;
    if metadata.is_dir() {
        return Err("不支持文件夹，请选择文件".into());
    }
    if !metadata.is_file() {
        return Err("不支持此文件类型".into());
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp"
    ) {
        let bytes = fs::read(path).map_err(|error| format!("无法读取图片：{error}"))?;
        return Ok((ocr_bytes(&bytes)?, Vec::new()));
    }

    let common_document = markdown::is_common_document_format(&extension);
    if !common_document {
        if let Some(text) = read_plain_text(path)? {
            return Ok((text, Vec::new()));
        }
        if matches!(extension.as_str(), "md" | "markdown" | "txt") {
            return Err("不是可读取的 UTF-8 或带字节顺序标记的 UTF-16 文本".into());
        }
    }
    if extension.is_empty() {
        return Err("不支持此文件格式".into());
    }
    let (root, formats) = document_runtime
        .get_or_insert_with(document_runtime_for_batch)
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
    let absolute =
        std::path::absolute(path).map_err(|error| format!("无法解析文件路径：{error}"))?;
    markdown_document::convert_text(
        &absolute,
        root,
        &markdown_document::Deadline::new(CONVERSION_TIMEOUT),
    )
    .map_err(|error| format!("文档转换失败：{error}"))
}

fn document_runtime_for_batch() -> Result<DocumentRuntime, String> {
    let root = markdown_assets::runtime_dir()?;
    markdown_assets::validate_runtime_dir(&root)?;
    markdown_assets::ensure_document_notice()?;
    let formats = markdown::supported_document_formats(&root)?;
    Ok((root, formats))
}

fn read_plain_text(path: &Path) -> Result<Option<String>, String> {
    let read_error = |error| format!("无法读取文件：{error}");
    let mut file = BufReader::new(File::open(path).map_err(read_error)?);
    let sample = file.fill_buf().map_err(read_error)?;
    if !sample.starts_with(&[0xff, 0xfe]) && !sample.starts_with(&[0xfe, 0xff]) {
        if sample.iter().copied().any(binary_byte) {
            return Ok(None);
        }
        if let Err(error) = std::str::from_utf8(sample) {
            if error.error_len().is_some() {
                return Ok(None);
            }
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    Ok(decode_text(bytes))
}

fn binary_byte(byte: u8) -> bool {
    byte.is_ascii_control() && !matches!(byte, b'\t' | b'\n' | b'\r' | 0x0c)
}

fn decode_text(bytes: Vec<u8>) -> Option<String> {
    if let [first, second, rest @ ..] = bytes.as_slice() {
        if matches!((*first, *second), (0xff, 0xfe) | (0xfe, 0xff)) {
            let little_endian = *first == 0xff;
            let (units, remainder) = rest.as_chunks::<2>();
            if !remainder.is_empty() {
                return None;
            }
            return char::decode_utf16(units.iter().map(|&pair| {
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
        }
    }
    if bytes.iter().copied().any(binary_byte) {
        return None;
    }
    let mut text = String::from_utf8(bytes).ok()?;
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Some(text)
}

pub(super) fn image(pixels: &arboard::ImageData<'_>) -> Result<String, String> {
    let png = clipboard_png(pixels)?;
    ocr_bytes(&png)
}

fn clipboard_png(pixels: &arboard::ImageData<'_>) -> Result<Vec<u8>, String> {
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

fn ocr_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("图片为空".into());
    }
    let root = markdown_assets::runtime_dir()?;
    xberg_runtime::validate_assets(&root, "snapshot")
        .map_err(|error| format!("图片 OCR 不可用，请在设置中检查 Xberg 截图资产：{error}"))?;
    let mut request = serde_json::json!({"command": "ocr_snapshot"});
    request["image_base64"] = serde_json::Value::String(STANDARD.encode(bytes));
    let mut response =
        xberg_runtime::request(&root, request, CONVERSION_TIMEOUT, &AtomicBool::new(false))
            .and_then(xberg_runtime::checked)
            .map_err(|error| format!("图片 OCR 失败：{error}"))?;
    if response["error_kind"] == "no_text" {
        return Ok(String::new());
    }
    match response.get_mut("text").map(serde_json::Value::take) {
        Some(serde_json::Value::String(text)) => Ok(text),
        _ => Err("Xberg 图片 OCR 响应缺少正文".into()),
    }
}
