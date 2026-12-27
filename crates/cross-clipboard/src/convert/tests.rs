use super::{
    append_body, append_heading, binary_byte, clipboard_png, decode_text, ocr_bytes, render,
    stage_document, Item,
};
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

#[test]
fn decode_text_handles_utf8_and_bom_transparent_utf16() {
    assert_eq!(decode_text(Vec::new()).unwrap(), "");
    assert_eq!(
        decode_text(b"plain\ttext\r\n\x0c".to_vec()).unwrap(),
        "plain\ttext\r\n\x0c"
    );
    assert_eq!(decode_text(vec![0xef, 0xbb, 0xbf, b'a']).unwrap(), "a");
    assert_eq!(decode_text(vec![0xef, 0xbb, 0xbf]).unwrap(), "");

    let utf16le = |text: &str| {
        let mut data = vec![0xff, 0xfe];
        data.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        data
    };
    let utf16be = |text: &str| {
        let mut data = vec![0xfe, 0xff];
        data.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        data
    };
    assert_eq!(decode_text(utf16le("你好\r\n")).unwrap(), "你好\r\n");
    assert_eq!(decode_text(utf16be("你好")).unwrap(), "你好");
    assert_eq!(decode_text(vec![0xff, 0xfe]).unwrap(), "");
}

#[test]
fn decode_text_rejects_binary_inside_and_outside_utf16() {
    for bytes in [
        vec![b'a', 0, b'b'],
        vec![b'a', 0x1b, b'b'],
        vec![0xff],
        vec![b'\x01'],
    ] {
        assert!(decode_text(bytes.clone()).is_err(), "{bytes:?}");
        assert_eq!(decode_text(bytes.clone()).unwrap_err(), bytes);
    }
    // UTF-16 载荷中同样不接受 ASCII 控制字符（含 0x01）。
    let mut data = vec![0xff, 0xfe];
    data.extend([1u16, 0x4f60].into_iter().flat_map(u16::to_le_bytes));
    assert!(decode_text(data.clone()).is_err());
    // 奇数尾字节与孤立代理项都无法解码，原样退回。
    let mut odd = vec![0xff, 0xfe, b'a'];
    assert_eq!(decode_text(odd.clone()).unwrap_err(), odd);
    odd = vec![0xff, 0xfe];
    odd.extend(0xd800u16.to_le_bytes());
    assert!(decode_text(odd).is_err());
}

#[test]
fn binary_byte_allowlist_matches_decode_rules() {
    for byte in [0u8, 1, 0x1b, 0x7f] {
        assert!(binary_byte(byte), "{byte}");
    }
    for byte in [b'\t', b'\n', b'\r', 0x0c, b'a', 0x80, b' '] {
        assert!(!binary_byte(byte), "{byte}");
    }
}

#[test]
fn append_body_and_heading_escape_markdown_and_flatten_controls() {
    let mut out = String::new();
    append_body(&mut out, String::new(), None);
    assert_eq!(out, "");
    append_body(&mut out, "first".into(), None);
    assert_eq!(out, "first");
    append_body(&mut out, String::new(), None);
    assert_eq!(out, "first");
    append_body(&mut out, "second".into(), None);
    assert_eq!(out, "first\n\nsecond");

    let mut headed = String::from("body");
    append_heading(&mut headed, "a\\b`c*d_e[f]<g>#h&i!j\nk");
    assert_eq!(
        headed,
        "body## a\\\\b\\`c\\*d\\_e\\[f\\]\\<g\\>\\#h\\&i\\!j k\n\n"
    );

    // 带标题时即使正文为空也写入标题行。
    let mut empty = String::new();
    append_body(&mut empty, String::new(), Some("x.txt"));
    assert_eq!(empty, "## x.txt\n\n");
}

