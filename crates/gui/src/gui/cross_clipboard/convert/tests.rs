use super::{clipboard_png, files};
use std::borrow::Cow;
use std::fs;

#[test]
fn file_batch_keeps_text_in_order_despite_per_file_failures() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("a.rs");
    let markdown = root.join("notes.MD");
    let binary = root.join("binary");
    let folder = root.join("nested");
    let missing = root.join("missing.txt");
    fs::write(&source, "  fn main() {}\r\n").unwrap();
    fs::write(&markdown, "# 标题\n\n**Markdown**  ").unwrap();
    fs::write(&binary, [b'A', 0, b'B']).unwrap();
    fs::create_dir(&folder).unwrap();

    let (text, errors) = files(vec![source, folder, binary, markdown, missing]);

    assert_eq!(
        text,
        "## a.rs\n\n  fn main() {}\r\n\n\n## notes.MD\n\n# 标题\n\n**Markdown**  "
    );
    assert!(matches!(errors.as_slice(), [folder, binary, missing]
        if folder.starts_with("nested：不支持文件夹")
        && binary == "binary：不支持此文件格式"
        && missing.starts_with("missing.txt：无法读取文件")));
}

#[test]
fn single_extensionless_source_preserves_text_and_has_no_heading() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Makefile");
    let original = "all:\r\n\t@echo 你好  \r\n";
    let mut data = vec![0xfe, 0xff];
    data.extend(original.encode_utf16().flat_map(u16::to_be_bytes));
    fs::write(&source, data).unwrap();

    let (text, errors) = files(vec![source]);
    assert_eq!(text, original);
    assert_eq!(errors, Vec::<String>::new());
}

#[test]
fn clipboard_image_encoding_preserves_rgba_pixels() {
    let rgba = [240, 120, 0, 255, 0, 12, 220, 128];
    let png = clipboard_png(&arboard::ImageData {
        width: 2,
        height: 1,
        bytes: Cow::Borrowed(&rgba),
    })
    .unwrap();
    let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .unwrap()
        .into_rgba8();
    assert_eq!(decoded.dimensions(), (2, 1));
    assert_eq!(decoded.as_raw().as_slice(), &rgba[..]);
}

#[test]
fn malformed_clipboard_image_reports_error_instead_of_panicking() {
    let error = super::image(&arboard::ImageData {
        width: 2,
        height: 1,
        bytes: Cow::Borrowed(&[255; 4]),
    })
    .unwrap_err();
    assert!(error.contains("像素数据无效"));
}
