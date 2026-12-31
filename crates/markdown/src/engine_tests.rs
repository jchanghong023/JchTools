use crate::markdown::{self, Event, FormatGroup, Options, Summary};
use crate::markdown_document::{self, Deadline};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod scene_busy;

// Replace only the broker I/O. Request interpretation, validation, scanning and disk
// commits still use production code. No test can accidentally start a real broker.
type Broker = dyn FnMut(Value, &AtomicBool) -> Result<Value, String>;

struct TestAssets {
    notice_root: PathBuf,
    runtime: Option<PathBuf>,
    capability_error: Option<&'static str>,
}

thread_local! {
    static BROKER: RefCell<Option<Box<Broker>>> = RefCell::new(None);
    static ASSETS: RefCell<Option<TestAssets>> = const { RefCell::new(None) };
}

pub(crate) struct ComponentGuard {
    pub(crate) root: tempfile::TempDir,
}

pub(crate) fn isolate_assets() -> ComponentGuard {
    let root = tempfile::tempdir().unwrap();
    ASSETS.with_borrow_mut(|slot| {
        assert!(slot.is_none());
        *slot = Some(TestAssets {
            notice_root: root.path().join("assets"),
            runtime: None,
            capability_error: None,
        });
    });
    ComponentGuard { root }
}

impl ComponentGuard {
    pub(crate) fn set_runtime_dir(&self, root: &Path) {
        ASSETS.with_borrow_mut(|slot| slot.as_mut().unwrap().runtime = Some(root.to_path_buf()));
    }

    fn reject_capabilities(&self, error: &'static str) {
        ASSETS.with_borrow_mut(|slot| slot.as_mut().unwrap().capability_error = Some(error));
    }
}

impl Drop for ComponentGuard {
    fn drop(&mut self) {
        ASSETS.with_borrow_mut(|slot| *slot = None);
    }
}

pub(crate) fn runtime_dir() -> Result<PathBuf, String> {
    ASSETS.with_borrow(|slot| {
        slot.as_ref()
            .expect("runtime selection requires an isolated fixture")
            .runtime
            .clone()
            .ok_or_else(|| "未找到 Xberg 运行目录，请检查安装包或设置页的共享目录".to_string())
    })
}

pub(crate) fn ensure_document_notice() -> Result<(), String> {
    ASSETS.with_borrow(|slot| {
        let fixture = slot.as_ref().expect("notice requires an isolated fixture");
        jchtools_assets::runtime_assets::ensure_document_notice_in(&fixture.notice_root)
    })
}

pub(crate) fn check_capabilities(
    _: &Path,
    _: &str,
    _: Duration,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("请求已取消".to_owned());
    }
    ASSETS.with_borrow(|slot| {
        slot.as_ref()
            .expect("capabilities require an isolated fixture")
            .capability_error
            .map_or(Ok(()), |error| Err(error.to_owned()))
    })
}

pub(crate) fn request(
    _runtime: &Path,
    request: Value,
    _timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    BROKER.with_borrow_mut(|broker| {
        broker.as_mut().expect("unexpected Xberg broker request")(request, cancel)
    })
}

fn with_broker<T>(
    broker: impl FnMut(Value, &AtomicBool) -> Result<Value, String> + 'static,
    test: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BROKER.with_borrow_mut(|slot| *slot = None);
        }
    }
    BROKER.with_borrow_mut(|slot| {
        assert!(slot.is_none());
        *slot = Some(Box::new(broker));
    });
    let _reset = Reset;
    test()
}

fn capture_diagnostics<T>(test: impl FnOnce() -> T) -> (T, String) {
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || LogWriter(Arc::clone(&sink)))
        .finish();
    let result = tracing::subscriber::with_default(subscriber, test);
    let text = String::from_utf8(Arc::try_unwrap(log).unwrap().into_inner().unwrap()).unwrap();
    (result, text)
}

fn format_response() -> Value {
    json!({"ok": true, "formats": [
        {"extension": ".PDF"}, {"extension": "docx"}, {"extension": "pptx"},
        {"extension": "xlsx"}, {"extension": "png"}, {"extension": "html"},
        {"extension": "m4a", "mime_type": "audio/mp4"},
        {"extension": "mp3", "mime_type": "audio/mpeg"}
    ]})
}

