use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const PDF: &[&str] = &["pdf"];
const OFFICE: &[&str] = &[
    "doc", "docx", "docm", "dot", "dotx", "dotm", "ppt", "pptx", "pptm", "pps", "ppsx", "pot",
    "potx", "potm", "xls", "xlsx", "xlsm", "xlsb", "xlt", "xltx", "xltm", "xla", "xlam", "odt",
    "ods", "odp",
];
const IMAGES: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "jp2", "j2k", "j2c", "jpx", "jpm",
    "mj2", "jbig2", "jb2", "pnm", "pbm", "pgm", "ppm",
];
pub(super) const MEDIA: &[&str] = &["mp4", "m4a"];

/// 常用需解析的文档与图片。是否可转换仍由当前引擎格式清单决定。
pub fn is_common_document_format(extension: &str) -> bool {
    PDF.contains(&extension)
        || OFFICE.contains(&extension)
        || IMAGES.contains(&extension)
        || matches!(extension, "epub" | "rtf")
}

const DOCUMENT_GROUPS: &[FormatGroup] = &[
    FormatGroup::Pdf,
    FormatGroup::Office,
    FormatGroup::Images,
    FormatGroup::Other,
];

pub fn file_groups(path: &Path) -> Result<&'static [FormatGroup], &'static str> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .ok_or("不支持该文件格式：缺少有效的文件扩展名")?;
    if MEDIA.iter().any(|name| ext.eq_ignore_ascii_case(name)) {
        Ok(&[FormatGroup::Media])
    } else {
        // 文档的分组还取决于引擎报告的 MIME，不能只凭扩展名预先排除。
        Ok(DOCUMENT_GROUPS)
    }
}

pub fn supported_document_formats(
    runtime_dir: &Path,
    cancel: &AtomicBool,
) -> Result<BTreeSet<String>, String> {
    supported_formats(runtime_dir, DOCUMENT_GROUPS, cancel)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FormatGroup {
    Pdf,
    Office,
    Images,
    Media,
    Other,
}

/// T-08/XB-09/XB-26：格式能力取自当前选中的共享引擎，不用发布清单限制
/// 用户替换后的引擎。纯媒体任务仍只处理固定 MP4/M4A，不依赖文档格式能力。
pub(super) fn supported_formats(
    runtime_dir: &Path,
    groups: &[FormatGroup],
    cancel: &AtomicBool,
) -> Result<BTreeSet<String>, String> {
    let mut selected = BTreeSet::new();
    if groups.iter().any(|group| *group != FormatGroup::Media) {
        let response = crate::engine::request(
            runtime_dir,
            serde_json::json!({"command": "formats"}),
            Duration::from_secs(15),
            cancel,
        )
        .and_then(jchtools_xberg::xberg_runtime::checked)?;
        let rows = response
            .get("formats")
            .and_then(serde_json::Value::as_array)
            .ok_or("Xberg 格式清单协议异常：formats 必须是数组")?;
        for required in ["pdf", "docx", "pptx", "xlsx"] {
            if !rows.iter().any(|row| {
                row.get("extension")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|extension| {
                        extension
                            .trim_start_matches('.')
                            .eq_ignore_ascii_case(required)
                    })
            }) {
                return Err(format!("当前 Xberg 不支持必需文档格式：{required}"));
            }
        }
        selected = parse_format_rows(rows, groups);
    }
    if groups.contains(&FormatGroup::Media) {
        selected.extend(MEDIA.iter().map(|extension| (*extension).to_string()));
    }
    Ok(selected)
}

/// 直接读取共享响应中的格式行，不序列化再解析同一份 JSON。
pub(super) fn parse_format_rows(
    rows: &[serde_json::Value],
    groups: &[FormatGroup],
) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    for row in rows {
        let Some(extension) = row.get("extension").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let extension = extension.trim_start_matches('.').to_ascii_lowercase();
        if extension.is_empty() || extension.contains('.') {
            continue;
        }
        let mime = row
            .get("mime_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if selected_xberg_extension(&extension, mime, groups) {
            selected.insert(extension);
        }
    }
    selected
}

pub(super) fn selected_xberg_extension(
    extension: &str,
    mime: &str,
    groups: &[FormatGroup],
) -> bool {
    if (mime.starts_with("audio/") || mime.starts_with("video/")) && !MEDIA.contains(&extension) {
        return false;
    }
    groups.contains(&classify_format(extension, mime))
}

fn classify_format(extension: &str, mime: &str) -> FormatGroup {
    if PDF.contains(&extension) {
        FormatGroup::Pdf
    } else if OFFICE.contains(&extension)
        || mime.contains("wordprocessing")
        || mime.contains("spreadsheet")
        || mime.contains("presentation")
        || mime.contains("opendocument")
    {
        FormatGroup::Office
    } else if MEDIA.contains(&extension) {
        FormatGroup::Media
    } else if IMAGES.contains(&extension) || mime.starts_with("image/") {
        FormatGroup::Images
    } else {
        FormatGroup::Other
    }
}
