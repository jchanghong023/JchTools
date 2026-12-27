#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::cli::{read_input_stream, Failure, Input};
use super::super::xberg::{
    map_engine_response, recognize_with, selected_xberg, selected_xberg_with, RecognizeDeps,
};
use base64::Engine as _;
use jchtools_xberg::xberg_runtime::CliRequestError;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn failure_parts(error: &Failure) -> (i32, &'static str, &'static str, Option<&'static str>) {
    (error.code, error.kind, error.stage, error.diagnostic_reason)
}

#[test]
fn selected_xberg_settings_read_failure_is_runtime_error() {
    let error = selected_xberg_with(Err("db boom".to_string()), |_root: &PathBuf| {
        panic!("validate must not run when settings read fails")
    })
    .err()
    .expect("settings failure");
    assert_eq!(
        failure_parts(&error),
        (
            1,
            "runtime",
            "engine_selection",
            Some("settings_read_failed")
        )
    );
    assert!(error.message.contains("db boom"), "{}", error.message);
    assert!(
        error.message.contains("Xberg 设置失败"),
        "{}",
        error.message
    );
}

#[test]
fn selected_xberg_missing_directory_is_xberg_error() {
    let error = selected_xberg_with(Ok(None), |_root: &PathBuf| {
        panic!("validate must not run without a directory")
    })
    .err()
    .expect("missing directory");
    assert_eq!(
        failure_parts(&error),
        (3, "xberg", "engine_selection", Some("engine_missing"))
    );
    assert!(
        error.message.contains("未找到 OCR 引擎"),
        "{}",
        error.message
    );
}

#[test]
fn selected_xberg_relative_directory_is_rejected_before_validation() {
    let error = selected_xberg_with(
        Ok(Some(PathBuf::from("relative-xberg"))),
        |_root: &PathBuf| panic!("validate must not run for a relative directory"),
    )
    .err()
    .expect("relative directory");
    assert_eq!(
        failure_parts(&error),
        (3, "xberg", "engine_selection", Some("invalid_directory"))
    );
    assert!(error.message.contains("目录无效"), "{}", error.message);
}

#[test]
fn selected_xberg_asset_validation_failure_is_explained() {
    let root = std::env::temp_dir().join("jchocr-ut-xberg-root");
    let error = selected_xberg_with(Ok(Some(root.clone())), |validated: &PathBuf| {
        assert_eq!(validated, &root);
        Err("snapshot asset missing".to_string())
    })
    .err()
    .expect("asset failure");
    assert_eq!(
        failure_parts(&error),
        (
            3,
            "xberg",
            "asset_validation",
            Some("snapshot_assets_unavailable")
        )
    );
    assert!(
        error.message.contains("snapshot asset missing"),
        "{}",
        error.message
    );
    assert!(error.message.contains("设置"), "{}", error.message);
}

#[test]
fn selected_xberg_checks_snapshot_assets_in_the_selected_directory() {
    let root = super::temp_dir("no-snapshot-assets");
    let result = selected_xberg(Ok(Some(root.clone())));
    std::fs::remove_dir(&root).expect("remove fixture");
    let error = result.expect_err("empty runtime directory is not an OCR installation");
    assert_eq!(
        failure_parts(&error),
        (
            3,
            "xberg",
            "asset_validation",
            Some("snapshot_assets_unavailable")
        )
    );
    assert!(
        error.message.contains("缺失") && error.message.contains("截图识别组件"),
        "{}",
        error.message
    );
}

#[test]
fn selected_xberg_valid_absolute_directory_passes() {
    let root = std::env::temp_dir().join("jchocr-ut-xberg-root");
    let selected = selected_xberg_with(Ok(Some(root.clone())), |_root: &PathBuf| Ok(()))
        .expect("selected root");
    assert_eq!(selected, root);
}

