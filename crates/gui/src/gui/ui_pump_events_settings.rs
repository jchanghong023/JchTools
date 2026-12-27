//! 界面事件泵的设置协议事件：Notice/Error 中 SETTINGS_* 前缀的代际门解码与设置页上屏（自 ui_pump_events.rs 拆分）。
use super::{ui_pump::PumpView, UiPump};

impl UiPump {
    pub(super) fn apply_settings_features(&self, ui: &impl PumpView, value: &serde_json::Value) {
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
    pub(super) fn apply_notice_settings_protocol(&self, ui: &impl PumpView, text: &str) -> bool {
        if text == "SETTINGS_MIGRATION_FINISHED" {
            ui.migration_finished(&self.state);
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
        if let Some(generation) = text.strip_prefix("SETTINGS_CANCELLED|") {
            if generation.parse::<u64>().ok() == Some(self.state.borrow().settings_generation) {
                ui.set_settings_status("已取消音频资产下载".into());
                ui.set_settings_audio_failed(false);
                self.finish_settings_operation(ui);
            }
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
    pub(super) fn apply_error_settings_protocol(&self, ui: &impl PumpView, text: &str) -> bool {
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
                ui.restore_settings(&self.state, &self.out);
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
            self.finish_settings_operation(ui);
            return true;
        }
        false
    }

    fn finish_settings_operation(&self, ui: &impl PumpView) {
        ui.set_convert_initializing(false);
        ui.set_convert_runtime_saving(false);
        self.state.borrow_mut().convert_init_cancel = None;
        ui.restore_settings(&self.state, &self.out);
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }
}
