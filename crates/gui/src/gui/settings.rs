//! 设置页：设置快照生成、操作门禁与回包接线（自 gui.rs 拆分）。
use super::{
    ensure_snap_supervisor, gui_activity_in_flight, markdown_assets, start_markdown_readiness,
    start_snap_readiness, xberg_settings, AppWindow, Arc, ComponentHandle, Event, EventSender,
    Ordering, Rc, RefCell, Result, State,
};
use std::path::Path;

#[derive(Default)]
pub(super) struct AssetChecks {
    restoring: bool,
    migration_pending: bool,
    pub(super) root: Option<Arc<Path>>,
    pub(super) features_requested: bool,
    pub(super) snap_action_pending: bool,
    pub(super) snap_pending: bool,
    pub(super) convert_pending: [Option<u64>; 2],
    pub(super) convert_active: Option<u64>,
}

impl AssetChecks {
    pub(super) fn startup_pending() -> Self {
        Self {
            restoring: true,
            migration_pending: true,
            ..Self::default()
        }
    }

    pub(super) fn restoring(&self) -> bool {
        self.restoring
    }

    pub(super) fn migration_pending(&self) -> bool {
        self.migration_pending
    }
}

pub(super) fn restore_finished(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let retry_snap_action = {
        let mut state = state.borrow_mut();
        state.asset_checks.restoring = false;
        if state.close_after {
            return;
        }
        if ui.get_screen() == 5 && (ui.get_busy() || ui.get_convert_preparing()) {
            state.convert_readiness_missed = true;
        }
        std::mem::take(&mut state.asset_checks.snap_action_pending)
    };
    if retry_snap_action {
        ui.invoke_snap_initialize();
    }
    page_changed(ui, state, out);
}

pub(super) fn startup_migration_finished(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    state.borrow_mut().asset_checks.migration_pending = false;
    // 通知直接进入安装时，后台可能已正常退出，不能在交接期间将它重新拉起。
    if !ui.get_update_handoff() && !super::exit_stopping() {
        connect_snap(state);
    }
}

fn connect_snap(state: &Rc<RefCell<State>>) {
    let connect = {
        let state = state.borrow();
        !state.asset_checks.migration_pending && state.snap_commands.is_none()
    };
    if connect {
        ensure_snap_supervisor(state);
    }
}

pub(super) fn page_changed(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let screen = ui.get_screen();
    if screen == 6 {
        connect_snap(state);
    }
    if state.borrow().asset_checks.restoring() {
        return;
    }
    match screen {
        5 => start_markdown_readiness(ui, state, out),
        6 => start_snap_readiness(ui, state),
        7 => {
            start_settings_features(ui, state, out);
            start_snap_readiness(ui, state);
        }
        _ => {}
    }
}

fn start_settings_features(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    if !ui.get_settings_loaded() || ui.get_convert_runtime_saving() || ui.get_convert_initializing()
    {
        return;
    }
    let (generation, root) = {
        let mut state = state.borrow_mut();
        if state.asset_checks.features_requested {
            return;
        }
        state.asset_checks.features_requested = true;
        (state.settings_generation, state.asset_checks.root.clone())
    };
    let out = out.clone();
    std::thread::spawn(move || match feature_payload(root.as_deref()) {
        Ok(value) => {
            let value = serde_json::Value::Object(value);
            let _ = out.send(Event::Notice(format!(
                "SETTINGS_FEATURES|{generation}|{value}"
            )));
        }
        Err(error) => {
            let _ = out.send(Event::Error(format!(
                "SETTINGS_FEATURES_ERR|{generation}|{error}"
            )));
        }
    });
}

pub(super) fn startup_payload() -> Result<String, String> {
    let (directory, warning) = xberg_settings::effective_directory_with_warning()?;
    let mut fields = serde_json::Map::new();
    insert_snapshot(&mut fields, directory.as_deref(), warning);
    Ok(serde_json::Value::Object(fields).to_string())
}

fn insert_snapshot(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    active: Option<&Path>,
    warning: Option<String>,
) {
    let active = active.map(|path| path.display().to_string());
    fields.insert(
        "active".into(),
        serde_json::json!(active
            .as_deref()
            .map(jchtools_file_core::platform::display_path_text)),
    );
    fields.insert("runtime_root".into(), active.into());
    fields.insert("migration_warning".into(), warning.into());
}

/// 所有状态来自唯一生效目录；只检查成员存在，不加载模型或联网。
pub(super) fn settings_payload() -> Result<String, String> {
    let (active, warning) = xberg_settings::effective_directory_with_warning()?;
    let mut fields = feature_payload(active.as_deref())?;
    insert_snapshot(&mut fields, active.as_deref(), warning);
    Ok(serde_json::Value::Object(fields).to_string())
}