#[test]
fn first_ocr_command_can_submit_with_only_base_assets() {
    let root = super::temp_dir("base-only-first-cli");
    let manifest: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../resources/markdown-assets.json"
    ))
    .expect("asset fixture manifest");
    for member in manifest["xberg"]["members"].as_array().expect("members") {
        let member = member["path"].as_str().expect("asset path");
        if member.starts_with("ffmpeg/")
            || member.starts_with("models/sense_voice_")
            || member.starts_with("models/vad/")
        {
            continue;
        }
        let path = root.join(member);
        std::fs::create_dir_all(path.parent().expect("member parent")).expect("fixture directory");
        std::fs::write(path, b"asset present").expect("fixture member");
    }

    let (code, stdout, stderr) = super::run_with(&["--base64", "AA=="], &|input, cancelled| {
        recognize_with(
            input,
            &RecognizeDeps {
                runtime_lease: &no_ensure(),
                selected: &|| selected_xberg(Ok(Some(root.clone()))),
                fetch: &|_| panic!("OCR must not fetch assets for local input"),
                local: &|input| super::super::cli::local_bytes(input, cancelled),
                ensure: &no_ensure(),
                request: &|submitted_root, _, _, _| {
                    assert_eq!(submitted_root, root.as_path());
                    Ok(json!({"ok": true, "text": "first result"}))
                },
            },
            cancelled,
        )
    });
    std::fs::remove_dir_all(root).expect("remove base asset fixture");
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"first result");
}

#[test]
fn map_engine_response_success_preserves_text_exactly() {
    let text = map_engine_response(json!({"ok": true, "text": "  spaced\ntext  "}))
        .expect("text response");
    assert_eq!(text, "  spaced\ntext  ");
}

#[test]
fn map_engine_response_no_text_is_empty_success_even_with_text_field() {
    let text = map_engine_response(json!({"ok": true, "error_kind": "no_text", "text": "ignored"}))
        .expect("no text");
    assert_eq!(text, "");
}

#[test]
fn map_engine_response_missing_or_non_string_text_is_runtime_error() {
    for value in [
        json!({"ok": true}),
        json!({"ok": true, "text": 3}),
        json!({"ok": true, "text": null}),
    ] {
        let error = map_engine_response(value).err().expect("missing text");
        assert_eq!(
            failure_parts(&error),
            (1, "runtime", "engine_response", Some("missing_text"))
        );
        assert!(error.message.contains("缺少 text"), "{}", error.message);
    }
}

#[test]
fn map_engine_response_asset_invalid_is_xberg_error() {
    let error = map_engine_response(json!({
        "ok": false,
        "error_kind": "asset_invalid",
        "error": "snapshot model asset missing"
    }))
    .err()
    .expect("asset invalid");
    assert_eq!(
        failure_parts(&error),
        (3, "xberg", "engine_response", Some("asset_invalid"))
    );
    assert!(
        error.message.contains("snapshot model asset missing"),
        "{}",
        error.message
    );
    assert!(error.message.contains("Xberg"), "{}", error.message);
    assert!(error.message.contains("设置"), "{}", error.message);

    let error = map_engine_response(json!({"ok": false, "error_kind": "asset_invalid"}))
        .err()
        .expect("asset invalid default message");
    assert!(
        error.message.contains("Xberg 截图识别组件不可用"),
        "{}",
        error.message
    );
}

#[test]
fn map_engine_response_error_kind_table() {
    let cases = [
        ("input_invalid", 2, "input", "input_rejected"),
        ("invalid_request", 2, "input", "input_rejected"),
        ("timeout", 1, "inference", "timeout"),
        ("timed_out", 1, "inference", "timeout"),
        ("process_exited", 1, "inference", "process_exited"),
        ("shared_runtime", 1, "runtime", "shared_runtime"),
        ("something_else", 1, "inference", "inference_rejected"),
    ];
    for (kind, code, expected_kind, reason) in cases {
        let error = map_engine_response(json!({
            "ok": false,
            "error_kind": kind,
            "error": "engine said no"
        }))
        .err()
        .expect("engine error");
        assert_eq!(
            failure_parts(&error),
            (code, expected_kind, "engine_response", Some(reason)),
            "{kind}"
        );
        assert_eq!(error.message, "engine said no", "{kind}");
    }

    let error = map_engine_response(json!({"ok": false, "error": "plain failure"}))
        .err()
        .expect("missing error_kind");
    assert_eq!(
        failure_parts(&error),
        (
            1,
            "inference",
            "engine_response",
            Some("inference_rejected")
        )
    );
    assert_eq!(error.message, "plain failure");

    let error = map_engine_response(json!({}))
        .err()
        .expect("empty response");
    assert_eq!(error.message, "Xberg 截图推理失败");
    assert_eq!(error.kind, "inference");
}

