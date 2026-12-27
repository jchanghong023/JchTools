//! `Service` 的设置保存流程：独立的开机启动开关，以及热键事务和迟到回执。

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::autostart::{autostart_update_required, AutostartValue};
use super::runtime::{autostart_value, set_autostart};
use super::settings::{save_launcher, Settings};
use super::tray;
use super::{ActivityPhase, Command, ModelState, PendingCopyHotkey, PendingHotkey, Service, Work};

trait SettingsEffects {
    fn replace(
        &mut self,
        tray: &tray::TrayHandle,
        hotkey: String,
        copy: bool,
        persist: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> tray::HotkeyReceipt;
    fn copy_hotkey_registered(&self, tray: &tray::TrayHandle) -> bool;
    fn autostart(&mut self) -> Result<AutostartValue, String>;
    fn set_autostart(&mut self, enabled: bool) -> Result<(), String>;
}

struct SystemSettings;

impl SettingsEffects for SystemSettings {
    fn replace(
        &mut self,
        tray: &tray::TrayHandle,
        hotkey: String,
        copy: bool,
        persist: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> tray::HotkeyReceipt {
        tray.save_hotkey(hotkey, copy, persist)
    }

    fn copy_hotkey_registered(&self, tray: &tray::TrayHandle) -> bool {
        tray.registered_hotkeys().1
    }

    fn autostart(&mut self) -> Result<AutostartValue, String> {
        autostart_value()
    }

    fn set_autostart(&mut self, enabled: bool) -> Result<(), String> {
        set_autostart(enabled)
    }
}

#[derive(Clone, Copy)]
enum ReceiptKind {
    Ocr,
    Copy,
}

impl ReceiptKind {
    fn finished(self, result: Result<(), String>) -> Command {
        match self {
            Self::Ocr => Command::HotkeyReplaced(result),
            Self::Copy => Command::CopyHotkeyReplaced(result),
        }
    }

    fn timed_out(self) -> Command {
        match self {
            Self::Ocr => Command::HotkeyReceiptTimedOut,
            Self::Copy => Command::CopyHotkeyReceiptTimedOut,
        }
    }

    fn closed(self, late: bool) -> String {
        match (self, late) {
            (Self::Ocr, true) => "托盘热键确认回执通道已关闭",
            (Self::Ocr, false) => "托盘热键回执通道已关闭",
            (Self::Copy, _) => "图片复制热键回执通道已关闭",
        }
        .into()
    }
}

fn await_receipt(
    kind: ReceiptKind,
    receiver: &mpsc::Receiver<Result<(), String>>,
    timeout: Duration,
    commands: &mpsc::Sender<Command>,
) {
    let result = match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = commands.send(kind.timed_out());
            receiver.recv().unwrap_or_else(|_| Err(kind.closed(true)))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(kind.closed(false)),
    };
    let _ = commands.send(kind.finished(result));
}

impl Service {
    /// 进入「后台加载模型」状态：置 Loading、清错误并通知推理线程装载；
    /// 线程已退出时降级为 Error（合同文案两处共用，防改一漏一）。
    pub(super) fn begin_model_load(&mut self) {
        self.model = ModelState::Loading;
        self.model_error = None;
        if self
            .work
            .send(Work::Load(tracing::Span::current()))
            .is_err()
        {
            tracing::warn!(
                event = "ocr_load_dispatch_failed",
                stage = "worker_dispatch",
                error_type = "disconnected",
                "截图模型加载请求无法发送"
            );
            self.model = ModelState::Error;
            self.model_error = Some("推理线程已退出，请重新启动截图服务".into());
        }
    }

    pub(super) fn retry(&mut self) {
        if self.intake_paused()
            || self.model == ModelState::Loading
            || self.model == ModelState::Ready
        {
            return;
        }
        self.begin_model_load();
        self.refresh_settings();
    }