fn feature_payload(
    active: Option<&Path>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let feature_status = |scenario: &str| {
        active.map_or("未找到运行目录", |path| {
            if jchtools_xberg::xberg_runtime::validate_assets(path, scenario).is_ok() {
                "已安装"
            } else {
                "组件缺失"
            }
        })
    };
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
            .map_err(|error| format!("无法读取运行资产清单：{error}"))?;
    let audio_status = |ffmpeg: bool| {
        let Some(root) = active else {
            return "未下载";
        };
        let members = manifest["xberg"]["members"].as_array();
        let (required, present) = members
            .into_iter()
            .flatten()
            .filter_map(|member| member["path"].as_str())
            .filter(|path| {
                if ffmpeg {
                    path.starts_with("ffmpeg/")
                } else {
                    path.starts_with("models/sense_voice_") || path.starts_with("models/vad/")
                }
            })
            .fold((0usize, 0usize), |(required, present), path| {
                (
                    required + 1,
                    present + usize::from(root.join(path).is_file()),
                )
            });
        if required == 0 {
            "资产清单缺失"
        } else if present == required {
            "已就绪"
        } else if present != 0 {
            "资产不完整，请补齐"
        } else {
            "未下载"
        }
    };
    let release = active.map(|root| {
        let receipt = std::fs::read(root.join("jchtools-xberg-release.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        receipt
            .as_ref()
            .filter(|value| value["owner"] == "JchTools-bundled-xberg-v1")
            .and_then(|value| value["tag"].as_str())
            .map_or_else(
                || "当前目录未提供有效的随包发布记录；音频下载需要匹配的发布记录".to_string(),
                |tag| format!("随包版本：{tag}；来源：jchanghong023/xberg 正式发布"),
            )
    });
    let media_status = if active
        .is_some_and(|path| jchtools_xberg::xberg_runtime::validate_assets(path, "media").is_ok())
    {
        "已就绪"
    } else {
        "未就绪，请主动下载音频资产"
    };
    Ok([
        ("release", serde_json::json!(release)),
        ("document_status", feature_status("document").into()),
        ("snapshot_status", feature_status("snapshot").into()),
        ("ffmpeg_status", audio_status(true).into()),
        ("audio_model_status", audio_status(false).into()),
        ("media_status", media_status.into()),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value))
    .collect())
}

#[cfg(test)]
pub(super) type SettingsDownload =
    dyn Fn(&std::sync::atomic::AtomicBool) -> Result<std::path::PathBuf, String> + Send + Sync;

fn send_settings_result(out: &EventSender, generation: u64, result: Result<String, String>) {
    let event = match result {
        Ok(payload) => Event::Notice(format!("SETTINGS_READY|{generation}|{payload}")),
        Err(error) => {
            // 刷新缺损组件状态，但不替换活动来源或失败文案。
            let features = xberg_settings::effective_directory()
                .and_then(|root| feature_payload(root.as_deref()));
            if let Ok(mut features) = features {
                features.remove("release");
                let payload = serde_json::Value::Object(features);
                let _ = out.send(Event::Notice(format!(
                    "SETTINGS_FEATURES|{generation}|{payload}"
                )));
            }
            Event::Error(format!("SETTINGS_ERROR|{generation}|{error}"))
        }
    };
    let _ = out.send(event);
}

fn settings_blocked(ui: &AppWindow, state: &Rc<RefCell<State>>, allow_load_retry: bool) -> bool {
    super::exit_paused()
        || !(ui.get_settings_loaded() || allow_load_retry && ui.get_settings_load_failed())
        || gui_activity_in_flight(ui)
        || ui.get_confirm_kind() != 0
        || state.borrow().close_after
}

fn begin_settings(ui: &AppWindow, state: &Rc<RefCell<State>>) -> u64 {
    ui.set_convert_ready(false);
    ui.set_snap_ready(false);
    let mut s = state.borrow_mut();
    s.settings_generation = s.settings_generation.wrapping_add(1);
    s.convert_readiness_generation = s.convert_readiness_generation.wrapping_add(1);
    s.snap_generation = s.snap_generation.wrapping_add(1);
    s.asset_checks.features_requested = false;
    s.asset_checks.snap_pending = false;
    s.asset_checks.convert_pending = [None; 2];
    s.asset_checks.convert_active = None;
    s.settings_generation
}

pub(super) fn wire_settings(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let weak = ui.as_weak();
    let state = state.clone();
    let out = out.clone();
    ui.on_settings_action(move |action| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if action == "cancel" {
            if let Some(cancel) = &state.borrow().convert_init_cancel {
                cancel.store(true, Ordering::Release);
                ui.set_settings_status("正在取消音频资产下载；已验证资产保持不变".into());
            }
            return;
        }
        if settings_blocked(&ui, &state, action == "check") {
            return;
        }
        if action != "download" && action != "check" {
            ui.set_settings_status("未知设置操作".into());
            return;
        }
        if action == "download" && !ui.get_convert_runtime_confirmed() {
            ui.set_settings_status("未找到共享运行目录，请使用安装包修复或重装".into());
            return;
        }
        let generation = begin_settings(&ui, &state);
        let reload_settings = !ui.get_settings_loaded();
        let action = action.to_string();
        let cancel =
            (action == "download").then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        ui.set_convert_initializing(action == "download");
        ui.set_convert_runtime_saving(action == "check");
        ui.set_settings_status("正在处理，请稍候…".into());
        if action == "download" {
            ui.set_settings_audio_failed(false);
        }
        state.borrow_mut().convert_init_cancel.clone_from(&cancel);
        #[cfg(test)]
        let download = state.borrow().settings_download.clone();
        let out = out.clone();
        std::thread::spawn(move || {
            let result = (|| {
                if action == "check" {
                    if reload_settings {
                        // 读取失败后的离线恢复不依赖引擎存在，也不下载或改写来源。
                        return settings_payload();
                    }
                    let saved = xberg_settings::required()?;
                    jchtools_xberg::xberg_runtime::validate_assets(&saved, "engine")?;
                    markdown_assets::ensure_document_notice()?;
                } else {
                    let cancel = cancel
                        .as_ref()
                        .ok_or_else(|| "下载取消信号不可用".to_string())?;
                    #[cfg(test)]
                    if let Some(download) = download {
                        download(cancel)?;
                        return settings_payload();
                    }
                    markdown_assets::download_audio_runtime(cancel, |message| {
                        let _ = out.send(Event::Status(format!(
                            "SETTINGS_PROGRESS|{generation}|{message}"
                        )));
                    })?;
                }
                settings_payload()
            })();
            send_settings_result(&out, generation, result);
        });
    });
}