const ROOT: &str = "xberg-root";

fn ok_selected() -> impl Fn() -> Result<PathBuf, Failure> {
    || Ok(PathBuf::from(ROOT))
}

fn no_ensure() -> impl Fn() -> Result<Option<std::fs::File>, Failure> {
    || Ok(None)
}

#[test]
fn recognize_local_bytes_hands_base64_image_to_engine_and_returns_text() {
    let captured_request: RefCell<Option<serde_json::Value>> = RefCell::new(None);
    let captured_root: RefCell<Option<PathBuf>> = RefCell::new(None);
    let selected = ok_selected();
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { panic!("local input must not be downloaded") };
    let local = |input: Input| -> Result<Vec<u8>, Failure> {
        assert!(matches!(input, Input::Stdin));
        Ok(b"png-bytes".to_vec())
    };
    let ensure = no_ensure();
    let request = |root: &Path,
                   value: serde_json::Value,
                   timeout: Duration,
                   cancel: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        assert_eq!(timeout, Duration::from_secs(600));
        assert!(!cancel.load(Ordering::Relaxed));
        *captured_root.borrow_mut() = Some(root.to_owned());
        *captured_request.borrow_mut() = Some(value);
        Ok(json!({"ok": true, "text": "recognized"}))
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let (result, logs) =
        super::capture_logs(|| recognize_with(Input::Stdin, &deps, &AtomicBool::new(false)));
    assert_eq!(result.expect("recognized"), "recognized");
    let handoff = logs
        .lines()
        .find(|line| line.contains("ocr_image_handoff_started"))
        .expect("handoff diagnostic");
    assert!(handoff.contains("image_bytes=9"), "{handoff}");
    assert!(
        !logs.contains("png-bytes") && !logs.contains("cG5nLWJ5dGVz"),
        "{logs}"
    );

    assert_eq!(captured_root.into_inner(), Some(PathBuf::from(ROOT)));
    let value = captured_request.into_inner().expect("captured request");
    assert_eq!(value["command"], "ocr_snapshot");
    assert!(value["diagnostic_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    let encoded = value["image_base64"].as_str().expect("base64 field");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("base64 image");
    assert_eq!(decoded, b"png-bytes");
}

#[test]
fn recognize_empty_local_image_is_rejected_before_engine_selection() {
    let selected = || -> Result<PathBuf, Failure> {
        panic!("empty local image must be rejected before selecting Xberg")
    };
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { panic!("local input must not be downloaded") };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("empty image must not reach the engine")
    };
    for (input, stream) in [
        (Input::Stdin, &b""[..]),
        (Input::Base64("-".into()), &b" \t\r\n"[..]),
        (Input::Base64("".into()), &b""[..]),
    ] {
        let cancelled = AtomicBool::new(false);
        let local = |input| {
            read_input_stream(input, &mut std::io::Cursor::new(stream), &cancelled)
        };
        let deps = RecognizeDeps {
            runtime_lease: &no_ensure(),
            selected: &selected,
            fetch: &fetch,
            local: &local,
            ensure: &ensure,
            request: &request,
        };
        let error = recognize_with(input, &deps, &cancelled).expect_err("empty image");
        assert_eq!(
            failure_parts(&error),
            (2, "input", "input_validation", Some("empty_image"))
        );
        assert!(error.message.contains("图片内容为空"), "{}", error.message);
    }
}

#[test]
fn recognize_local_read_error_propagates_with_its_stage() {
    let selected = ok_selected();
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { panic!("local input must not be downloaded") };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> {
        Err(Failure::input("找不到图片文件，请检查路径和文件名").at("input_read", "local_image"))
    };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("failed local read must not reach the engine")
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(Input::Stdin, &deps, &AtomicBool::new(false))
        .err()
        .expect("local error");
    assert_eq!(
        failure_parts(&error),
        (2, "input", "input_read", Some("local_image"))
    );
}

#[test]
fn recognize_url_downloads_then_recognizes_without_local_read() {
    let selected = ok_selected();
    let fetched: RefCell<Option<String>> = RefCell::new(None);
    let fetch = |url: String| -> Result<Vec<u8>, Failure> {
        *fetched.borrow_mut() = Some(url);
        Ok(b"downloaded".to_vec())
    };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> {
        panic!("URL input must not use local reading")
    };
    let ensure = no_ensure();
    let request = |_root: &Path, _value: serde_json::Value, _: Duration, _: &AtomicBool| {
        Ok(json!({"ok": true, "error_kind": "no_text"}))
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let url = "https://example.com/a.png".to_string();
    let text = recognize_with(Input::Url(url.clone()), &deps, &AtomicBool::new(false))
        .expect("recognized");
    assert_eq!(text, "");
    assert_eq!(fetched.into_inner(), Some(url));
}

#[test]
fn recognize_url_selection_failure_prevents_download() {
    let called = RefCell::new(false);
    let selected = || -> Result<PathBuf, Failure> {
        Err(Failure::new(3, "xberg", "no engine").at("engine_selection", "engine_missing"))
    };
    let fetch = |_url: String| -> Result<Vec<u8>, Failure> {
        *called.borrow_mut() = true;
        Ok(b"img".to_vec())
    };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> {
        panic!("URL input must not use local reading")
    };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("missing engine must not reach request")
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(
        Input::Url("https://example.com/a.png".to_string()),
        &deps,
        &AtomicBool::new(false),
    )
        .err()
        .expect("selection failure");
    assert_eq!(error.code, 3);
    assert!(
        !*called.borrow(),
        "download must not start without an engine"
    );
}

#[test]
fn recognize_url_download_failure_is_restaged_as_input_download() {
    let selected = ok_selected();
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { Err(Failure::new(1, "network", "offline")) };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> {
        panic!("URL input must not use local reading")
    };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("failed download must not reach the engine")
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(
        Input::Url("https://example.com/a.png".to_string()),
        &deps,
        &AtomicBool::new(false),
    )
        .err()
        .expect("download failure");
    assert_eq!(
        failure_parts(&error),
        (
            1,
            "network",
            "input_download",
            Some("image_download_failed")
        )
    );
    assert_eq!(error.message, "offline");
}

#[test]
fn failed_download_setup_keeps_runtime_diagnostics_and_does_not_start_inference() {
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &ok_selected(),
        fetch: &|_| {
            Err(Failure::new(1, "runtime", "无法启动图片下载")
                .at("input_download", "download_thread_failed"))
        },
        local: &|_| panic!("URL must not use stdin"),
        ensure: &|| panic!("failed download must not start background"),
        request: &|_, _, _, _| panic!("failed download must not submit inference"),
    };
    let error = recognize_with(
        Input::Url("https://example.invalid/image.png".into()),
        &deps,
        &AtomicBool::new(false),
    )
    .expect_err("download startup failure");
    assert_eq!(
        failure_parts(&error),
        (1, "runtime", "input_download", Some("download_thread_failed"))
    );
}

#[test]
fn recognize_empty_download_is_rejected() {
    let selected = ok_selected();
    let fetch = |_url: String| -> Result<Vec<u8>, Failure> { Ok(Vec::new()) };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> {
        panic!("URL input must not use local reading")
    };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("empty download must not reach the engine")
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(
        Input::Url("https://example.com/a.png".to_string()),
        &deps,
        &AtomicBool::new(false),
    )
        .err()
        .expect("empty download");
    assert_eq!(
        failure_parts(&error),
        (2, "input", "input_validation", Some("empty_download"))
    );
    assert!(error.message.contains("下载内容为空"), "{}", error.message);
}

#[test]
fn recognize_background_failure_prevents_request() {
    let selected = ok_selected();
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { panic!("local input must not be downloaded") };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> { Ok(b"img".to_vec()) };
    let ensure = || -> Result<Option<std::fs::File>, Failure> {
        Err(Failure::new(1, "runtime", "background down"))
    };
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        panic!("background failure must not reach request")
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(Input::Stdin, &deps, &AtomicBool::new(false))
        .err()
        .expect("background failure");
    assert_eq!((error.code, error.kind), (1, "runtime"));
    assert_eq!(error.message, "background down");
}

#[test]
fn recognize_engine_request_failure_is_runtime_error() {
    let selected = ok_selected();
    let fetch =
        |_url: String| -> Result<Vec<u8>, Failure> { panic!("local input must not be downloaded") };
    let local = |_input: Input| -> Result<Vec<u8>, Failure> { Ok(b"img".to_vec()) };
    let ensure = no_ensure();
    let request = |_root: &Path,
                   _value: serde_json::Value,
                   _: Duration,
                   _: &AtomicBool|
     -> Result<serde_json::Value, CliRequestError> {
        Err(CliRequestError::Runtime("pipe down".into()))
    };
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &selected,
        fetch: &fetch,
        local: &local,
        ensure: &ensure,
        request: &request,
    };
    let error = recognize_with(Input::Stdin, &deps, &AtomicBool::new(false))
        .err()
        .expect("request failure");
    assert_eq!(
        failure_parts(&error),
        (1, "runtime", "engine_request", Some("request_failed"))
    );
    assert_eq!(error.message, "pipe down");
}

