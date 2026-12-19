//! 顶层协议纯逻辑测试：诊断脱敏、能力握手、资产场景归属与启动配置。
//! 全部在进程内以临时目录和合成 JSON 运行，不连接代理、不启动引擎。
use super::*;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[test]
fn diagnostic_id_accepts_only_bounded_safe_tokens() {
    assert_eq!(diagnostic_id(None), None);
    assert_eq!(diagnostic_id(Some("")), None);
    assert_eq!(diagnostic_id(Some("op-123ABC")), Some("op-123ABC"));
    assert_eq!(diagnostic_id(Some("-")), Some("-"));
    let longest = "a".repeat(128);
    assert_eq!(diagnostic_id(Some(&longest)), Some(longest.as_str()));
    let too_long = "a".repeat(129);
    assert_eq!(diagnostic_id(Some(&too_long)), None);
    for invalid in [
        "with space",
        "under_score",
        "slash/x",
        "colon:x",
        "中文id",
        "dot.x",
    ] {
        assert_eq!(diagnostic_id(Some(invalid)), None, "{invalid}");
    }
}

#[test]
fn diagnostic_command_maps_protocol_decisions_and_hides_unknowns() {
    for (input, expected) in [
        ("extract", "extract"),
        ("transcribe", "transcribe"),
        ("ocr_snapshot", "ocr_snapshot"),
        ("capabilities", "capabilities"),
        ("formats", "formats"),
        ("keepalive", "keepalive"),
        ("snapshot_state", "snapshot_state"),
        ("cancel", "cancel"),
        ("broker-state", "broker_state"),
        ("broker-stop", "broker_stop"),
        ("broker-update-state", "broker_update_state"),
        ("broker-update-stop", "broker_update_stop"),
        ("broker-force-stop", "broker_force_stop"),
        ("broker-activate-bundled", "broker_activate_bundled"),
    ] {
        assert_eq!(diagnostic_command(Some(input)), expected, "{input}");
    }
    for unknown in [
        None,
        Some(""),
        Some("Extract"),
        Some("private body sentinel"),
    ] {
        assert_eq!(diagnostic_command(unknown), "unknown");
    }
}

#[test]
fn diagnostic_error_kind_normalizes_known_kinds_only() {
    for (input, expected) in [
        ("cancelled", "cancelled"),
        ("canceled", "cancelled"),
        ("timeout", "timeout"),
        ("timed_out", "timeout"),
        ("process_exited", "process_exited"),
        ("response_too_large", "response_too_large"),
        ("shared_runtime", "shared_runtime"),
        ("unsupported", "unsupported"),
        ("invalid_request", "invalid_request"),
    ] {
        assert_eq!(
            diagnostic_error_kind(&json!({"error_kind": input})),
            expected,
            "{input}"
        );
    }
    for response in [
        json!({}),
        json!({"error_kind": 7}),
        json!({"error_kind": "private-kind"}),
        json!({"error_kind": "Cancelled"}),
    ] {
        assert_eq!(diagnostic_error_kind(&response), "remote_error");
    }
}

#[test]
fn checked_passes_success_and_formats_remote_failure() {
    let ok = json!({"ok":true,"id":"r1","document":{"content":"正文"}});
    assert_eq!(checked(ok.clone()).expect("成功响应应透传"), ok);
    let failed =
        checked(json!({"ok":false,"error_kind":"unsupported","error":"capabilities 不支持"}))
            .expect_err("失败响应必须转为错误");
    assert_eq!(failed, "Xberg unsupported：capabilities 不支持");
    assert_eq!(
        checked(json!({"ok":false})).expect_err("缺少字段也必须失败"),
        "Xberg 请求失败：无详细信息"
    );
    assert!(checked(json!({"error":"boom"})).is_err());
    assert_eq!(
        checked(json!({"ok":false,"error_kind":3,"error":true}))
            .expect_err("非字符串字段须用默认值"),
        "Xberg 请求失败：无详细信息"
    );
}

#[test]
fn startup_config_preserves_bundled_baseline_and_sets_transcription() {
    let config = startup_config(Path::new("synthetic-root")).expect("内置启动配置应可解析");
    assert_eq!(config["output_format"], "markdown");
    assert_eq!(config["escape_markdown"], false);
    assert_eq!(config["ocr"]["language"], json!(["ch"]));
    assert_eq!(config["images"]["include_data_base64"], true);
    assert_eq!(
        config["transcription"],
        json!({"enabled":true,"max_bytes":null,"max_duration_ms":null})
    );
}