pub(crate) fn with_formats<T>(test: impl FnOnce() -> T) -> T {
    with_broker(
        |request, _| {
            assert_eq!(request["command"], "formats");
            Ok(format_response())
        },
        test,
    )
}

#[test]
fn readiness_rejects_incompatible_document_engine_even_with_its_formats() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    let ready = || markdown::readiness_for_groups(batch.options.groups().unwrap());
    with_formats(ready).unwrap();
    batch
        .component
        .reject_capabilities("Xberg 文档能力不匹配：需要已编译的 paddle-ocr 后端");
    let error = with_formats(ready).unwrap_err();
    assert!(error.contains("paddle-ocr"), "{error}");
}

#[test]
fn document_format_capabilities_require_the_base_extensions_and_exclude_audio() {
    let root = Path::new("unused-by-fixture");
    let cancel = AtomicBool::new(false);
    let expected: BTreeSet<String> = ["pdf", "docx", "pptx", "xlsx", "png", "html"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let formats = with_broker(
        |_, _| Ok(format_response()),
        || markdown::supported_document_formats(root, &cancel),
    )
    .unwrap();
    assert_eq!(formats, expected);

    let mut incomplete = format_response();
    incomplete["formats"].as_array_mut().unwrap().remove(2);
    let error = with_broker(
        move |_, _| Ok(incomplete.take()),
        || markdown::supported_document_formats(root, &cancel),
    )
    .unwrap_err();
    assert!(error.contains("必需文档格式：pptx"), "{error}");

    let error = with_broker(
        |_, _| Ok(json!({"ok": true, "formats": {"extension": "pdf"}})),
        || markdown::supported_document_formats(root, &cancel),
    )
    .unwrap_err();
    assert!(error.contains("formats 必须是数组"), "{error}");
}

struct Batch {
    component: ComponentGuard,
    _workspace: tempfile::TempDir,
    options: Options,
}

impl Batch {
    fn new(groups: Vec<FormatGroup>) -> Self {
        let component = isolate_assets();
        let workspace = tempfile::tempdir().unwrap();
        let input_dir = workspace.path().join("input");
        let output_dir = workspace.path().join("output");
        let runtime = workspace.path().join("engine");
        fs::create_dir(&input_dir).unwrap();
        fs::create_dir(&output_dir).unwrap();
        let manifest: Value =
            serde_json::from_str(include_str!("../../../resources/markdown-assets.json")).unwrap();
        for member in manifest["xberg"]["members"].as_array().unwrap() {
            let file = runtime.join(member["path"].as_str().unwrap());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"presence only").unwrap();
        }
        component.set_runtime_dir(&runtime);
        let options = Options::directory(input_dir, output_dir, false, groups, 60);
        Self {
            component,
            _workspace: workspace,
            options,
        }
    }

    fn input(&self, name: &str) -> PathBuf {
        let path = self.options.input.join(name);
        fs::write(&path, b"source").unwrap();
        path
    }

    fn output(&self, name: &str) -> PathBuf {
        self.options.output_dir().join(name)
    }
}