    fn spawn_receipt(
        &self,
        receiver: mpsc::Receiver<Result<(), String>>,
        kind: ReceiptKind,
    ) {
        let commands = self.commands.clone();
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            let _entered = span.enter();
            await_receipt(kind, &receiver, Duration::from_secs(30), &commands);
        });
    }

    pub(super) fn save_autostart(&mut self, enabled: bool) -> Result<(), String> {
        let result = self.save_autostart_with(enabled, &mut SystemSettings);
        self.refresh_settings();
        result
    }

    fn save_autostart_with(
        &self,
        enabled: bool,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        self.require_intake()?;
        if autostart_update_required(system.autostart()?, enabled) {
            system.set_autostart(enabled).inspect_err(|_| {
                tracing::error!(
                    component = "snap_ocr_service",
                    event = "ocr_settings_save_failed",
                    stage = "autostart",
                    "截图开机启动设置更新失败"
                );
            })
        } else {
            Ok(())
        }
    }

    pub(super) fn save_settings(&mut self, hotkey: &str) -> Result<(), String> {
        self.save_settings_with(hotkey, &mut SystemSettings)
    }

    fn save_settings_with(
        &mut self,
        hotkey: &str,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        self.save_screenshot_settings(hotkey, None, system)
    }

    pub(super) fn save_copy_settings(
        &mut self,
        hotkey: &str,
        max_image_bytes: usize,
    ) -> Result<(), String> {
        self.save_copy_settings_with(hotkey, max_image_bytes, &mut SystemSettings)
    }

    fn save_copy_settings_with(
        &mut self,
        hotkey: &str,
        max_image_bytes: usize,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        self.save_screenshot_settings(hotkey, Some(max_image_bytes), system)
    }

    fn save_screenshot_settings(
        &mut self,
        hotkey: &str,
        max_image_bytes: Option<usize>,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        if self.phase != ActivityPhase::Idle || self.intake_paused() {
            return Err("请等待当前截图任务结束后保存设置".into());
        }
        if self.pending_hotkey.is_some() || self.pending_copy_hotkey.is_some() {
            return Err("上一次快捷键设置仍在等待托盘确认，请稍后再保存".into());
        }
        let copy = max_image_bytes.is_some();
        let keys = Some(tray::parse_hotkey(hotkey)?);
        let (current, other) = if copy {
            (&self.settings.copy_hotkey, &self.settings.hotkey)
        } else {
            (&self.settings.hotkey, &self.settings.copy_hotkey)
        };
        if keys == tray::parse_hotkey(other).ok()
            && (copy || keys != tray::parse_hotkey(current).ok())
        {
            return Err("OCR 与图片复制快捷键不能相同；原设置保持有效".into());
        }
        if max_image_bytes == Some(0) {
            return Err("最大图片大小必须为正整数字节数".into());
        }
        let mut candidate = Settings {
            hotkey: if copy { other.clone() } else { hotkey.into() },
            copy_hotkey: if copy { hotkey.into() } else { other.clone() },
            max_image_bytes: max_image_bytes.unwrap_or(self.settings.max_image_bytes),
            main_exe: None,
            warning: None,
        };
        let root = self.root.clone();
        let mut persist = move || {
            let started = Instant::now();
            tracing::info!(event = "ocr_settings_save_started", copy, stage = "settings_file");
            let result = candidate.save(&root);
            let elapsed_ms = crate::logging::elapsed_ms(started);
            if result.is_ok() {
                tracing::info!(event = "ocr_settings_save_completed", copy, elapsed_ms, result = "saved");
            } else {
                tracing::error!(event = "ocr_settings_save_failed", copy, elapsed_ms, stage = "settings_file");
            }
            result
        };
        if copy {
            self.copy_settings_error = None;
        }
        // 已保存但未注册的复制键不影响独立的大小变更；真正改键必须取得注册回执。
        let receipt = if copy && hotkey == current && !system.copy_hotkey_registered(&self.tray) {
            tray::HotkeyReceipt::Done(persist())
        } else {
            system.replace(&self.tray, hotkey.into(), copy, persist)
        };
        match receipt {
            tray::HotkeyReceipt::Done(outcome) => {
                self.apply_hotkey_save(hotkey, max_image_bytes, &outcome);
                outcome
            }
            tray::HotkeyReceipt::Late(receiver) => {
                let kind = if let Some(max_image_bytes) = max_image_bytes {
                    self.pending_copy_hotkey = Some(PendingCopyHotkey {
                        hotkey: hotkey.into(),
                        max_image_bytes,
                    });
                    ReceiptKind::Copy
                } else {
                    self.pending_hotkey = Some(PendingHotkey { hotkey: hotkey.into() });
                    ReceiptKind::Ocr
                };
                self.spawn_receipt(receiver, kind);
                self.refresh_settings();
                Ok(())
            }
        }
    }

    fn apply_hotkey_save(
        &mut self,
        hotkey: &str,
        max_image_bytes: Option<usize>,
        outcome: &Result<(), String>,
    ) {
        match outcome {
            Ok(()) => {
                if let Some(max_image_bytes) = max_image_bytes {
                    hotkey.clone_into(&mut self.settings.copy_hotkey);
                    self.settings.max_image_bytes = max_image_bytes;
                    self.copy_settings_error = None;
                } else {
                    hotkey.clone_into(&mut self.settings.hotkey);
                }
                self.settings.warning = None;
            }
            Err(reason) => {
                self.settings.warning = Some(reason.clone());
                if max_image_bytes.is_some() {
                    self.copy_settings_error = Some(reason.clone());
                }
            }
        }
        self.refresh_settings();
    }

    pub(super) fn finish_hotkey_receipt(&mut self, outcome: Option<Result<(), String>>) {
        if let Some(outcome) = outcome {
            if let Some(pending) = self.pending_hotkey.take() {
                self.apply_hotkey_save(&pending.hotkey, None, &outcome);
                if let Err(reason) = outcome {
                    self.tray.notice(reason);
                }
            }
        } else if self.pending_hotkey.is_some() {
            self.settings.warning = Some("快捷键设置仍在等待托盘确认".into());
            self.refresh_settings();
        }
    }

    pub(super) fn finish_copy_hotkey_receipt(&mut self, outcome: Option<Result<(), String>>) {
        if let Some(outcome) = outcome {
            if let Some(pending) = self.pending_copy_hotkey.take() {
                self.apply_hotkey_save(&pending.hotkey, Some(pending.max_image_bytes), &outcome);
                if let Err(reason) = outcome {
                    self.tray.notice(reason);
                }
            }
        } else if self.pending_copy_hotkey.is_some() {
            self.settings.warning = Some("图片复制设置仍在等待托盘确认".into());
            self.refresh_settings();
        }
    }

    pub(super) fn attach_main_exe(&mut self, raw: &str) -> Result<(), String> {
        self.attach_main_exe_with(raw, crate::capture_win::register_main_exe)
    }

    fn attach_main_exe_with(
        &mut self,
        raw: &str,
        register: impl FnOnce(Option<&std::path::Path>),
    ) -> Result<(), String> {
        let path = PathBuf::from(raw);
        if !path.is_absolute()
            || !path.is_file()
            || !path
                .file_name()
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case(jchtools_foundation::app_identity::DESKTOP_EXE)
                })
        {
            return Err("主程序路径无效".into());
        }
        save_launcher(&self.root, &path)?;
        // S9-11：截图期间隐藏主程序窗口按完整路径比对，登记值变化须同步内存
        // 与共享登记——先更新 settings 再登记；只登记旧值会让首次 attach 的
        // 会话内隐藏失效，并让 open_main/open_settings 误报「主程序位置已改变」。
        self.settings.main_exe = Some(path);
        register(self.settings.main_exe.as_deref());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::service::{service_fixture, Settings};
    use std::collections::VecDeque;
    use std::fs;

    struct Desktop {
        receipts: VecDeque<tray::HotkeyReceipt>,
        active: String,
        copy_active: String,
        pending_persist: Option<tray::HotkeyPersistence>,
        copy_registered: bool,
        autostart: Result<AutostartValue, String>,
        set_result: Result<(), String>,
        writes: Vec<bool>,
    }

    impl Desktop {
        fn new(receipts: impl IntoIterator<Item = tray::HotkeyReceipt>) -> Self {
            Self {
                receipts: receipts.into_iter().collect(),
                active: "Ctrl+Alt+O".into(),
                copy_active: "Ctrl+Alt+C".into(),
                pending_persist: None,
                copy_registered: true,
                autostart: Ok(AutostartValue::Absent),
                set_result: Ok(()),
                writes: Vec::new(),
            }
        }
    }

    impl SettingsEffects for Desktop {
        fn replace(
            &mut self,
            _: &tray::TrayHandle,
            hotkey: String,
            copy: bool,
            persist: impl FnOnce() -> Result<(), String> + Send + 'static,
        ) -> tray::HotkeyReceipt {
            match self.receipts.pop_front().unwrap() {
                tray::HotkeyReceipt::Done(Ok(())) => {
                    let outcome = persist();
                    if outcome.is_ok() {
                        if copy {
                            self.copy_active = hotkey;
                            self.copy_registered = true;
                        } else {
                            self.active = hotkey;
                        }
                    }
                    tray::HotkeyReceipt::Done(outcome)
                }
                tray::HotkeyReceipt::Late(receiver) => {
                    self.pending_persist = Some(Box::new(persist));
                    tray::HotkeyReceipt::Late(receiver)
                }
                failure => failure,
            }
        }

        fn copy_hotkey_registered(&self, _: &tray::TrayHandle) -> bool {
            self.copy_registered
        }

        fn autostart(&mut self) -> Result<AutostartValue, String> {
            self.autostart.clone()
        }

        fn set_autostart(&mut self, enabled: bool) -> Result<(), String> {
            self.writes.push(enabled);
            self.set_result.clone()
        }
    }

    #[test]
    fn screenshot_hotkey_save_ignores_autostart_and_preserves_disk_on_conflict(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let new_hotkey = "Ctrl+Shift+F9";
        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Err("热键占用".into())),
            tray::HotkeyReceipt::Done(Ok(())),
        ]);
        desktop.autostart = Err("无法读取当前用户开机启动项".into());

        assert_eq!(
            service.save_settings_with(new_hotkey, &mut desktop),
            Err("热键占用".into())
        );
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");

        service.save_settings_with(new_hotkey, &mut desktop).unwrap();
        assert!(desktop.writes.is_empty());
        assert_eq!(desktop.active, new_hotkey);
        assert_eq!(service.settings.hotkey, new_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, new_hotkey);
        Ok(())
    }

    #[test]
    fn startup_can_be_disabled_without_accessing_damaged_screenshot_settings() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (service, _, _) = service_fixture(dir.path());
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{")?;
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let mut desktop = Desktop::new([]);
        desktop.autostart = Ok(AutostartValue::Current);
        service.save_autostart_with(false, &mut desktop).unwrap();
        assert_eq!(desktop.writes, [false]);
        assert_eq!(fs::read(path)?, b"{");
        Ok(())
    }

    #[test]
    fn ocr_settings_wait_for_new_hotkey_ack_before_writing_autostart_or_disk() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, _, commands) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let (send, receive) = mpsc::channel();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Late(receive)]);
        service
            .save_settings_with("Ctrl+Shift+F9", &mut desktop)
            .unwrap();
        assert!(desktop.writes.is_empty());
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");
        assert!(service
            .save_copy_settings("Ctrl+Shift+F10", 500)
            .unwrap_err()
            .contains("等待托盘"));
        drop(send);
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(service.pending_hotkey.is_none());
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");
        assert!(service.settings.warning.unwrap().contains("通道已关闭"));
        Ok(())
    }

    #[test]
    fn rejected_copy_registration_has_terminal_error_and_preserves_saved_budget(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Err("新键已被占用".into()))]);
        assert_eq!(
            service.save_copy_settings_with("Ctrl+Shift+F9", 900, &mut desktop),
            Err("新键已被占用".into())
        );
        let status = service.status_with_autostart(&Ok(AutostartValue::Absent));
        assert_eq!(status["copy_settings_error"], "新键已被占用");
        assert_eq!(status["settings_pending"], false);
        let saved = Settings::load(dir.path());
        assert_eq!(saved.copy_hotkey, "Ctrl+Alt+C");
        assert_ne!(saved.max_image_bytes, 900);
        Ok(())
    }

    /// O-14 / O-15：已保存的 OCR 热键未变化但当前未注册（启动时被其他
    /// 程序占用）时，保存开机启动不得被重试注册的冲突拖累成整单失败。
    #[test]
    fn unchanged_unregistered_ocr_hotkey_still_saves_autostart() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let saved_hotkey = service.settings.hotkey.clone();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Err("快捷键冲突".into()))]);
        service.save_autostart_with(true, &mut desktop).unwrap();
        assert_eq!(desktop.writes, [true]);
        assert_eq!(service.settings.hotkey, saved_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, saved_hotkey);
        assert!(service.pending_hotkey.is_none());
        Ok(())
    }

    /// O-14 / O-15：已保存的图片复制热键未变化但当前未注册时，只改最大
    /// 图片大小必须照常落盘，不被重试注册的冲突拒绝。
    #[test]
    fn unchanged_unregistered_copy_hotkey_still_saves_image_limit() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let saved_hotkey = service.settings.copy_hotkey.clone();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Err("快捷键冲突".into()))]);
        desktop.copy_registered = false;

        service
            .save_copy_settings_with(&saved_hotkey, 321_000, &mut desktop)
            .unwrap();
        assert_eq!(service.settings.copy_hotkey, saved_hotkey);
        assert_eq!(service.settings.max_image_bytes, 321_000);
        let stored = Settings::load(dir.path());
        assert_eq!(stored.copy_hotkey, saved_hotkey);
        assert_eq!(stored.max_image_bytes, 321_000);
        assert!(service.copy_settings_error.is_none());
        assert!(service.pending_copy_hotkey.is_none());
        Ok(())
    }

    #[test]
    fn copy_size_is_only_saved_after_late_registration_success() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, commands) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let (send, receive) = mpsc::channel();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Late(receive)]);
        service
            .save_copy_settings_with("Ctrl+Shift+F9", 321_000, &mut desktop)
            .unwrap();
        assert_ne!(Settings::load(dir.path()).max_image_bytes, 321_000);
        assert!(service
            .save_copy_settings_with("Ctrl+Shift+F10", 100, &mut desktop)
            .unwrap_err()
            .contains("等待托盘"));
        send.send(desktop.pending_persist.take().unwrap()()).unwrap();
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        let loaded = Settings::load(dir.path());
        assert_eq!(loaded.copy_hotkey, "Ctrl+Shift+F9");
        assert_eq!(loaded.max_image_bytes, 321_000);
        assert_eq!(loaded.hotkey, "Ctrl+Alt+O");
        Ok(())
    }

    #[test]
    fn copy_timeout_does_not_conclude_save_without_the_terminal_receipt(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, commands) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let limit = service.settings.max_image_bytes;
        let old_hotkey = service.settings.copy_hotkey.clone();
        let (reply, receive) = mpsc::channel();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Late(receive)]);
        service.save_copy_settings_with("Ctrl+Shift+F9", limit + 1, &mut desktop).unwrap();

        service.finish_copy_hotkey_receipt(None);
        assert_eq!(service.settings.copy_hotkey, old_hotkey);
        assert_eq!(Settings::load(dir.path()).max_image_bytes, limit);
        assert_eq!(service.status_with_autostart(&Ok(AutostartValue::Absent))["settings_pending"], true);
        assert!(service.save_copy_settings_with("Ctrl+Shift+F10", limit, &mut desktop)
            .unwrap_err().contains("等待托盘"));

        let result = desktop.pending_persist.take().unwrap()();
        reply.send(result).unwrap();
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        let status = service.status_with_autostart(&Ok(AutostartValue::Absent));
        assert_eq!(status["settings_pending"], false);
        assert!(status["copy_settings_error"].is_null());
        let stored = Settings::load(dir.path());
        assert_eq!(stored.copy_hotkey, "Ctrl+Shift+F9");
        assert_eq!(stored.max_image_bytes, limit + 1);
        assert_eq!(service.settings.copy_hotkey, stored.copy_hotkey);
        assert_eq!(service.settings.max_image_bytes, stored.max_image_bytes);
        Ok(())
    }

    #[test]
    fn failed_copy_save_restores_active_key_and_leaves_disk_and_limit_unchanged(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let limit = service.settings.max_image_bytes;
        let old_hotkey = service.settings.copy_hotkey.clone();
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Ok(()))]);
        let error = service
            .save_copy_settings_with("Ctrl+Shift+F9", limit + 1, &mut desktop)
            .unwrap_err();
        let stored = Settings::load(dir.path());
        assert_eq!(desktop.copy_active, old_hotkey);
        assert_eq!(service.settings.copy_hotkey, old_hotkey);
        assert_eq!(stored.copy_hotkey, old_hotkey);
        assert_eq!(stored.max_image_bytes, limit);
        assert_eq!(service.settings.max_image_bytes, limit);
        assert_eq!(service.copy_settings_error.as_deref(), Some(error.as_str()));
        assert!(service.pending_copy_hotkey.is_none());
        Ok(())
    }

    #[test]
    fn late_ocr_save_failure_preserves_hotkey_and_disk() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, commands) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let old_hotkey = service.settings.hotkey.clone();
        let (reply, receive) = mpsc::channel();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Late(receive)]);
        service.save_settings_with("Ctrl+Shift+F9", &mut desktop).unwrap();

        reply.send(desktop.pending_persist.take().unwrap()()).unwrap();
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(service.pending_hotkey.is_none());
        assert_eq!(service.settings.hotkey, old_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, old_hotkey);
        assert!(service.settings.warning.as_deref().unwrap().contains("无法保存"));
        Ok(())
    }

    #[test]
    fn startup_update_failure_leaves_shortcuts_and_disk_unchanged() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let old_hotkey = service.settings.hotkey.clone();
        let mut desktop = Desktop::new([]);
        desktop.set_result = Err("系统禁止自动启动".into());

        let (result, events) = super::super::record_test_logs(|| {
            service.save_autostart_with(true, &mut desktop)
        });
        assert_eq!(result, Err("系统禁止自动启动".into()));
        assert!(events.iter().any(|event| {
            event.get("event").is_some_and(|name| name == "ocr_settings_save_failed")
                && event.get("stage").is_some_and(|stage| stage == "autostart")
        }));
        assert_eq!(desktop.active, old_hotkey);
        assert_eq!(service.settings.hotkey, old_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, old_hotkey);
        Ok(())
    }

    #[test]
    fn copy_settings_keep_saved_values_when_the_tray_service_is_unavailable() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let old_hotkey = service.settings.copy_hotkey.clone();
        let old_limit = service.settings.max_image_bytes;

        let error = service
            .save_copy_settings("Ctrl+Shift+F10", old_limit + 1)
            .unwrap_err();
        assert!(error.contains("托盘服务已退出"));
        assert_eq!(service.copy_settings_error.as_deref(), Some(error.as_str()));
        assert_eq!(service.settings.copy_hotkey, old_hotkey);
        assert_eq!(service.settings.max_image_bytes, old_limit);
        let saved = Settings::load(dir.path());
        assert_eq!(saved.copy_hotkey, old_hotkey);
        assert_eq!(saved.max_image_bytes, old_limit);
        assert!(service.pending_copy_hotkey.is_none());
        Ok(())
    }

    #[test]
    fn settings_edits_are_rejected_during_capture_or_for_a_zero_copy_limit() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let before = fs::read(dir.path().join("settings.json"))?;
        let mut desktop = Desktop::new([]);
        service.phase = ActivityPhase::Selecting;
        assert!(service
            .save_settings_with("Ctrl+Shift+F9", &mut desktop)
            .unwrap_err()
            .contains("当前截图任务"));
        assert!(service
            .save_copy_settings_with("Ctrl+Shift+F10", 321_000, &mut desktop)
            .unwrap_err()
            .contains("当前截图任务"));
        service.phase = ActivityPhase::Idle;
        assert!(service
            .save_copy_settings_with("Ctrl+Shift+F10", 0, &mut desktop)
            .unwrap_err()
            .contains("正整数"));
        assert_eq!(fs::read(dir.path().join("settings.json"))?, before);
        assert!(service.pending_hotkey.is_none());
        assert!(service.pending_copy_hotkey.is_none());
        Ok(())
    }

    #[test]
    fn timed_out_registration_still_reports_the_terminal_receipt() {
        for kind in [ReceiptKind::Ocr, ReceiptKind::Copy] {
            let (reply, receive) = mpsc::channel();
            let (commands, events) = mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(move || await_receipt(kind, &receive, Duration::ZERO, &commands));
                let timeout = events.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(matches!(
                    (kind, timeout),
                    (ReceiptKind::Ocr, Command::HotkeyReceiptTimedOut)
                        | (ReceiptKind::Copy, Command::CopyHotkeyReceiptTimedOut)
                ));
                drop(reply);
                let terminal = events.recv_timeout(Duration::from_secs(2));
                assert!(matches!(
                    terminal,
                    Ok(Command::HotkeyReplaced(Err(reason)) | Command::CopyHotkeyReplaced(Err(reason)))
                        if reason.contains("通道已关闭")
                ));
            });
        }
    }

    #[test]
    fn attaching_launcher_requires_existing_main_executable_and_persists_before_registration(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        let unexpected = dir.path().join("not-main.exe");
        fs::write(&unexpected, b"")?;
        assert!(service
            .attach_main_exe_with(&unexpected.to_string_lossy(), |_| panic!(
                "不应登记非主程序"
            ))
            .is_err());
        let first = dir.path().join("JchTools.exe");
        fs::write(&first, b"")?;
        service
            .attach_main_exe_with(&first.to_string_lossy(), |_| {})
            .unwrap();

        let second_dir = dir.path().join("moved");
        fs::create_dir(&second_dir)?;
        let executable = second_dir.join("jchtools.EXE");
        fs::write(&executable, b"")?;
        let staged = dir.path().join("launcher.json.new");
        fs::create_dir(&staged)?;
        assert!(service
            .attach_main_exe_with(&executable.to_string_lossy(), |_| panic!(
                "主程序路径未保存时不可切换登记"
            ))
            .is_err());
        assert_eq!(service.settings.main_exe.as_deref(), Some(first.as_path()));
        assert_eq!(
            super::super::settings::read_launcher(dir.path()),
            Some(first)
        );
        fs::remove_dir(&staged)?;
        service
            .attach_main_exe_with(&executable.to_string_lossy(), |path| {
                assert_eq!(path, Some(executable.as_path()));
                assert_eq!(
                    super::super::settings::read_launcher(dir.path()),
                    Some(executable.clone())
                );
            })
            .unwrap();
        assert_eq!(service.settings.main_exe, Some(executable));
        Ok(())
    }
}