#[test]
fn prediction_wait_deadline_remains_inference_in_command_json() {
    let (code, stdout, stderr) = super::run_with(&["--stdin", "--json"], &|input, cancelled| {
        recognize_with(
            input,
            &RecognizeDeps {
                runtime_lease: &no_ensure(),
                selected: &ok_selected(),
                fetch: &|_| panic!("local input must not download"),
                local: &|_| Ok(b"image".to_vec()),
                ensure: &no_ensure(),
                request: &|_, _, _, _| Err(CliRequestError::TimedOut("等待推理结果超时".into())),
            },
            cancelled,
        )
    });
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&stderr).expect("JSON failure");
    assert_eq!(
        value,
        json!({"ok": false, "error_kind": "inference", "error": "等待推理结果超时"})
    );
}

#[test]
fn url_work_keeps_runtime_read_lease_from_selection_through_inference() {
    use std::fs::{self, OpenOptions, TryLockError};

    let dir = super::temp_dir("runtime-work-lease");
    let lock = dir.join("runtime.lock");
    let open = || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .expect("test lock file")
    };
    let assert_migration_blocked = || {
        assert!(matches!(open().try_lock(), Err(TryLockError::WouldBlock)));
    };
    let url = "https://images.example.invalid/a.png";
    let result = recognize_with(
        Input::Url(url.into()),
        &RecognizeDeps {
            runtime_lease: &|| {
                let lock = open();
                lock.try_lock_shared().expect("acquire work lock");
                Ok(Some(lock))
            },
            selected: &|| {
                assert_migration_blocked();
                Ok(PathBuf::from(ROOT))
            },
            fetch: &|target| {
                assert_eq!(target, url);
                assert_migration_blocked();
                Ok(b"image".to_vec())
            },
            local: &|_| panic!("URL input must not read stdin"),
            ensure: &no_ensure(),
            request: &|root, _, _, _| {
                assert_eq!(root, Path::new(ROOT));
                assert_migration_blocked();
                Ok(json!({"ok": true, "text": "recognized"}))
            },
        },
        &AtomicBool::new(false),
    );
    assert_eq!(result.expect("inference result"), "recognized");
    open().try_lock().expect("lease released after request");
    fs::remove_dir_all(dir).expect("remove test lock");
}