#[test]
fn root_request_preflight_rejects_cancelled_and_zero_budget_before_io() {
    let root = Path::new("unused-before-preflight");
    let cancelled = request(
        root,
        json!({"command":"keepalive"}),
        Duration::from_secs(5),
        &AtomicBool::new(true),
    )
    .expect_err("预置取消必须在连接前拒绝");
    assert!(cancelled.contains("请求已取消"), "{cancelled}");
    let zero = request(
        root,
        json!({"command":"ocr_snapshot","image_base64":"private-sentinel"}),
        Duration::ZERO,
        &AtomicBool::new(false),
    )
    .expect_err("零预算必须在能力握手前拒绝");
    assert!(zero.contains("超时"), "{zero}");
    assert!(
        !zero.contains("private-sentinel"),
        "错误不得回显请求正文：{zero}"
    );
}

fn valid_capabilities() -> Value {
    json!({
        "ok": true,
        "commands": ["extract", "ocr_snapshot", "transcribe", "cancel"],
        "protocol_version": 2,
        "cancellation": "cooperative",
        "timeout_ms": true,
        "document_snapshot_concurrent": true,
        "paddle_ocr": true,
        "transcription": true,
        "transcription_streaming_path": true
    })
}

#[test]
fn capabilities_reject_each_missing_handshake_requirement() {
    for command in ["extract", "ocr_snapshot", "transcribe"] {
        validate_capabilities(&valid_capabilities(), command).expect("完整 v2 能力应放行");
    }
    let mut newer = valid_capabilities();
    newer["protocol_version"] = json!(3);
    validate_capabilities(&newer, "extract").expect("更高协议版本应放行");

    let mutations: Vec<Box<dyn Fn(&mut Value)>> = vec![
        Box::new(|c| c["protocol_version"] = json!(1)),
        Box::new(|c| c["protocol_version"] = json!("2")),
        Box::new(|c| {
            c.as_object_mut().expect("对象").remove("protocol_version");
        }),
        Box::new(|c| c["cancellation"] = json!("forced")),
        Box::new(|c| c["timeout_ms"] = json!(false)),
        Box::new(|c| c["document_snapshot_concurrent"] = json!(false)),
        Box::new(|c| {
            c["commands"] = json!(["extract", "ocr_snapshot", "transcribe"]);
        }),
        Box::new(|c| c["commands"] = json!("extract")),
    ];
    for mutate in mutations {
        let mut capabilities = valid_capabilities();
        mutate(&mut capabilities);
        let error = validate_capabilities(&capabilities, "extract")
            .expect_err("缺少任一握手能力不得提交推理");
        assert!(error.contains("共享接口阻塞"), "{error}");
    }
    let mut missing_command = valid_capabilities();
    missing_command["commands"] = json!(["extract", "ocr_snapshot", "cancel"]);
    assert!(validate_capabilities(&missing_command, "transcribe").is_err());
}

#[test]
fn capabilities_require_the_compiled_backend_for_the_requested_scene_only() {
    let mut capabilities = valid_capabilities();
    capabilities["paddle_ocr"] = json!(false);
    let document =
        validate_capabilities(&capabilities, "extract").expect_err("文档须已编译 PaddleOCR");
    assert!(document.contains("paddle-ocr"), "{document}");
    validate_capabilities(&capabilities, "ocr_snapshot").expect("截图不依赖文档后端");
    validate_capabilities(&capabilities, "transcribe").expect("媒体不依赖文档后端");

    let mut capabilities = valid_capabilities();
    capabilities["transcription"] = json!(false);
    let media =
        validate_capabilities(&capabilities, "transcribe").expect_err("媒体须已编译转录链路");
    assert!(media.contains("SenseVoice"), "{media}");
    capabilities["transcription"] = json!(true);
    capabilities["transcription_streaming_path"] = json!(false);
    let streaming =
        validate_capabilities(&capabilities, "transcribe").expect_err("未声明流式路径不得提交媒体");
    assert!(streaming.contains("流式路径"), "{streaming}");
    validate_capabilities(&capabilities, "extract").expect("媒体升级要求不阻止文档");
}

fn manifest_members() -> Vec<String> {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
            .expect("内置资产清单应可解析");
    manifest["xberg"]["members"]
        .as_array()
        .expect("资产清单成员")
        .iter()
        .map(|member| {
            member["path"]
                .as_str()
                .expect("成员路径为字符串")
                .to_owned()
        })
        .collect()
}

fn place_member(root: &Path, path: &str) {
    let target = root.join(path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).expect("创建成员父目录");
    }
    std::fs::write(target, b"synthetic asset").expect("写入存在性夹具");
}