fn media_response(request: &Value) -> Value {
    let filename = Path::new(request["path"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    match filename {
        "03-blank.mp4" => json!({"ok": true, "markdown": "  \n\t"}),
        "04-omitted.m4a" => json!({"ok": true}),
        _ => json!({"ok": true, "markdown": "# 转录\n\n你好\n"}),
    }
}

#[test]
fn single_document_writes_beside_source_without_converting_neighbors_or_replacing_results() {
    let batch = Batch::new(vec![FormatGroup::Media]);
    let source = batch.input("报告.PDF");
    batch.input("other.pdf");
    let dir = source.parent().unwrap();
    fs::create_dir(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/third.pdf"), b"third").unwrap();
    let options = Options::file(source.clone(), 60);
    let cancel = AtomicBool::new(false);
    let result = with_broker(
        |request, _| match request["command"].as_str() {
            Some("formats") => Ok(format_response()),
            Some("extract") => Ok(json!({"ok": true, "document": {
                "content": "![图](image_1.png)",
                "images": [{"image_index": 1, "format": "png", "data": [1, 2, 3]}]
            }})),
            _ => panic!("单个 PDF 不应请求媒体转写"),
        },
        || markdown::run(&options, &cancel, |_| {}),
    )
    .unwrap();
    assert_eq!(
        result,
        Summary {
            success: 1,
            ..Summary::default()
        }
    );
    let target = dir.join("报告_pdf.md");
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "![图](报告_pdf_media/image_1.png)"
    );
    assert_eq!(
        fs::read(dir.join("报告_pdf_media/image_1.png")).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert!(!dir.join("other_pdf.md").exists());
    assert!(!dir.join("sub/third_pdf.md").exists());

    fs::write(&target, b"edited").unwrap();
    let modified = target.metadata().unwrap().modified().unwrap();
    let again = with_formats(|| markdown::run(&options, &cancel, |_| {})).unwrap();
    assert_eq!(
        again,
        Summary {
            skipped_existing: 1,
            ..Summary::default()
        }
    );
    assert_eq!(fs::read(&target).unwrap(), b"edited");
    assert_eq!(target.metadata().unwrap().modified().unwrap(), modified);
}

#[test]
fn extensionless_file_is_rejected_even_without_a_runtime() {
    let assets = isolate_assets();
    let file = assets.root.path().join("README");
    fs::write(&file, b"source").unwrap();
    let options = Options::file(file, 60);
    let cancel = AtomicBool::new(false);
    let error = markdown::readiness_for_input(&options, &cancel).unwrap_err();
    assert!(error.contains("不支持该文件格式"), "{error}");
    let error = markdown::run(&options, &cancel, |_| panic!("不应开始转换")).unwrap_err();
    assert!(error.contains("不支持该文件格式"), "{error}");
}

#[test]
fn single_input_checks_actual_format_and_routes_media_without_document_requests() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    let cancel = AtomicBool::new(false);
    let unsupported = Options::file(batch.input("unknown.mp3"), 60);
    let error = with_formats(|| markdown::readiness_for_input(&unsupported, &cancel)).unwrap_err();
    assert!(
        error.contains("不支持") && error.contains("unknown.mp3"),
        "{error}"
    );
    let source = batch.input("audio.M4A");
    let options = Options::file(source.clone(), 60);
    let result = with_broker(
        |request, _| {
            assert_eq!(request["command"], "transcribe");
            Ok(media_response(&request))
        },
        || markdown::run(&options, &cancel, |_| {}),
    )
    .unwrap();
    assert_eq!(result.success, 1);
    assert_eq!(
        fs::read_to_string(source.with_file_name("audio_m4a.md")).unwrap(),
        "# 转录\n\n你好\n"
    );
}

#[test]
fn batch_commits_success_and_partial_results_but_not_failed_files() {
    let batch = Batch::new(vec![FormatGroup::Pdf, FormatGroup::Media]);
    for name in [
        "00-existing.pdf",
        "01-figures.pdf",
        "02-audio.m4a",
        "03-blank.mp4",
        "04-omitted.m4a",
        "05-bad.pdf",
        "06-new.pdf",
        "07-gone.pdf",
        "08-timeout.pdf",
        "09-recovery.pdf",
    ] {
        batch.input(name);
    }
    let existing = batch.output("00-existing_pdf.md");
    let concurrent = batch.output("06-new_pdf.md");
    fs::write(&existing, b"original").unwrap();
    let mut started = Vec::new();
    let mut finished = Vec::new();
    let (summary, log) =
        capture_diagnostics(|| {
            with_broker(
            |request, _| match request["command"].as_str() {
                Some("formats") => Ok(format_response()),
                Some("transcribe") => Ok(media_response(&request)),
                Some("extract") => {
                    let path = Path::new(request["path"].as_str().unwrap());
                    Ok(match path.file_name().and_then(|name| name.to_str()) {
                        Some("05-bad.pdf") => json!({"ok": true, "document": {"content": null}}),
                        Some("08-timeout.pdf") => json!({
                            "ok": false, "error_kind": "timeout", "error": "单文件处理超时"
                        }),
                        Some("09-recovery.pdf") => json!({
                            "ok": true, "document": {"content": "# 超时后继续\n\n完整正文\n"}
                        }),
                        _ => json!({
                            "ok": true,
                            "document": {
                                "content": "# 报告\n![图](image_1.png)",
                                "images": [{"image_index": 1, "format": "png", "data": [1, 2, 3]}]
                            },
                            "warnings": [{"source": "ocr", "message": "第二页不可读"}]
                        }),
                    })
                }
                _ => panic!("unexpected command"),
            },
            || {
                markdown::run(&batch.options, &AtomicBool::new(false), |event| match event {
                    Event::Started { total } => assert_eq!(total, 10),
                    Event::FileStarted { relative, index, total, .. } => {
                        assert_eq!(total, 10);
                        if relative == Path::new("06-new.pdf") {
                            fs::write(&concurrent, b"outside writer").unwrap();
                        } else if relative == Path::new("07-gone.pdf") {
                            fs::remove_file(batch.options.input.join(&relative)).unwrap();
                        }
                        started.push((relative, index));
                    }
                    Event::FileFinished {
                        relative,
                        success,
                        partial,
                        message,
                        ..
                    } => finished.push((relative, success, partial, message)),
                    Event::FileCancelled { relative } | Event::FileUnconfirmed { relative, .. } => {
                        panic!("unexpected unsettled file: {relative:?}")
                    }
                    Event::Log(_) | Event::Scan(_) => {}
                })
            },
        )
        .unwrap()
        });
    assert_eq!(
        summary,
        Summary {
            success: 2,
            partial: 1,
            failed: 6,
            skipped_existing: 1,
            ..Summary::default()
        }
    );
    for diagnostic in [
        "with_failures",
        "empty_transcription",
        "invalid_document_response",
        "write_rejected",
        "input_unavailable",
    ] {
        assert!(log.contains(diagnostic), "missing {diagnostic}: {log}");
    }
    assert!(
        !log.contains("第二页不可读"),
        "engine warning text must stay out of diagnostics"
    );
    assert_eq!(
        started.first().unwrap(),
        &(PathBuf::from("01-figures.pdf"), 2)
    );
    assert_eq!(
        &started[started.len() - 3..],
        &[
            (PathBuf::from("07-gone.pdf"), 8),
            (PathBuf::from("08-timeout.pdf"), 9),
            (PathBuf::from("09-recovery.pdf"), 10),
        ],
        "已确认超时只结束当前文件"
    );
    assert_eq!(finished.len(), 9);
    for (relative, success, partial, message) in finished {
        let name = relative.to_str().unwrap();
        let expected = match name {
            "01-figures.pdf" => (false, true, "第二页不可读"),
            "02-audio.m4a" => (true, false, "转换成功"),
            "03-blank.mp4" => (false, false, "markdown 为空"),
            "04-omitted.m4a" => (false, false, "缺少 markdown"),
            "05-bad.pdf" => (false, false, "document.content 必须是字符串"),
            "06-new.pdf" => (false, false, "已有结果不会覆盖"),
            "07-gone.pdf" => (false, false, "输入文件不存在或不可读"),
            "08-timeout.pdf" => (false, false, "单文件处理超时"),
            "09-recovery.pdf" => (true, false, "转换成功"),
            _ => panic!("unexpected result: {name}"),
        };
        assert_eq!((success, partial), (expected.0, expected.1), "{name}");
        assert!(message.contains(expected.2), "{name}: {message}");
    }
    let actual_outputs: BTreeSet<String> = fs::read_dir(batch.options.output_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        actual_outputs,
        [
            "00-existing_pdf.md",
            "01-figures_pdf.md",
            "01-figures_pdf_media",
            "02-audio_m4a.md",
            "06-new_pdf.md",
            "09-recovery_pdf.md",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    assert_eq!(fs::read(existing).unwrap(), b"original");
    assert_eq!(fs::read(concurrent).unwrap(), b"outside writer");
    assert_eq!(
        fs::read_to_string(batch.output("01-figures_pdf.md")).unwrap(),
        "# 报告\n![图](01-figures_pdf_media/image_1.png)"
    );
    assert_eq!(
        fs::read(batch.output("01-figures_pdf_media/image_1.png")).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(
        fs::read_to_string(batch.output("02-audio_m4a.md")).unwrap(),
        "# 转录\n\n你好\n"
    );
    assert_eq!(
        fs::read_to_string(batch.output("09-recovery_pdf.md")).unwrap(),
        "# 超时后继续\n\n完整正文\n"
    );
    for name in ["08-timeout.pdf", "09-recovery.pdf"] {
        assert_eq!(fs::read(batch.options.input.join(name)).unwrap(), b"source");
    }
}

// F04/T-29/XB-08：单文件超时后拿不到原请求终态时，同场景继续提交只会被占用拒绝；
// 批次必须停下并明确提示，不能把后续每个文件都记成失败。
#[test]
fn unconfirmed_scene_stops_the_batch_instead_of_failing_every_remaining_file() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    for name in ["00-first.pdf", "01-second.pdf", "02-third.pdf"] {
        batch.input(name);
    }
    let mut started = Vec::new();
    let mut unconfirmed = Vec::new();
    let mut logs = Vec::new();
    let summary = with_broker(
        |request, _| match request["command"].as_str() {
            Some("formats") => Ok(format_response()),
            Some("extract") => {
                let path = request["path"].as_str().unwrap();
                if path.ends_with("00-first.pdf") {
                    Err("Xberg terminal_unknown：连接中断，原请求结果未知".into())
                } else {
                    panic!("批次必须停下，不能继续提交 {path}");
                }
            }
            other => panic!("unexpected command: {other:?}"),
        },
        || {
            markdown::run(
                &batch.options,
                &AtomicBool::new(false),
                |event| match event {
                    Event::Started { total } => assert_eq!(total, 3),
                    Event::FileStarted { relative, .. } => started.push(relative),
                    Event::FileUnconfirmed { relative, .. } => unconfirmed.push(relative),
                    Event::FileFinished { relative, .. } | Event::FileCancelled { relative } => {
                        panic!("unexpected settled file: {relative:?}")
                    }
                    Event::Scan(_) => {}
                    Event::Log(message) => logs.push(message),
                },
            )
            .unwrap()
        },
    );
    assert_eq!(summary.failed, 0);
    assert!(summary.request_unconfirmed);
    assert_eq!(summary.not_started, 2);
    assert!(!summary.stopped);
    assert_eq!(
        started,
        [PathBuf::from("00-first.pdf")],
        "未确认结束后不得再提交后续文件"
    );
    assert_eq!(unconfirmed, [PathBuf::from("00-first.pdf")]);
    assert!(
        logs.iter().any(|log| log.contains("场景未确认结束")),
        "{logs:?}"
    );
    assert!(!batch.output("01-second_pdf.md").exists());
    assert!(!batch.output("02-third_pdf.md").exists());
}

#[test]
fn fast_only_batch_commits_and_is_not_a_partial_failure() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    batch.input("large.pdf");
    let mut message = None;
    let (summary, log) = capture_diagnostics(|| {
        with_broker(
            |request, _| match request["command"].as_str() {
                Some("formats") => Ok(format_response()),
                Some("extract") => Ok(json!({
                    "ok": true, "document": {"content": "# Text only"},
                    "warnings": [{"source": "auto_mode", "message": "engine fast details"}]
                })),
                other => panic!("unexpected command: {other:?}"),
            },
            || {
                markdown::run(&batch.options, &AtomicBool::new(false), |event| {
                    if let Event::FileFinished {
                        message: detail,
                        fast,
                        ..
                    } = event
                    {
                        assert!(fast);
                        message = Some(detail);
                    }
                })
            },
        )
    });
    let summary = summary.unwrap();
    assert_eq!(summary.success, 0);
    assert_eq!(summary.fast, 1);
    assert_eq!(summary.partial, 0);
    assert_eq!(summary.failed, 0);
    let message = message.unwrap();
    assert!(message.contains("快速提取"), "{message}");
    assert!(message.contains("图片 OCR"), "{message}");
    assert!(message.contains("engine fast details"), "{message}");
    assert_eq!(
        fs::read(batch.output("large_pdf.md")).unwrap(),
        b"# Text only"
    );
    assert!(log.contains("fast_extraction"), "{log}");
    assert!(!log.contains("engine fast details"), "{log}");
}

#[test]
fn cancelled_format_query_never_starts_a_file_but_unconfirmed_stop_stays_an_error() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    batch.input("a.pdf");
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let summary = with_broker(
        |_, cancel| {
            cancel.store(true, Ordering::Release);
            Ok(json!({"ok": false, "error_kind": "cancelled", "error": "fixture stopped"}))
        },
        || markdown::run(&batch.options, &cancel, |event| events.push(event)),
    )
    .unwrap();
    assert_eq!(
        summary,
        Summary {
            stopped: true,
            ..Summary::default()
        }
    );
    assert!(
        matches!(events.as_slice(), [Event::Started { total: 0 }, Event::Log(message)] if message.contains("格式查询期间"))
    );

    cancel.store(false, Ordering::Release);
    let error = with_broker(
        |_, cancel| {
            cancel.store(true, Ordering::Release);
            Err("取消接口失败：代理仍保留任务".into())
        },
        || {
            markdown::run(&batch.options, &cancel, |event| {
                panic!("unexpected event: {event:?}")
            })
        },
    )
    .unwrap_err();
    assert!(error.contains("代理仍保留任务"), "{error}");
    assert_eq!(fs::read_dir(batch.options.output_dir()).unwrap().count(), 0);
}

#[test]
fn text_only_preserves_references_and_rejects_success_arriving_after_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("input.pdf");
    let executable = if cfg!(windows) { "xberg.exe" } else { "xberg" };
    fs::write(&path, b"source").unwrap();
    fs::write(temp.path().join(executable), b"presence only").unwrap();
    let cancel = AtomicBool::new(false);
    let deadline = Deadline::new(Duration::from_secs(60));
    let (text, warnings) = with_broker(
        |_, _| {
            Ok(json!({"ok": true,
                "document": {"content": "![图](image_1.png)\r\n", "images": [null]},
                "warnings": [{"source": "ocr", "message": "跳过一页"}]
            }))
        },
        || markdown_document::convert_text(&path, temp.path(), &deadline, &cancel),
    )
    .unwrap();
    assert_eq!(text, "![图](image_1.png)\r\n");
    assert_eq!(warnings, ["ocr：跳过一页"]);
    let error = with_broker(
        |_, cancel| {
            cancel.store(true, Ordering::Release);
            Ok(json!({"ok": true, "document": {"content": "late result"}}))
        },
        || markdown_document::convert_cancelable(&path, temp.path(), "m", &deadline, &cancel),
    )
    .unwrap_err();
    assert!(error.contains("取消"), "{error}");
}

#[test]
fn no_file_starts_if_stop_requested_after_planning() {
    let batch = Batch::new(vec![FormatGroup::Media]);
    batch.input("a.m4a");
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let summary = markdown::run(&batch.options, &cancel, |event| {
        if matches!(event, Event::Started { .. }) {
            cancel.store(true, Ordering::Release);
        }
        events.push(event);
    })
    .unwrap();
    assert_eq!(
        summary,
        Summary {
            stopped: true,
            not_started: 1,
            ..Summary::default()
        }
    );
    assert!(
        matches!(events.as_slice(), [Event::Scan(_), Event::Scan(_), Event::Started { total: 1 }, Event::Log(message)] if message.contains("不再开始转换"))
    );
    assert!(!batch.output("a_m4a.md").exists());
}

#[test]
fn scan_error_is_not_reported_as_an_empty_success() {
    let batch = Batch::new(vec![FormatGroup::Media]);
    fs::remove_dir(&batch.options.input).unwrap();
    let error = markdown::run(&batch.options, &AtomicBool::new(false), |event| {
        panic!("unexpected event: {event:?}")
    })
    .unwrap_err();
    assert!(error.contains("无法检查路径"), "{error}");
    assert_eq!(fs::read_dir(batch.options.output_dir()).unwrap().count(), 0);
}

#[test]
fn late_media_response_cannot_commit_or_start_the_next_file() {
    let batch = Batch::new(vec![FormatGroup::Media]);
    batch.input("a.m4a");
    batch.input("b.m4a");
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let (summary, log) = capture_diagnostics(|| {
        with_broker(
            |_, cancel| {
                cancel.store(true, Ordering::Release);
                Ok(json!({"ok": true, "markdown": "late transcription"}))
            },
            || markdown::run(&batch.options, &cancel, |event| events.push(event)),
        )
        .unwrap()
    });
    assert_eq!(
        summary,
        Summary {
            stopped: true,
            not_started: 1,
            ..Summary::default()
        }
    );
    assert!(matches!(
        events.as_slice(),
        [Event::Scan(_), Event::Scan(_), Event::Started { total: 2 }, Event::FileStarted { index: 1, total: 2, .. }, Event::FileCancelled { relative }]
            if relative == Path::new("a.m4a")
    ));
    assert!(log.contains("markdown_file_cancelled"), "{log}");
    assert!(!log.contains("late transcription"));
    assert_eq!(fs::read_dir(batch.options.output_dir()).unwrap().count(), 0);
}
