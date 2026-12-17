//! 界面事件泵的设置协议事件：Notice/Error 中 SETTINGS_* 前缀的代际门解码与设置页上屏（自 ui_pump_events.rs 拆分）。
use super::{settings, AppWindow, UiPump};

impl UiPump {
    pub(super) fn apply_settings_features(&self, ui: &AppWindow, value: &serde_json::Value) {
        self.state.borrow_mut().asset_checks.features_requested = true;
        ui.set_settings_document_status(
            value["document_status"].as_str().unwrap_or("未下载").into(),
        );
        ui.set_settings_snapshot_status(
            value["snapshot_status"].as_str().unwrap_or("未下载").into(),
        );
        ui.set_settings_media_status(value["media_status"].as_str().unwrap_or("未下载").into());
        ui.set_settings_ffmpeg_status(value["ffmpeg_status"].as_str().unwrap_or("未下载").into());
        ui.set_settings_audio_model_status(
            value["audio_model_status"]
                .as_str()
                .unwrap_or("未下载")
                .into(),
        );
        if let Some(release) = value.get("release") {
            ui.set_settings_release(release.as_str().unwrap_or_default().into());
        }
    }

    /// 启动迁移结束的通知控制后台生命周期；快照及操作结果仍按代际上屏，
    /// 旧代际结果视为已消费，不交给通用提示。
    pub(super) fn apply_notice_settings_protocol(&self, ui: &AppWindow, text: &str) -> bool {
        if text == "SETTINGS_MIGRATION_FINISHED" {
            settings::startup_migration_finished(ui, &self.state);
            return true;
        }
        if let Some(rest) = text.strip_prefix("SETTINGS_LOADED|") {
            jchtools_foundation::perf_span!("gui_startup_settings_apply");
            let Some((generation, payload)) = rest.split_once('|') else {
                return true;
            };
            if generation.parse::<u64>().ok() != Some(self.state.borrow().settings_generation) {
                #[cfg(feature = "perf-tracing")]
                tracing::info!(
                    target: "perf",
                    event = "gui_startup_settings_applied",
                    accepted = false,
                    outcome = "stale",
                );
                return true;
            }
            // 启动快照不是设置操作的终态，不清运行标志或消费关闭请求。
            self.apply_settings_snapshot(ui, payload, false);
            #[cfg(feature = "perf-tracing")]
            tracing::info!(
                target: "perf",
                event = "gui_startup_settings_applied",
                accepted = true,
                outcome = "snapshot",
            );
            return true;
        }
        if let Some(rest) = text.strip_prefix("SETTINGS_READY|") {
            let Some((generation, payload)) = rest.split_once('|') else {
                return true;
            };
            if generation.parse::<u64>().ok() != Some(self.state.borrow().settings_generation) {
                return true;
            }
            self.apply_settings_snapshot(ui, payload, true);
            return true;
        }
        if let Some(rest) = text.strip_prefix("SETTINGS_FEATURES|") {
            let Some((generation, payload)) = rest.split_once('|') else {
                return true;
            };
            if generation.parse::<u64>().ok() != Some(self.state.borrow().settings_generation) {
                return true;
            }
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
                self.apply_settings_features(ui, &value);
            }
            return true;
        }
        false
    }

    /// Event::Error 中 SETTINGS_LOAD_ERR（加载失败）与 SETTINGS_ERROR（设置操作失败）
    /// 前缀的解码与上屏；命中任一前缀返回 true（原臂以 continue 结束，不再落到通用
    /// 错误条尾部）。SETTINGS_ERROR 收尾复位保存/初始化标志并恢复当前页的检查。
    pub(super) fn apply_error_settings_protocol(&self, ui: &AppWindow, text: &str) -> bool {
        if let Some(rest) = text.strip_prefix("SETTINGS_LOAD_ERR|") {
            jchtools_foundation::perf_span!("gui_startup_settings_apply");
            let Some((generation, error)) = rest.split_once('|') else {
                return true;
            };
            if generation.parse::<u64>().ok() == Some(self.state.borrow().settings_generation) {
                ui.set_settings_status(error.into());
                if !ui.get_settings_loaded() {
                    ui.set_settings_load_failed(true);
                }
                settings::restore_finished(ui, &self.state, &self.out);
            }
            #[cfg(feature = "perf-tracing")]
            tracing::info!(
                target: "perf",
                event = "gui_startup_settings_applied",
                accepted = generation.parse::<u64>().ok()
                    == Some(self.state.borrow().settings_generation),
                outcome = "load_failed",
            );
            return true;
        }

        if let Some(rest) = text.strip_prefix("SETTINGS_FEATURES_ERR|") {
            if let Some((generation, error)) = rest.split_once('|') {
                let mut state = self.state.borrow_mut();
                if generation.parse::<u64>().ok() == Some(state.settings_generation) {
                    state.asset_checks.features_requested = false;
                    ui.set_settings_status(error.into());
                }
            }
            return true;
        }

        if let Some(rest) = text.strip_prefix("SETTINGS_ERROR|") {
            let Some((generation, error)) = rest.split_once('|') else {
                return true;
            };
            if generation.parse::<u64>().ok() != Some(self.state.borrow().settings_generation) {
                return true;
            }
            ui.set_settings_status(error.into());
            if ui.get_convert_initializing() {
                ui.set_settings_audio_failed(true);
            }
            if !ui.get_settings_loaded() {
                ui.set_settings_load_failed(true);
            }
            ui.set_convert_initializing(false);
            ui.set_convert_runtime_saving(false);
            self.state.borrow_mut().convert_init_cancel = None;
            settings::restore_finished(ui, &self.state, &self.out);
            // U-09/S1-01：任务运行中不得消费 close_after 提前退出，关闭由
            // 任务终态统一完成（镜像 on_close_requested 的守卫口径）。
            if self.close_after_if_idle(ui) {
                let _ = slint::quit_event_loop();
            }
            return true;
        }
        false
    }
}