/// 迁移自根 tests/xberg_assets.rs：场景归属规则与固定清单同步。
#[test]
fn scenario_rules_assign_every_fixed_manifest_member() {
    let scenarios = ["snapshot", "media", "document"];
    for (path, snapshot, media, document) in [
        ("samples/readme.md", false, false, false),
        ("xberg.cmd", false, false, false),
        ("models/snapshot-ocr/infer.onnx", true, false, false),
        (
            "models/paddleocr-onnx-models-LICENSE.txt",
            true,
            false,
            true,
        ),
        (
            "models/sense_voice_zh_en_ja_ko_yue_2024_07_17/model.int8.onnx",
            false,
            true,
            false,
        ),
        ("models/vad/silero.onnx", false, true, false),
        ("sherpa-onnx/lib.dll", true, true, true),
        ("ffmpeg/avcodec-63.dll", false, true, false),
        ("models/doc-tiny/model.onnx", false, false, true),
        ("MSVCP140.dll", true, true, true),
        ("onnxruntime.dll", true, true, true),
        ("xberg.exe", true, true, true),
    ] {
        assert_eq!(asset_for_scenario(path, "snapshot"), snapshot, "{path}");
        assert_eq!(asset_for_scenario(path, "media"), media, "{path}");
        assert_eq!(asset_for_scenario(path, "document"), document, "{path}");
    }
    let mut exclusive = [false; 3];
    for path in manifest_members() {
        let matched: Vec<bool> = scenarios
            .iter()
            .map(|scenario| asset_for_scenario(&path, scenario))
            .collect();
        let count = matched.iter().filter(|hit| **hit).count();
        if count == 0 {
            assert!(
                path.starts_with("samples/") || path == "xberg.cmd",
                "清单成员 {path} 不被任何场景校验，须显式声明为 samples/xberg.cmd 例外"
            );
        } else if path == "models/paddleocr-onnx-models-LICENSE.txt" {
            assert_eq!(
                matched,
                [true, false, true],
                "PaddleOCR 许可由截图与文档共用"
            );
        } else if path.starts_with("models/") {
            assert_eq!(count, 1, "模型成员 {path} 必须恰好归属一个场景");
        }
        for (index, hit) in matched.iter().enumerate() {
            if *hit && count == 1 {
                exclusive[index] = true;
            }
        }
    }
    assert!(
        exclusive.iter().all(|has| *has),
        "每个场景都必须有专属模型成员"
    );
}

/// 迁移自根 tests/xberg_assets.rs：存在性口径与可选媒体成员。
#[test]
fn validate_assets_presence_only_and_media_optional() {
    let root = tempfile::tempdir().expect("创建隔离资产目录");
    let root = root.path();
    let members = manifest_members();
    let required = |scenario: &str| -> Vec<String> {
        members
            .iter()
            .filter(|path| asset_for_scenario(path, scenario))
            .cloned()
            .collect()
    };
    let absent = validate_assets(root, "snapshot").expect_err("空目录不得报告就绪");
    let first = required("snapshot")[0].clone();
    assert!(absent.contains(&first), "报错须指认成员：{absent}");
    assert!(absent.contains("缺失"), "{absent}");

    let is_audio = |path: &str| {
        path.starts_with("ffmpeg/")
            || path.starts_with("models/sense_voice_")
            || path.starts_with("models/vad/")
    };
    for member in members.iter().filter(|path| !is_audio(path)) {
        place_member(root, member);
    }
    for scenario in ["engine", "snapshot", "document"] {
        validate_assets(root, scenario).expect("_stub 基地成员在场应通过");
    }
    assert!(
        validate_assets(root, "media").is_err(),
        "缺少音频成员媒体不得就绪"
    );
    for member in members.iter().filter(|path| is_audio(path)) {
        place_member(root, member);
    }
    validate_assets(root, "media").expect("补齐音频成员后媒体就绪");
    let sherpa = members
        .iter()
        .find(|path| path.starts_with("sherpa-onnx/"))
        .expect("主包须包含 sherpa 运行库")
        .clone();
    std::fs::remove_file(root.join(&sherpa)).expect("删除基础运行库夹具");
    for scenario in ["engine", "snapshot", "document", "media"] {
        let error = validate_assets(root, scenario).expect_err("缺少基础运行库必须报错");
        assert!(error.contains(&sherpa), "{scenario}：{error}");
    }
}

#[test]
fn validate_assets_unknown_scenario_still_requires_public_members() {
    let root = tempfile::tempdir().expect("创建隔离资产目录");
    let root = root.path();
    // 未知场景名仍走公共成员规则：先放行公共成员后应成功（不比对摘要）。
    for member in manifest_members() {
        if asset_for_scenario(&member, "future-scene") {
            place_member(root, &member);
        }
    }
    validate_assets(root, "future-scene").expect("公共成员齐备应通过存在性校验");
}