#[test]
fn cancellation_during_startup_does_not_submit_an_image() {
    let cancelled = AtomicBool::new(false);
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &ok_selected(),
        fetch: &|_| panic!("unexpected download"),
        local: &|_| Ok(b"image".to_vec()),
        ensure: &|| {
            cancelled.store(true, Ordering::Release);
            Ok(None)
        },
        request: &|_, _, _, _| panic!("must not submit after being cancelled"),
    };
    let error = recognize_with(Input::Stdin, &deps, &cancelled).expect_err("cancelled");
    assert_eq!(
        failure_parts(&error),
        (1, "runtime", "background_start", Some("cancelled"))
    );
}

#[test]
fn submitted_request_discards_late_response_without_replay() {
    let cancelled = AtomicBool::new(false);
    let calls = Cell::new(0);
    let deps = RecognizeDeps {
        runtime_lease: &no_ensure(),
        selected: &ok_selected(),
        fetch: &|_| panic!("unexpected download"),
        local: &|_| Ok(b"image".to_vec()),
        ensure: &no_ensure(),
        request: &|_, _, _, request_signal| {
            calls.set(calls.get() + 1);
            request_signal.store(true, Ordering::Release);
            Ok(json!({"ok": true, "text": "late result"}))
        },
    };
    let error = recognize_with(Input::Stdin, &deps, &cancelled).expect_err("cancelled request");
    assert_eq!(calls.get(), 1);
    assert_eq!(
        failure_parts(&error),
        (1, "runtime", "engine_request", Some("cancelled"))
    );
}