#[test]
fn render_empty_and_text_only_batches() {
    assert_eq!(
        render(Vec::new(), &AtomicBool::new(false)).unwrap(),
        (String::new(), Vec::<String>::new())
    );
    let (text, errors) = render(
        vec![Item::Text(String::new()), Item::Text("尾".into())],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(text, "尾");
    assert!(errors.is_empty());
}

#[test]
fn render_unknown_extension_plain_text_passes_but_binary_is_rejected() {
    let (text, errors) = render(
        vec![Item::File("data.xyz".into(), b"plain body".to_vec())],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(text, "plain body");
    assert!(errors.is_empty());

    let (text, errors) = render(
        vec![
            Item::File("bin.1-2".into(), vec![0, 1]),
            Item::Text("after".into()),
        ],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(text, "after");
    assert_eq!(errors, ["bin.1-2：不支持此文件格式"]);
}

#[test]
fn render_escapes_invalid_file_names_in_errors() {
    let (_, errors) = render(
        vec![Item::File("a\\b.txt".into(), b"x".to_vec())],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(errors, ["a\\\\b.txt：文件名无效"]);
}

#[test]
fn render_two_files_get_headings_but_single_file_does_not() {
    let (one, _) = render(
        vec![Item::File("only.rs".into(), b"code".to_vec())],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(one, "code");

    let (two, errors) = render(
        vec![
            Item::File("a.rs".into(), b"one".to_vec()),
            Item::Text("mid".into()),
            Item::File("b.rs".into(), b"two".to_vec()),
        ],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(two, "## a.rs\n\none\n\nmid\n\n## b.rs\n\ntwo");
    assert!(errors.is_empty());
}

#[test]
fn clipboard_png_rejects_zero_overflow_and_short_pixel_buffers() {
    let cases: [(usize, usize, &[u8]); 5] = [
        (0, 1, &[]),
        (1, 0, &[]),
        (2, 2, &[0; 15]),
        (2, 2, &[0; 17]),
        (usize::MAX, 2, &[0; 8]),
    ];
    for (width, height, bytes) in cases {
        let error = clipboard_png(&arboard::ImageData {
            width,
            height,
            bytes: Cow::Borrowed(bytes),
        })
        .unwrap_err();
        assert!(error.contains("像素数据无效"), "{width}x{height}");
    }
    let huge = clipboard_png(&arboard::ImageData {
        width: u32::MAX as usize,
        height: u32::MAX as usize,
        bytes: Cow::Borrowed(&[]),
    })
    .unwrap_err();
    assert!(huge.contains("像素数据无效"));
}

#[test]
fn ocr_rejects_empty_image_before_touching_runtime() {
    assert_eq!(
        ocr_bytes(&[], &AtomicBool::new(false), &mut None).unwrap_err(),
        "图片为空"
    );
}

#[test]
fn stage_document_rejects_extension_with_path_separator() {
    assert!(stage_document("a/b", b"data").is_err());
}

pub(super) mod engine {
    use super::super::{
        markdown_document::Deadline, AtomicBool, BTreeSet, Duration, Path, PathBuf,
    };
    use serde_json::Value;
    use std::{cell::RefCell, collections::VecDeque};

    pub(in crate::convert) struct RuntimeLease;

    pub(in crate::convert) fn runtime_work_lease() -> Result<RuntimeLease, String> {
        Ok(RuntimeLease)
    }

    pub(in crate::convert) struct Fixture {
        pub root: Result<PathBuf, String>,
        pub document_assets: Result<(), String>,
        pub document_notice: Result<(), String>,
        pub snapshot_assets: Result<(), String>,
        pub formats: BTreeSet<String>,
        pub queries: usize,
        pub rendered: Vec<(PathBuf, Vec<u8>)>,
        pub snapshots: Vec<Value>,
        pub documents: VecDeque<Result<(String, Vec<String>), String>>,
        pub replies: VecDeque<Result<Value, String>>,
    }

    impl Default for Fixture {
        fn default() -> Self {
            Self {
                root: Ok(PathBuf::from("unopened-runtime-fixture")),
                document_assets: Ok(()),
                document_notice: Ok(()),
                snapshot_assets: Ok(()),
                formats: BTreeSet::new(),
                queries: 0,
                rendered: Vec::new(),
                snapshots: Vec::new(),
                documents: VecDeque::new(),
                replies: VecDeque::new(),
            }
        }
    }

    thread_local! {
        static ENGINE: RefCell<Option<Fixture>> = const { RefCell::new(None) };
    }

    pub(in crate::convert) fn using<T>(fixture: Fixture, test: impl FnOnce() -> T) -> (T, Fixture) {
        ENGINE.with_borrow_mut(|slot| assert!(slot.replace(fixture).is_none()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        let fixture = ENGINE.with_borrow_mut(|slot| slot.take()).unwrap();
        (
            result.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            fixture,
        )
    }

    fn access<T>(f: impl FnOnce(&mut Fixture) -> T) -> T {
        ENGINE.with_borrow_mut(|slot| f(slot.as_mut().expect("install a conversion fixture")))
    }

    pub(in crate::convert) fn runtime_dir() -> Result<PathBuf, String> {
        access(|fixture| fixture.root.clone())
    }

    pub(in crate::convert) fn validate_runtime_dir(_: &Path) -> Result<(), String> {
        access(|fixture| fixture.document_assets.clone())
    }

    pub(in crate::convert) fn ensure_document_notice() -> Result<(), String> {
        access(|fixture| fixture.document_notice.clone())
    }

    pub(in crate::convert) fn supported_document_formats(
        _: &Path,
        _: &AtomicBool,
    ) -> Result<BTreeSet<String>, String> {
        access(|fixture| {
            fixture.queries += 1;
            Ok(fixture.formats.clone())
        })
    }

    pub(in crate::convert) fn convert_text(
        path: &Path,
        _: &Path,
        _: &Deadline,
        _: &AtomicBool,
    ) -> Result<(String, Vec<String>), String> {
        access(|fixture| {
            fixture
                .rendered
                .push((path.to_owned(), std::fs::read(path).unwrap()));
            fixture.documents.pop_front().expect("expected document")
        })
    }

    pub(in crate::convert) fn request(
        _: &Path,
        options: Value,
        _: Duration,
        _: &AtomicBool,
    ) -> Result<Value, String> {
        access(|fixture| {
            fixture.snapshots.push(options);
            fixture.replies.pop_front().expect("expected OCR request")
        })
    }

    pub(in crate::convert) fn validate_assets(_: &Path, scenario: &str) -> Result<(), String> {
        assert_eq!(scenario, "snapshot");
        access(|fixture| fixture.snapshot_assets.clone())
    }
}

#[test]
fn render_combines_document_text_warnings_and_limited_formats() {
    let fixture = engine::Fixture {
        formats: ["pdf".into(), "epub".into()].into(),
        documents: [
            Ok(("甲正文".into(), vec!["内嵌媒体未转换".into()])),
            Err("无法解析容器".into()),
        ]
        .into(),
        ..engine::Fixture::default()
    };
    let (result, fixture) = engine::using(fixture, || {
        render(
            vec![
                // Even UTF-8 decodable bytes use the document engine for known formats.
                Item::File("甲.PDF".into(), b"pdf-1".to_vec()),
                Item::File("失败.epub".into(), b"epub-2".to_vec()),
                Item::File("未支持.dat".into(), vec![0, 1]),
            ],
            &false.into(),
        )
    });
    assert_eq!(
        result.unwrap(),
        (
            "## 甲.PDF\n\n甲正文".into(),
            vec![
                "甲.PDF：内嵌媒体未转换".into(),
                "失败.epub：文档转换失败：无法解析容器".into(),
                "未支持.dat：不支持此文件格式".into()
            ],
        )
    );
    assert_eq!(
        fixture.queries, 1,
        "batch reuses the supported format result"
    );
    let [(first, first_bytes), (second, second_bytes)] = fixture.rendered.as_slice() else {
        panic!("expected two document conversions");
    };
    assert_eq!(first.extension().unwrap(), "pdf");
    assert_eq!(second.extension().unwrap(), "epub");
    assert_eq!(first_bytes, b"pdf-1");
    assert_eq!(second_bytes, b"epub-2");
    assert!(!first.exists() && !second.exists());
}

#[test]
fn render_reports_runtime_errors_without_treating_documents_as_raw_text() {
    for fixture in [
        engine::Fixture {
            root: Err("没有共享运行目录".into()),
            ..engine::Fixture::default()
        },
        engine::Fixture {
            document_assets: Err("共享运行库缺失".into()),
            ..engine::Fixture::default()
        },
        engine::Fixture {
            document_notice: Err("文档许可未确认".into()),
            ..engine::Fixture::default()
        },
    ] {
        let (result, fixture) = engine::using(fixture, || {
            render(
                vec![
                    Item::File("载荷.pdf".into(), b"raw document".to_vec()),
                    Item::File("不透明.xyz".into(), vec![0, 0]),
                    Item::Text("仍在".into()),
                ],
                &false.into(),
            )
        });
        let (text, warnings) = result.unwrap();
        assert_eq!(text, "仍在");
        assert!(warnings[0].starts_with("载荷.pdf：文档转换不可用："));
        assert!(warnings[1].starts_with("不透明.xyz：无法确认是否支持此文件格式："));
        assert!(fixture.rendered.is_empty());
        assert_eq!(fixture.queries, 0);
    }
}

#[test]
fn ocr_decodes_response_and_does_not_publish_empty_or_missing_text() {
    use serde_json::json;

    let first = b"\x89PNG\r\n\x1a\n";
    let fixture = engine::Fixture {
        replies: [
            Ok(json!({"ok": true, "text": "从图像提取"})),
            Ok(json!({"ok": true, "error_kind": "no_text", "text": "不应发布"})),
            Ok(json!({"ok": true, "text": 42})),
            Ok(json!({"ok": false, "error_kind": "engine", "error": "未启用 OCR"})),
        ]
        .into(),
        ..engine::Fixture::default()
    };
    let (result, fixture) = engine::using(fixture, || {
        render(
            vec![
                Item::Image(first.to_vec()),
                Item::File("空白.jpg".into(), b"jpeg".to_vec()),
                Item::File("响应损坏.gif".into(), b"gif".to_vec()),
                Item::File("引擎报错.bmp".into(), b"bmp".to_vec()),
            ],
            &false.into(),
        )
    });
    assert_eq!(
        result.unwrap(),
        (
            "从图像提取\n\n## 空白.jpg\n\n".into(),
            vec![
                "响应损坏.gif：Xberg 图片 OCR 响应缺少正文".into(),
                "引擎报错.bmp：图片 OCR 失败：Xberg engine：未启用 OCR".into(),
            ],
        )
    );
    assert_eq!(fixture.snapshots[0]["command"], "ocr_snapshot");
    assert_eq!(fixture.snapshots[0]["image_base64"], "iVBORw0KGgo=");
}

#[test]
fn missing_snapshot_assets_are_not_reported_as_unrecognizable_text() {
    let fixture = engine::Fixture {
        snapshot_assets: Err("模型不存在".into()),
        ..engine::Fixture::default()
    };
    let (result, fixture) = engine::using(fixture, || {
        render(
            vec![Item::File("图.jpg".into(), b"jpeg".to_vec())],
            &false.into(),
        )
    });
    assert_eq!(
        result.unwrap(),
        (
            String::new(),
            vec!["图.jpg：图片 OCR 不可用，请在设置中检查 Xberg 截图资产：模型不存在".into()],
        )
    );
    assert!(fixture.snapshots.is_empty());
}
