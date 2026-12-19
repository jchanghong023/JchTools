use super::{clipboard_png, render, stage_document, Item};
use std::borrow::Cow;
use std::fs;
use std::sync::atomic::AtomicBool;

#[test]
fn file_batch_keeps_text_in_order_despite_per_file_failures() {
    let items = vec![
        Item::File("a.rs".into(), b"  fn main() {}\r\n".to_vec()),
        Item::File("../escape.txt".into(), b"not imported".to_vec()),
        Item::File("binary".into(), vec![b'A', 0, b'B']),
        Item::File(
            "notes.MD".into(),
            "# 标题\n\n**Markdown**  ".as_bytes().to_vec(),
        ),
        Item::File("broken.txt".into(), vec![0xff]),
    ];

    let (text, errors) = render(items, &AtomicBool::new(false)).unwrap();

    assert_eq!(
        text,
        "## a.rs\n\n  fn main() {}\r\n\n\n## notes.MD\n\n# 标题\n\n**Markdown**  "
    );
    assert!(matches!(errors.as_slice(), [unsafe_name, binary, broken]
        if unsafe_name == "../escape.txt：文件名无效"
        && binary == "binary：不支持此文件格式"
        && broken.starts_with("broken.txt：不是可读取的")));
}

#[test]
fn mixed_items_keep_order_and_do_not_replace_duplicate_names() {
    let items = vec![
        Item::Text("  开头\r\n".into()),
        Item::File(
            "notes[1].md".into(),
            b"[link](https://example.invalid/)".to_vec(),
        ),
        Item::Image(b"not a PNG".to_vec()),
        Item::Text(" 中间 ".into()),
        Item::File("notes[1].md".into(), b"  second  ".to_vec()),
        Item::Text("\r\n末尾  ".into()),
    ];

    let (text, errors) = render(items, &AtomicBool::new(false)).unwrap();

    assert_eq!(
        text,
        concat!(
            "  开头\r\n\n\n## notes\\[1\\].md\n\n[link](https://example.invalid/)",
            "\n\n 中间 \n\n## notes\\[1\\].md\n\n  second  \n\n\r\n末尾  "
        )
    );
    assert_eq!(errors, ["剪贴板图片：不是有效的 PNG 图片"]);
}

#[test]
fn cancelled_render_does_not_return_clipboard_text() {
    let items = vec![Item::Text("不要覆盖剪贴板".into())];
    assert_eq!(
        render(items, &AtomicBool::new(true)).unwrap_err(),
        "已取消剪贴板转换"
    );
}

#[test]
fn staged_documents_with_same_extension_are_isolated_and_cleaned() {
    let (first, first_path) = stage_document("pdf", b"first document").unwrap();
    let (second, second_path) = stage_document("pdf", b"second document").unwrap();
    assert_eq!(fs::read(&first_path).unwrap().as_slice(), b"first document");
    first.close().unwrap();
    assert!(!first_path.exists());
    assert_eq!(
        fs::read(second_path).unwrap().as_slice(),
        b"second document"
    );
    second.close().unwrap();
}

#[test]
fn single_extensionless_source_preserves_text_and_has_no_heading() {
    let original = "all:\r\n\t@echo 你好  \r\n";
    let mut data = vec![0xfe, 0xff];
    data.extend(original.encode_utf16().flat_map(u16::to_be_bytes));

    let (text, errors) = render(
        vec![Item::File("Makefile".into(), data)],
        &AtomicBool::new(false),
    )
    .unwrap();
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
    let error = clipboard_png(&arboard::ImageData {
        width: 2,
        height: 1,
        bytes: Cow::Borrowed(&[255; 4]),
    })
    .unwrap_err();
    assert!(error.contains("像素数据无效"));
}