#[test]
fn command_preserves_stdout_stderr_and_codes_for_workflow_failures() {
    for (argv, expected_code, expected_kind, response) in [
        (&["--stdin", "--json"][..], 2, "input", None),
        (&["https://example.invalid/failed", "--json"][..], 1, "network", None),
        (&["--stdin", "--json"][..], 3, "xberg", None),
        (
            &["--stdin", "--json"][..],
            1,
            "inference",
            Some(json!({"ok": false, "error_kind": "timeout", "error": "engine timeout"})),
        ),
        (
            &["--stdin", "--json"][..],
            1,
            "runtime",
            Some(json!({"ok": false, "error_kind": "shared_runtime", "error": "backend exiting"})),
        ),
    ] {
        let recognize = |input, cancelled: &AtomicBool| {
            recognize_with(
                input,
                &RecognizeDeps {
                    runtime_lease: &no_ensure(),
                    selected: &|| {
                        if expected_kind == "xberg" {
                            selected_xberg(Ok(None))
                        } else {
                            Ok(PathBuf::from(ROOT))
                        }
                    },
                    fetch: &|_| Err(Failure::new(1, "network", "download failed")),
                    local: &|_| {
                        if expected_kind == "input" {
                            Ok(Vec::new())
                        } else {
                            Ok(b"image".to_vec())
                        }
                    },
                    ensure: &no_ensure(),
                    request: &|_, _, _, _| {
                        Ok(response.clone().expect("earlier failure must prevent submit"))
                    },
                },
                cancelled,
            )
        };
        let (code, stdout, stderr) = super::run_with(argv, &recognize);
        assert_eq!(code, expected_code);
        assert!(stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&stderr).expect("JSON error");
        assert_eq!(error["ok"], false);
        assert_eq!(error["error_kind"], expected_kind);
        assert!(error["error"].as_str().is_some_and(|text| !text.is_empty()));
        assert_eq!(error.as_object().expect("object").len(), 3);
    }
}

#[cfg(windows)]
#[path = "background.rs"]
mod background;
